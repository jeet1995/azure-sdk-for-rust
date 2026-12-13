// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Deduplicated ready-lease scheduler, bounded batch handoff, and `K`
//! reserve-before-poll driver poller workers.
//!
//! Implements Spec 0034: Change feed processor.
//!
//! # Layout
//!
//! 1. Deduplicated ready-lease `PollQueue` (FIFO + monotonic delay heap)
//! 2. Bounded batch handoff (`ReadyBatch`, `BatchAckHandle`)
//! 3. `K` bounded reserve-before-poll driver poller loop

use crate::{
    change_feed::processor::{
        config::{
            log_cosmos_failure, ChangeFeedProcessorConfig, LeaseActivity, NotificationRingBuffer,
            ProcessorNotification, StatusRegistry,
        },
        lease_actor::{AckOutcome, LeaseCommand, TopologyOutcome},
        lease_store::CancellationSignal,
        retry::{execute_source_read, sleep_or_cancel},
        source::{is_topology_change_error, ChangeFeedSource},
    },
    clock::Clock,
    diagnostics::DiagnosticsContext,
    error::{CosmosStatus, SubStatusCode},
    models::{ContainerReference, FeedRange},
};
use async_lock::{Semaphore, SemaphoreGuardArc};
use azure_core::http::StatusCode;
use bytes::Bytes;
use futures::{
    channel::{mpsc, oneshot},
    future::{self, Either},
    pin_mut,
};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

// =============================================================================
// 1. Deduplicated Ready-Lease PollQueue
// =============================================================================

/// Metadata for an active owned lease registered with [`PollQueue`].
#[derive(Clone)]
pub(crate) struct RegisteredLease {
    pub(crate) lease_id: String,
    pub(crate) feed_range: FeedRange,
    pub(crate) actor_tx: mpsc::UnboundedSender<LeaseCommand>,
    pub(crate) lease_cancel: CancellationSignal,
    pub(crate) continuation: Option<String>,
}

/// Snapshot checked out exclusively to a single poller worker.
pub(crate) struct CheckedOutLease {
    pub(crate) lease_id: String,
    pub(crate) feed_range: FeedRange,
    pub(crate) actor_tx: mpsc::UnboundedSender<LeaseCommand>,
    pub(crate) lease_cancel: CancellationSignal,
    pub(crate) continuation: Option<String>,
    pub(crate) consecutive_remaps: u32,
}

struct LeaseSlot {
    feed_range: FeedRange,
    actor_tx: mpsc::UnboundedSender<LeaseCommand>,
    lease_cancel: CancellationSignal,
    continuation: Option<String>,
    checked_out: bool,
    consecutive_remaps: u32,
    delay_generation: u64,
}

#[derive(Default)]
struct PollQueueState {
    closed: bool,
    next_generation: u64,
    leases: HashMap<String, LeaseSlot>,
    ready_fifo: VecDeque<String>,
    in_ready_set: HashSet<String>,
    delayed_heap: BinaryHeap<Reverse<(Instant, u64, String)>>,
    waiters: Vec<oneshot::Sender<()>>,
}

enum PopResult {
    Lease(CheckedOutLease),
    WaitUntil(Instant, oneshot::Receiver<()>),
    WaitIndefinitely(oneshot::Receiver<()>),
    Closed,
}

/// Deduplicated, bounded ready-lease scheduler shared by `K` driver pollers.
///
/// Guarantees:
/// - Queue depth never exceeds active lease count `N` despite duplicate wakeups.
/// - At most one poller or host callback handles any given lease at a time.
/// - Round-robin back-of-FIFO fairness across all ready leases.
/// - Instant removal on lease loss, split deletion, or shutdown.
#[derive(Clone)]
pub(crate) struct PollQueue {
    clock: Clock,
    inner: Arc<Mutex<PollQueueState>>,
}

impl PollQueue {
    /// Creates an open, empty `PollQueue` driven by `clock`.
    pub(crate) fn new(clock: Clock) -> Self {
        Self {
            clock,
            inner: Arc::new(Mutex::new(PollQueueState::default())),
        }
    }

    /// Registers a newly acquired lease and makes it immediately ready.
    pub(crate) fn register(&self, lease: RegisteredLease) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return;
        }
        let id = lease.lease_id;
        guard.next_generation = guard.next_generation.wrapping_add(1);
        let gen_id = guard.next_generation;
        guard.leases.insert(
            id.clone(),
            LeaseSlot {
                feed_range: lease.feed_range,
                actor_tx: lease.actor_tx,
                lease_cancel: lease.lease_cancel,
                continuation: lease.continuation,
                checked_out: false,
                consecutive_remaps: 0,
                delay_generation: gen_id,
            },
        );
        Self::push_ready_locked(&mut guard, id);
        Self::wake_all_locked(&mut guard);
    }

    /// Removes a lease immediately (on `LeaseLost`, `SplitDeleted`, or `Stop`).
    pub(crate) fn remove(&self, lease_id: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.leases.remove(lease_id).is_some() {
            guard.in_ready_set.remove(lease_id);
            tracing::trace!(
                target: "azure_data_cosmos::change_feed",
                event = "cfp.poll_queue_event",
                lease_token = lease_id,
                action = "removed",
                "removed lease from poll queue"
            );
        }
    }

    /// Closes the queue during shutdown, preventing future checkouts or re-enqueues
    /// and waking all sleeping pollers immediately.
    pub(crate) fn close(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        guard.leases.clear();
        guard.ready_fifo.clear();
        guard.in_ready_set.clear();
        guard.delayed_heap.clear();
        Self::wake_all_locked(&mut guard);
    }

    /// Re-enqueues a checked-out lease at the back of FIFO (after `delay`).
    ///
    /// Duplicate wakeups or calls for removed/closed leases are ignored so the
    /// queue can never grow past the active lease count `N`.
    pub(crate) fn requeue(
        &self,
        lease_id: &str,
        next_continuation: Option<String>,
        delay: Duration,
        consecutive_remaps: u32,
    ) {
        let now = self.clock.now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return;
        }
        guard.next_generation = guard.next_generation.wrapping_add(1);
        let gen_id = guard.next_generation;
        let Some(slot) = guard.leases.get_mut(lease_id) else {
            return;
        };
        slot.checked_out = false;
        slot.continuation = next_continuation;
        slot.consecutive_remaps = consecutive_remaps;
        slot.delay_generation = gen_id;

        if delay.is_zero() {
            Self::push_ready_locked(&mut guard, lease_id.to_owned());
        } else {
            let due_at = now + delay;
            guard
                .delayed_heap
                .push(Reverse((due_at, gen_id, lease_id.to_owned())));
        }

        tracing::trace!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.poll_queue_event",
            lease_token = lease_id,
            delay_ms = delay.as_millis() as u64,
            action = "requeued",
            "re-enqueued lease into poll queue"
        );
        Self::wake_all_locked(&mut guard);
    }

    /// Schedules a wake-up for an already-registered idle lease without duplicating
    /// entries in the ready queue.
    #[cfg(test)]
    pub(crate) fn wake_now(&self, lease_id: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return;
        }
        guard.next_generation = guard.next_generation.wrapping_add(1);
        let gen_id = guard.next_generation;
        let Some(slot) = guard.leases.get_mut(lease_id) else {
            return;
        };
        if slot.checked_out {
            return;
        }
        slot.delay_generation = gen_id;
        Self::push_ready_locked(&mut guard, lease_id.to_owned());
        Self::wake_all_locked(&mut guard);
    }

    /// Checks out the next ready lease, waiting monotonically for delayed leases
    /// or queue wake-ups until either a lease is ready, the queue closes, or
    /// `stop_signal` fires.
    pub(crate) async fn checkout_next(
        &self,
        stop_signal: &CancellationSignal,
    ) -> Option<CheckedOutLease> {
        loop {
            if stop_signal.is_cancelled() {
                return None;
            }
            match self.try_pop_or_register_waiter() {
                PopResult::Lease(lease) => return Some(lease),
                PopResult::Closed => return None,
                PopResult::WaitUntil(due_at, wake_up_rx) => {
                    let wait = due_at.saturating_duration_since(self.clock.now());
                    if wait.is_zero() {
                        continue;
                    }
                    let sleep_fut = sleep_or_cancel(&self.clock, wait, Some(stop_signal));
                    pin_mut!(sleep_fut);
                    pin_mut!(wake_up_rx);
                    match future::select(sleep_fut, wake_up_rx).await {
                        Either::Left((false, _)) => return None,
                        Either::Left((true, _)) | Either::Right((_, _)) => {}
                    }
                }
                PopResult::WaitIndefinitely(wake_up_rx) => {
                    let cancel_fut = stop_signal.cancelled();
                    pin_mut!(cancel_fut);
                    pin_mut!(wake_up_rx);
                    match future::select(cancel_fut, wake_up_rx).await {
                        Either::Left(((), _)) => return None,
                        Either::Right((_, _)) => {}
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn ready_len(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.ready_fifo.len()
    }

    #[cfg(test)]
    pub(crate) fn registered_len(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.leases.len()
    }

    fn try_pop_or_register_waiter(&self) -> PopResult {
        let now = self.clock.now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return PopResult::Closed;
        }

        // Promote all delayed leases whose monotonic due time has elapsed,
        // skipping stale/removed entries lazily.
        while let Some(Reverse((due_at, _gen_id, _))) = guard.delayed_heap.peek() {
            if *due_at > now {
                break;
            }
            let Reverse((_, entry_gen, id)) =
                guard.delayed_heap.pop().expect("peek just returned Some");
            let valid = guard
                .leases
                .get(&id)
                .is_some_and(|slot| !slot.checked_out && slot.delay_generation == entry_gen);
            if valid {
                Self::push_ready_locked(&mut guard, id);
            }
        }

        // Pop the first live, non-checked-out lease from ready_fifo.
        while let Some(id) = guard.ready_fifo.pop_front() {
            guard.in_ready_set.remove(&id);
            if let Some(slot) = guard.leases.get_mut(&id) {
                if !slot.checked_out {
                    slot.checked_out = true;
                    return PopResult::Lease(CheckedOutLease {
                        lease_id: id,
                        feed_range: slot.feed_range.clone(),
                        actor_tx: slot.actor_tx.clone(),
                        lease_cancel: slot.lease_cancel.clone(),
                        continuation: slot.continuation.clone(),
                        consecutive_remaps: slot.consecutive_remaps,
                    });
                }
            }
        }

        // Prune any stale top-of-heap entries so WaitUntil sleeps for a real lease.
        while let Some(Reverse((_, gen_id, id))) = guard.delayed_heap.peek() {
            let valid = guard
                .leases
                .get(id)
                .is_some_and(|slot| !slot.checked_out && slot.delay_generation == *gen_id);
            if valid {
                break;
            }
            guard.delayed_heap.pop();
        }

        let (tx, rx) = oneshot::channel();
        guard.waiters.push(tx);
        match guard.delayed_heap.peek() {
            Some(Reverse((due_at, _, _))) => PopResult::WaitUntil(*due_at, rx),
            None => PopResult::WaitIndefinitely(rx),
        }
    }

    fn push_ready_locked(state: &mut PollQueueState, lease_id: String) {
        if state.in_ready_set.insert(lease_id.clone()) {
            state.ready_fifo.push_back(lease_id);
        }
    }

    fn wake_all_locked(state: &mut PollQueueState) {
        for waiter in state.waiters.drain(..) {
            let _ = waiter.send(());
        }
    }
}

// =============================================================================
// 2. Ready-Batch Channel Handoff
// =============================================================================

/// A non-empty change feed page ready for host callback dispatch.
///
/// Holds one of the bounded poller buffer permits until [`BatchAckHandle::ack()`],
/// [`BatchAckHandle::abandon()`], or [`Drop`] completes.
pub struct ReadyBatch {
    /// Canonical lease ID (`<min>-<max>`).
    pub lease_token: String,
    /// Per-document raw JSON byte slices returned by Cosmos DB.
    pub items: Vec<Bytes>,
    /// Source-read diagnostics captured for this page.
    pub diagnostics: Arc<DiagnosticsContext>,
    /// Completion handle used to acknowledge or abandon this batch.
    pub ack_handle: BatchAckHandle,
    buffered_guard: Option<BufferedBatchGuard>,
}

impl std::fmt::Debug for ReadyBatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadyBatch")
            .field("lease_token", &self.lease_token)
            .field("item_count", &self.items.len())
            .finish_non_exhaustive()
    }
}

impl ReadyBatch {
    /// Marks the batch as picked up by the host callback, transitioning its
    /// status from `BufferedForHost` to `WaitingOnHostCallback`, decrementing
    /// `buffered_batches`, and arming `active_handler_count` tracking on the
    /// accompanying [`BatchAckHandle`].
    pub(crate) fn mark_picked_up_by_host(&mut self) {
        if let Some(mut guard) = self.buffered_guard.take() {
            guard.disarm();
            guard.status.decrement_buffered_batches();
            self.ack_handle.active_handler_guard =
                Some(ActiveHandlerGuard::arm(guard.status.clone()));
            guard
                .status
                .set_lease_activity(&self.lease_token, LeaseActivity::WaitingOnHostCallback);
        }
    }
}

struct ActiveHandlerGuard {
    status: StatusRegistry,
}

impl ActiveHandlerGuard {
    fn arm(status: StatusRegistry) -> Self {
        status.increment_active_handlers();
        Self { status }
    }
}

impl Drop for ActiveHandlerGuard {
    fn drop(&mut self) {
        self.status.decrement_active_handlers();
    }
}

struct BufferedBatchGuard {
    status: StatusRegistry,
    armed: bool,
}

impl BufferedBatchGuard {
    fn arm(status: StatusRegistry) -> Self {
        status.increment_buffered_batches();
        Self {
            status,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for BufferedBatchGuard {
    fn drop(&mut self) {
        if self.armed {
            self.status.decrement_buffered_batches();
        }
    }
}

/// Exclusive completion handle for one [`ReadyBatch`].
///
/// Releasing this handle via [`ack()`](Self::ack), [`abandon()`](Self::abandon),
/// [`abandon_with_failure()`](Self::abandon_with_failure), or [`Drop`] frees its
/// buffer permit and schedules the lease for its next poll when still owned.
pub struct BatchAckHandle {
    config: Arc<ChangeFeedProcessorConfig>,
    lease_id: String,
    next_continuation: Option<String>,
    previous_continuation: Option<String>,
    item_count: usize,
    actor_tx: mpsc::UnboundedSender<LeaseCommand>,
    poll_queue: PollQueue,
    feed_poll_delay: Duration,
    status: StatusRegistry,
    notifications: NotificationRingBuffer,
    clock: Clock,
    permit: Option<SemaphoreGuardArc>,
    active_handler_guard: Option<ActiveHandlerGuard>,
    completed: bool,
}

impl std::fmt::Debug for BatchAckHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BatchAckHandle")
            .field("lease_id", &self.lease_id)
            .field("item_count", &self.item_count)
            .field("completed", &self.completed)
            .finish_non_exhaustive()
    }
}

impl BatchAckHandle {
    /// Acknowledges successful processing of the batch and advances the lease's
    /// progress according to its configured checkpoint policy.
    pub async fn ack(mut self, callback_duration: Duration) {
        self.completed = true;
        self.active_handler_guard.take();
        let callback_completed_utc = self.clock.utc_now();
        let (reply_tx, reply_rx) = oneshot::channel();
        let send_ok = self
            .actor_tx
            .unbounded_send(LeaseCommand::Ack {
                next_continuation: self.next_continuation.clone(),
                is_non_empty: true,
                callback_completed_utc,
                reply: reply_tx,
            })
            .is_ok();

        let outcome = if send_ok {
            reply_rx.await.unwrap_or(AckOutcome::LeaseEnded)
        } else {
            AckOutcome::LeaseEnded
        };

        tracing::info!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.batch_completed",
            workload_name = %self.config.workload_name,
            worker_name = %self.config.worker_name,
            lease_token = %self.lease_id,
            items = self.item_count,
            callback_duration_ms = callback_duration.as_millis() as u64,
            "change feed batch callback acknowledged"
        );

        // Free the K-bounded buffer slot before returning the lease to PollQueue.
        self.permit.take();

        match outcome {
            AckOutcome::Accepted { cursor } => {
                self.status.record_batch_acked(&self.lease_id);
                self.status
                    .set_lease_activity(&self.lease_id, LeaseActivity::Idle);
                self.poll_queue
                    .requeue(&self.lease_id, cursor, Duration::ZERO, 0);
            }
            AckOutcome::RetryLater => {
                self.status
                    .set_lease_activity(&self.lease_id, LeaseActivity::Idle);
                self.poll_queue.requeue(
                    &self.lease_id,
                    self.previous_continuation.clone(),
                    self.feed_poll_delay,
                    0,
                );
            }
            AckOutcome::LeaseEnded => {}
        }
    }

    /// Abandons the batch after a host decode or handler error/panic without
    /// advancing progress, recording the failure summary in `StatusRegistry`,
    /// emitting a [`ProcessorNotification::Error`], and re-enqueueing the lease
    /// after `feed_poll_delay` for at-least-once replay.
    #[allow(clippy::too_many_arguments)]
    pub fn abandon_with_failure(
        self,
        phase: &'static str,
        status_code: Option<u16>,
        sub_status: Option<u32>,
        activity_id: Option<String>,
        is_transient: bool,
        message: String,
    ) {
        let cosmos_status = status_code.map(|code| {
            let http = StatusCode::from(code);
            let sub = sub_status
                .and_then(|s| u16::try_from(s).ok())
                .map(SubStatusCode::new);
            CosmosStatus::from_parts(http, sub)
        });
        self.status.record_host_failure(
            &self.lease_id,
            phase,
            status_code,
            sub_status,
            activity_id,
            is_transient,
            message.clone(),
        );
        self.notifications.push(ProcessorNotification::Error {
            lease_token: Some(self.lease_id.clone()),
            phase,
            status: cosmos_status,
            is_transient,
            message,
        });
        self.abandon(phase);
    }

    /// Abandons the batch after a host decode or handler error/panic without
    /// advancing progress, re-enqueueing the lease after `feed_poll_delay` for
    /// at-least-once replay.
    pub fn abandon(mut self, reason: &str) {
        self.completed = true;
        self.active_handler_guard.take();
        tracing::debug!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.batch_abandoned",
            lease_token = %self.lease_id,
            items = self.item_count,
            reason,
            "change feed batch abandoned for replay"
        );
        self.status
            .set_lease_activity(&self.lease_id, LeaseActivity::Idle);
        self.permit.take();
        self.poll_queue.requeue(
            &self.lease_id,
            self.previous_continuation.clone(),
            self.feed_poll_delay,
            0,
        );
    }
}

impl Drop for BatchAckHandle {
    fn drop(&mut self) {
        self.active_handler_guard.take();
        self.permit.take();
        if !self.completed {
            // Untouched batch dropped (e.g. shutdown drain or dropped future):
            // never advance progress; re-enqueue only if the queue is still open
            // and the lease is still registered.
            self.status
                .set_lease_activity(&self.lease_id, LeaseActivity::Idle);
            self.poll_queue.requeue(
                &self.lease_id,
                self.previous_continuation.clone(),
                self.feed_poll_delay,
                0,
            );
        }
    }
}

// =============================================================================
// 3. K Bounded Reserve-Before-Poll Driver Poller Loop
// =============================================================================

/// Shared immutable context passed to each of the `K` poller workers.
#[derive(Clone)]
pub(crate) struct PollerContext {
    pub(crate) config: Arc<ChangeFeedProcessorConfig>,
    pub(crate) container: ContainerReference,
    pub(crate) source: Arc<dyn ChangeFeedSource>,
    pub(crate) poll_queue: PollQueue,
    pub(crate) batch_slots: Arc<Semaphore>,
    pub(crate) batch_tx: mpsc::UnboundedSender<ReadyBatch>,
    pub(crate) stop_signal: CancellationSignal,
    pub(crate) status: StatusRegistry,
    pub(crate) notifications: NotificationRingBuffer,
    pub(crate) clock: Clock,
}

/// Runs one reserve-before-poll driver poller until `stop_signal` fires or
/// `PollQueue` closes.
pub(crate) async fn run_poller_worker(ctx: PollerContext) {
    loop {
        if ctx.stop_signal.is_cancelled() {
            return;
        }

        // Reserve 1 of K Ready-Batch slots BEFORE checking out a lease and
        // calling GET /docs, capping concurrent source polls and buffered RAM
        // strictly to <= K (Spec 0034 §6, U-ERR-06).
        let permit = match acquire_permit_or_stop(&ctx.batch_slots, &ctx.stop_signal).await {
            Some(permit) => permit,
            None => return,
        };

        let Some(lease) = ctx.poll_queue.checkout_next(&ctx.stop_signal).await else {
            drop(permit);
            return;
        };

        if lease.lease_cancel.is_cancelled()
            || ctx.stop_signal.is_cancelled()
            || ctx
                .status
                .is_lease_expired(&lease.lease_id, ctx.config.lease_expiration_interval)
        {
            drop(permit);
            continue;
        }

        ctx.status
            .set_lease_activity(&lease.lease_id, LeaseActivity::PollingSource);

        let poll_result = poll_lease_once(&ctx, &lease).await;

        // Discard late pages without Ack if ownership ended or shutdown began.
        if lease.lease_cancel.is_cancelled()
            || ctx.stop_signal.is_cancelled()
            || ctx
                .status
                .is_lease_expired(&lease.lease_id, ctx.config.lease_expiration_interval)
        {
            drop(permit);
            continue;
        }

        match poll_result {
            Ok(page) => {
                ctx.status.record_poll_completed(&lease.lease_id);
                if page.status == StatusCode::NotModified || page.items.is_empty() {
                    // Empty page: release K permit immediately before contacting LeaseActor.
                    drop(permit);
                    let is_empty_200 = page.status != StatusCode::NotModified;
                    let next_cont = page
                        .continuation_token
                        .or_else(|| lease.continuation.clone());
                    let advanced = next_cont != lease.continuation;

                    tracing::trace!(
                        target: "azure_data_cosmos::change_feed",
                        event = "cfp.poll_empty",
                        lease_token = %lease.lease_id,
                        status = u16::from(page.status),
                        continuation_advanced = advanced,
                        "change feed poll returned empty page"
                    );

                    // Send Ack to LeaseActor when continuation advanced OR when
                    // dirty Deferred progress is waiting to flush after max_interval.
                    let needs_actor_turn =
                        advanced || ctx.status.has_dirty_deferred(&lease.lease_id);
                    let outcome = if needs_actor_turn {
                        let (reply_tx, reply_rx) = oneshot::channel();
                        if lease
                            .actor_tx
                            .unbounded_send(LeaseCommand::Ack {
                                next_continuation: next_cont.clone(),
                                is_non_empty: false,
                                callback_completed_utc: ctx.clock.utc_now(),
                                reply: reply_tx,
                            })
                            .is_ok()
                        {
                            reply_rx.await.unwrap_or(AckOutcome::LeaseEnded)
                        } else {
                            AckOutcome::LeaseEnded
                        }
                    } else {
                        AckOutcome::Accepted {
                            cursor: lease.continuation.clone(),
                        }
                    };

                    match outcome {
                        AckOutcome::Accepted { cursor } => {
                            ctx.status
                                .set_lease_activity(&lease.lease_id, LeaseActivity::Idle);
                            // Empty 200 OK that advanced continuation drains immediately
                            // without waiting feed_poll_delay; 304 waits feed_poll_delay.
                            let delay = if is_empty_200 && advanced {
                                Duration::ZERO
                            } else {
                                ctx.config.feed_poll_delay
                            };
                            ctx.poll_queue.requeue(&lease.lease_id, cursor, delay, 0);
                        }
                        AckOutcome::RetryLater => {
                            ctx.status
                                .set_lease_activity(&lease.lease_id, LeaseActivity::Idle);
                            ctx.poll_queue.requeue(
                                &lease.lease_id,
                                lease.continuation,
                                ctx.config.feed_poll_delay,
                                0,
                            );
                        }
                        AckOutcome::LeaseEnded => {}
                    }
                } else {
                    // Non-empty 200 OK: attach the reserved permit to ReadyBatch and hand
                    // to the host loop via the Ready-Batch channel.
                    let next_cont = page
                        .continuation_token
                        .or_else(|| lease.continuation.clone());
                    let buffered_guard = BufferedBatchGuard::arm(ctx.status.clone());
                    ctx.status
                        .set_lease_activity(&lease.lease_id, LeaseActivity::BufferedForHost);

                    let ack_handle = BatchAckHandle {
                        config: Arc::clone(&ctx.config),
                        lease_id: lease.lease_id.clone(),
                        next_continuation: next_cont,
                        previous_continuation: lease.continuation,
                        item_count: page.items.len(),
                        actor_tx: lease.actor_tx,
                        poll_queue: ctx.poll_queue.clone(),
                        feed_poll_delay: ctx.config.feed_poll_delay,
                        status: ctx.status.clone(),
                        notifications: ctx.notifications.clone(),
                        clock: ctx.clock.clone(),
                        permit: Some(permit),
                        active_handler_guard: None,
                        completed: false,
                    };

                    let batch = ReadyBatch {
                        lease_token: lease.lease_id,
                        items: page.items,
                        diagnostics: page.diagnostics,
                        ack_handle,
                        buffered_guard: Some(buffered_guard),
                    };

                    if ctx.batch_tx.unbounded_send(batch).is_err() {
                        // Host receiver closed (shutdown): batch drops permit cleanly.
                        return;
                    }
                }
            }
            Err(err) if is_topology_change_error(&err) => {
                // Topology change (410/1002|1007|1008): free buffer permit before recovery.
                drop(permit);
                let (reply_tx, reply_rx) = oneshot::channel();
                let outcome = if lease
                    .actor_tx
                    .unbounded_send(LeaseCommand::RecoverTopology { reply: reply_tx })
                    .is_ok()
                {
                    reply_rx.await.unwrap_or(TopologyOutcome::LeaseEnded)
                } else {
                    TopologyOutcome::LeaseEnded
                };

                match outcome {
                    TopologyOutcome::Merged => {
                        let remaps = lease.consecutive_remaps.saturating_add(1);
                        let delay = if remaps > 1 {
                            ctx.config.feed_poll_delay
                        } else {
                            Duration::ZERO
                        };
                        ctx.status
                            .set_lease_activity(&lease.lease_id, LeaseActivity::Idle);
                        ctx.poll_queue
                            .requeue(&lease.lease_id, lease.continuation, delay, remaps);
                    }
                    TopologyOutcome::RetryLater => {
                        ctx.status
                            .set_lease_activity(&lease.lease_id, LeaseActivity::Idle);
                        ctx.poll_queue.requeue(
                            &lease.lease_id,
                            lease.continuation,
                            ctx.config.feed_poll_delay,
                            lease.consecutive_remaps,
                        );
                    }
                    TopologyOutcome::SplitDeleted | TopologyOutcome::LeaseEnded => {}
                }
            }
            Err(err) => {
                drop(permit);
                if lease.lease_cancel.is_cancelled() || ctx.stop_signal.is_cancelled() {
                    continue;
                }
                ctx.status
                    .record_lease_cosmos_error(&lease.lease_id, "poll_source", &err);
                log_cosmos_failure(
                    &ctx.config.workload_name,
                    &ctx.config.worker_name,
                    Some(ctx.container.rid()),
                    Some(&lease.lease_id),
                    "poll_source",
                    &err,
                    false,
                );
                ctx.notifications.push(ProcessorNotification::Error {
                    lease_token: Some(lease.lease_id.clone()),
                    phase: "poll_source",
                    status: Some(err.status()),
                    is_transient: err.status().is_transient(),
                    message: err.to_string(),
                });
                ctx.status
                    .set_lease_activity(&lease.lease_id, LeaseActivity::Idle);
                ctx.poll_queue.requeue(
                    &lease.lease_id,
                    lease.continuation,
                    ctx.config.feed_poll_delay,
                    lease.consecutive_remaps,
                );
            }
        }
    }
}

async fn poll_lease_once(
    ctx: &PollerContext,
    lease: &CheckedOutLease,
) -> crate::error::Result<crate::change_feed::processor::source::ChangeFeedPage> {
    let source = Arc::clone(&ctx.source);
    let container = ctx.container.clone();
    let feed_range = lease.feed_range.clone();
    let mode = ctx.config.feed_mode;
    let start_from = ctx.config.start_from.clone();
    let continuation = lease.continuation.clone();
    let max_item_count = ctx.config.max_item_count;

    let status = ctx.status.clone();
    let lease_id = lease.lease_id.clone();
    let expiration_interval = ctx.config.lease_expiration_interval;

    // Race source read against both processor stop_signal and per-lease cancellation.
    let read_fut = execute_source_read(&ctx.clock, Some(&lease.lease_cancel), || {
        let source = Arc::clone(&source);
        let container = container.clone();
        let feed_range = feed_range.clone();
        let start_from = start_from.clone();
        let continuation = continuation.clone();
        let status = status.clone();
        let lease_id = lease_id.clone();
        async move {
            if status.is_lease_expired(&lease_id, expiration_interval) {
                return Err(crate::error::CosmosError::builder()
                    .with_status(crate::error::CosmosStatus::new(StatusCode::RequestTimeout))
                    .with_message("source change feed poll fenced by monotonic lease expiry")
                    .build());
            }
            source
                .poll_range(
                    &container,
                    &feed_range,
                    mode,
                    &start_from,
                    continuation.as_deref(),
                    max_item_count,
                )
                .await
        }
    });

    let stop_fut = ctx.stop_signal.cancelled();
    pin_mut!(read_fut);
    pin_mut!(stop_fut);
    match future::select(read_fut, stop_fut).await {
        Either::Left((result, _)) => result,
        Either::Right(((), _)) => Err(crate::error::CosmosError::builder()
            .with_status(crate::error::CosmosStatus::new(StatusCode::RequestTimeout))
            .with_message("source change feed poll cancelled by shutdown")
            .build()),
    }
}

async fn acquire_permit_or_stop(
    semaphore: &Arc<Semaphore>,
    stop_signal: &CancellationSignal,
) -> Option<SemaphoreGuardArc> {
    let acquire = semaphore.acquire_arc();
    let cancel = stop_signal.cancelled();
    pin_mut!(acquire);
    pin_mut!(cancel);
    match future::select(acquire, cancel).await {
        Either::Left((permit, _)) => Some(permit),
        Either::Right(((), _)) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        change_feed::processor::{
            lease_store::CancellationSource, records::ChangeFeedProcessorMode,
            source::ChangeFeedPage,
        },
        models::{
            AccountReference, ContainerProperties, EffectivePartitionKey, PartitionKeyDefinition,
            SystemProperties,
        },
    };
    use async_trait::async_trait;
    use futures::StreamExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_container() -> ContainerReference {
        let account =
            AccountReference::with_account_key("https://localhost:8081".parse().unwrap(), "key");
        let props = ContainerProperties {
            id: "items".into(),
            partition_key: PartitionKeyDefinition::from("/id"),
            vector_embedding_policy: None,
            system_properties: SystemProperties::default(),
        };
        ContainerReference::new(account, "db", "db-rid", "items", "coll-rid", &props)
    }

    fn test_range(idx: usize) -> FeedRange {
        let min = format!("{:04X}", idx * 4);
        let max = format!("{:04X}", (idx + 1) * 4);
        FeedRange::new(
            EffectivePartitionKey::try_from(min.as_str()).unwrap(),
            EffectivePartitionKey::try_from(max.as_str()).unwrap(),
        )
        .unwrap()
    }

    struct ConcurrencyTrackingSource {
        in_flight: AtomicUsize,
        max_in_flight: AtomicUsize,
        total_polls: AtomicUsize,
        release_poll_gate: Arc<async_lock::RwLock<()>>,
    }

    #[async_trait]
    impl ChangeFeedSource for ConcurrencyTrackingSource {
        async fn poll_range(
            &self,
            _container: &ContainerReference,
            _feed_range: &FeedRange,
            _mode: ChangeFeedProcessorMode,
            _start_from: &crate::models::ChangeFeedStartFrom,
            _continuation: Option<&str>,
            _max_item_count: crate::models::MaxItemCountHint,
        ) -> crate::error::Result<ChangeFeedPage> {
            let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(current, Ordering::SeqCst);
            self.total_polls.fetch_add(1, Ordering::SeqCst);
            let _gate = self.release_poll_gate.read().await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);

            Ok(ChangeFeedPage {
                status: StatusCode::Ok,
                items: vec![Bytes::from_static(br#"{"id":"1"}"#)],
                continuation_token: Some("\"next\"".to_owned()),
                diagnostics: Arc::new(DiagnosticsContext::for_testing(
                    crate::models::ActivityId::new_uuid(),
                )),
                session_token: None,
            })
        }

        async fn resolve_overlapping_online_ranges(
            &self,
            _container: &ContainerReference,
            feed_range: &FeedRange,
            _force_refresh: bool,
        ) -> crate::error::Result<Vec<FeedRange>> {
            Ok(vec![feed_range.clone()])
        }
    }

    /// U-ERR-06 (part 1): Deduplication under 1,000 leases and round-robin FIFO fairness.
    #[tokio::test]
    async fn u_err_06_poll_queue_deduplicates_1000_leases_with_round_robin_fairness() {
        let clock = Clock::new_test();
        let queue = PollQueue::new(clock);
        let stop = CancellationSource::new();
        let stop_sig = stop.signal();

        let mut txs = Vec::new();
        let mut cancel_sources = Vec::new();
        for i in 0..1_000 {
            let (tx, _rx) = mpsc::unbounded();
            txs.push(tx.clone());
            let lease_cancel = CancellationSource::new();
            let id = format!("lease-{i:04}");
            queue.register(RegisteredLease {
                lease_id: id.clone(),
                feed_range: test_range(i),
                actor_tx: tx,
                lease_cancel: lease_cancel.signal(),
                continuation: None,
            });
            cancel_sources.push(lease_cancel);
            // Duplicate wakeups must never grow queue past N.
            queue.wake_now(&id);
            queue.wake_now(&id);
        }

        assert_eq!(queue.registered_len(), 1_000);
        assert_eq!(queue.ready_len(), 1_000);

        // Check out first 3 leases in exact FIFO order.
        let l0 = queue.checkout_next(&stop_sig).await.unwrap();
        let l1 = queue.checkout_next(&stop_sig).await.unwrap();
        let l2 = queue.checkout_next(&stop_sig).await.unwrap();
        assert_eq!(l0.lease_id, "lease-0000");
        assert_eq!(l1.lease_id, "lease-0001");
        assert_eq!(l2.lease_id, "lease-0002");

        // Re-enqueueing l0 places it at the BACK of FIFO (behind lease-0999).
        queue.requeue(&l0.lease_id, Some("\"c0\"".to_owned()), Duration::ZERO, 0);
        assert_eq!(queue.ready_len(), 998);

        let next = queue.checkout_next(&stop_sig).await.unwrap();
        assert_eq!(next.lease_id, "lease-0003");

        // Delayed requeue respects FakeClock monotonicity.
        queue.requeue(&l1.lease_id, None, Duration::from_secs(5), 0);
        queue.remove(&l2.lease_id);
        assert_eq!(queue.registered_len(), 999);
    }

    /// U-ERR-06 (part 2): Reserve-before-poll enforces <= K concurrent GET /docs
    /// calls and <= K buffered pages in RAM across 1,000 leases.
    #[tokio::test]
    async fn u_err_06_reserve_before_poll_caps_concurrency_and_buffered_pages_to_k() {
        let k = 4usize;
        let clock = Clock::new_test();
        let mut cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        cfg.poller_count = k;
        let status = StatusRegistry::new(&cfg, clock.clone());
        let notifications = NotificationRingBuffer::new(16, status.clone());
        let queue = PollQueue::new(clock.clone());
        let stop = CancellationSource::new();
        let stop_sig = stop.signal();

        let mut actor_rxs = Vec::new();
        let mut cancel_sources = Vec::new();
        for i in 0..1_000 {
            let (tx, rx) = mpsc::unbounded();
            actor_rxs.push(rx);
            let lease_cancel = CancellationSource::new();
            let id = format!("lease-{i:04}");
            status.register_lease(&id, clock.now());
            queue.register(RegisteredLease {
                lease_id: id,
                feed_range: test_range(i),
                actor_tx: tx,
                lease_cancel: lease_cancel.signal(),
                continuation: None,
            });
            cancel_sources.push(lease_cancel);
        }

        let gate = Arc::new(async_lock::RwLock::new(()));
        let write_guard = gate.write().await;

        let source = Arc::new(ConcurrencyTrackingSource {
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            total_polls: AtomicUsize::new(0),
            release_poll_gate: Arc::clone(&gate),
        });

        let (batch_tx, mut batch_rx) = mpsc::unbounded();
        let batch_slots = Arc::new(Semaphore::new(k));
        let ctx = PollerContext {
            config: Arc::new(cfg),
            container: test_container(),
            source: source.clone(),
            poll_queue: queue.clone(),
            batch_slots: Arc::clone(&batch_slots),
            batch_tx,
            stop_signal: stop_sig.clone(),
            status: status.clone(),
            notifications,
            clock,
        };

        let mut handles = Vec::new();
        for _ in 0..k {
            handles.push(tokio::spawn(run_poller_worker(ctx.clone())));
        }

        // Wait until all K pollers are blocked inside poll_range.
        for _ in 0..100 {
            if source.in_flight.load(Ordering::SeqCst) == k {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(source.max_in_flight.load(Ordering::SeqCst), k);
        assert_eq!(source.total_polls.load(Ordering::SeqCst), k);

        // Release poll gate: all K polls complete and buffer K pages, then all K
        // pollers block on batch_slots without issuing a (K+1)th poll!
        drop(write_guard);
        for _ in 0..200 {
            if status.snapshot().buffered_batches == k {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(status.snapshot().buffered_batches, k);
        assert_eq!(source.total_polls.load(Ordering::SeqCst), k);
        assert_eq!(source.max_in_flight.load(Ordering::SeqCst), k);

        // Consume one batch and abandon it -> frees 1 permit -> exactly 1 more poll runs.
        let mut batch = batch_rx.next().await.expect("first buffered batch");
        batch.mark_picked_up_by_host();
        assert_eq!(status.snapshot().buffered_batches, k - 1);
        batch.ack_handle.abandon("test");

        for _ in 0..200 {
            if source.total_polls.load(Ordering::SeqCst) == k + 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(source.total_polls.load(Ordering::SeqCst), k + 1);
        assert!(source.max_in_flight.load(Ordering::SeqCst) <= k);

        // Shutdown cleanly closes queue and drains untouched batches without hanging.
        stop.cancel();
        queue.close();
        for handle in handles {
            handle.await.expect("poller task joined cleanly");
        }
        drop(batch_rx);
        assert_eq!(status.snapshot().buffered_batches, 0);
    }
}
