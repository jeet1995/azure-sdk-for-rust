// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Single-owner `LeaseActor` managing one owned change feed lease.
//!
//! Exclusively owns the persisted [`LeaseDocument`], ETag `concurrency_token`,
//! monotonic heartbeat/expiry deadlines, Deferred in-memory progress, partition
//! split/merge recovery, and 1-write atomic Flush + Release on `stop()`.
//!
//! Implements Spec 0034: Change feed processor.
//!
//! # Layout
//!
//! 1. Actor command & exit protocol types
//! 2. `LeaseActor` exclusive state & main event loop
//! 3. Shared `commit_mutation` helper (Gray & Cheriton pre-RPC monotonic anchor)
//! 4. Heartbeat renewal (`NotApplied` no-spin scheduling)
//! 5. Checkpointing (`Eager` / `Deferred` + `processed_at` single source of truth)
//! 6. Partition split & merge recovery with stage-boundary hygiene
//! 7. Graceful shutdown (1-write atomic Flush + Release)

use crate::{
    change_feed::processor::{
        bootstrap::uncovered_sub_ranges,
        config::{
            find_cosmos_error_in_chain, log_cosmos_failure, log_store_failure,
            ChangeFeedCheckpointPolicy, ChangeFeedProcessorConfig, LeaseActivity,
            NotificationRingBuffer, ProcessorNotification, StatusRegistry,
        },
        lease_store::{
            CancellationSignal, CancellationSource, ChangeFeedLeaseStore, ConditionalOutcome,
            CreateOutcome, LeaseStoreError,
        },
        poll_queue::PollQueue,
        records::{
            canonical_lease_id, format_rfc3339_utc, parse_coordination_record, CoordinationRecord,
            LeaseDocument, WorkloadIdentity,
        },
        retry::{
            execute_lease_store_mutation, execute_lease_store_read, sleep_or_cancel,
            source_retry_after_delay, LEASE_OPERATION_TIMEOUT,
        },
        source::ChangeFeedSource,
    },
    clock::Clock,
    error::{CosmosError, CosmosStatus},
    models::ContainerReference,
};
use azure_core::http::StatusCode;
use futures::{
    channel::{mpsc, oneshot},
    future::{self, Either},
    pin_mut, StreamExt,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use time::OffsetDateTime;

// =============================================================================
// 1. Actor Command & Exit Protocol Types
// =============================================================================

/// Result of an `Ack` command returned to the host/poller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AckOutcome {
    /// Progress accepted (persisted or buffered under Deferred); re-enqueue with `cursor`.
    Accepted { cursor: Option<String> },
    /// `Eager` checkpoint hit a confirmed `NotApplied` error while authority remains valid;
    /// re-enqueue with the prior cursor after `feed_poll_delay`.
    RetryLater,
    /// Lease ownership ended or shutdown began; do not re-enqueue.
    LeaseEnded,
}

/// Result of a `RecoverTopology` (`410/1002|1007|1008`) command returned to the poller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TopologyOutcome {
    /// Physical merge or remap (1 overlapping online range); keep logical bounds and resume.
    Merged,
    /// Split completed and parent deleted; parent actor is exiting cleanly.
    SplitDeleted,
    /// Recoverable error while authority remains valid; retry on next poll after delay.
    RetryLater,
    /// Lease ownership ended or shutdown requested; do not re-enqueue.
    LeaseEnded,
}

/// Reason a [`LeaseActor`] exited, reported to `SupervisorActor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeaseExitReason {
    /// Lost authority (`412`/`404`/`Unknown`/monotonic expiration); skip release & re-arm scan.
    Lost,
    /// Split completed and parent lease was conditionally deleted; scan immediately for children.
    SplitDeleted,
    /// Gracefully released during `stop()`.
    Released,
}

/// Exit notice sent to `SupervisorActor` on actor termination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LeaseExit {
    pub(crate) lease_id: String,
    pub(crate) reason: LeaseExitReason,
}

/// Commands processed serially by one [`LeaseActor`].
pub(crate) enum LeaseCommand {
    /// Acknowledges a non-empty host batch or an empty page whose continuation advanced.
    Ack {
        next_continuation: Option<String>,
        is_non_empty: bool,
        callback_completed_utc: OffsetDateTime,
        reply: oneshot::Sender<AckOutcome>,
    },
    /// Runs the 3-step split/merge recovery protocol after `410/1002|1007|1008`.
    RecoverTopology {
        reply: oneshot::Sender<TopologyOutcome>,
    },
    /// Gracefully flushes (if dirty Deferred & `!is_splitting`) and releases ownership.
    Stop {
        reply: oneshot::Sender<crate::error::Result<()>>,
    },
}

/// Immutable shared runtime dependencies passed to each [`LeaseActor`].
#[derive(Clone)]
pub(crate) struct LeaseActorContext {
    pub(crate) workload_identity: WorkloadIdentity,
    pub(crate) workload_key: String,
    pub(crate) config: Arc<ChangeFeedProcessorConfig>,
    pub(crate) container: ContainerReference,
    pub(crate) store: Arc<dyn ChangeFeedLeaseStore>,
    pub(crate) source: Arc<dyn ChangeFeedSource>,
    pub(crate) poll_queue: PollQueue,
    pub(crate) status: StatusRegistry,
    pub(crate) notifications: NotificationRingBuffer,
    pub(crate) stop_signal: CancellationSignal,
    pub(crate) clock: Clock,
}

// =============================================================================
// 2. LeaseActor Exclusive State & Main Event Loop
// =============================================================================

#[derive(Debug, Clone)]
struct DeferredProgress {
    sequence: u64,
    durable_sequence: u64,
    pending_continuation: Option<String>,
    pending_processed_at: Option<String>,
}

impl DeferredProgress {
    fn from_doc(doc: &LeaseDocument) -> Self {
        Self {
            sequence: 0,
            durable_sequence: 0,
            pending_continuation: doc.continuation_token.clone(),
            pending_processed_at: doc.processed_at.clone(),
        }
    }

    fn is_dirty(&self) -> bool {
        self.sequence > self.durable_sequence
    }
}

enum CommitOutcome {
    /// Store `replace` committed; `doc`, `concurrency_token`, and monotonic timers updated.
    Applied,
    /// Store returned a confirmed `NotApplied` error while authority remains valid.
    NotApplied,
    /// Authority lost (`412`/`404`/`Unknown`/monotonic deadline reached).
    Lost(String),
}

enum ActorLoopState {
    Continue,
    Exit(LeaseExitReason),
}

/// Exclusive single-owner actor for one acquired lease.
pub(crate) struct LeaseActor {
    ctx: LeaseActorContext,
    /// Last durably confirmed lease document in storage.
    doc: LeaseDocument,
    /// Latest confirmed store ETag.
    concurrency_token: String,
    /// Monotonic instant captured BEFORE the last confirmed acquire/replace RPC
    /// started (Gray & Cheriton pre-RPC expiry anchor).
    last_heartbeat_monotonic: Instant,
    /// Next scheduled monotonic heartbeat renewal instant.
    next_renewal: Instant,
    /// Monotonic instant of the last durably confirmed checkpoint (or acquisition).
    last_checkpoint_monotonic: Instant,
    /// In-memory Deferred progress (never leaked into heartbeat writes).
    deferred: DeferredProgress,
    /// Set once Stage 2 split child creation is admitted.
    is_splitting: bool,
    /// Per-lease cancellation source fired on `LeaseLost`, `SplitDeleted`, or `Stop`.
    lease_cancel: CancellationSource,
    /// Latched on `Stop` or runtime `stop_signal`.
    stop_requested: bool,
}

impl LeaseActor {
    /// Creates a new actor initialized from a freshly confirmed acquire `replace`.
    pub(crate) fn new(
        ctx: LeaseActorContext,
        doc: LeaseDocument,
        concurrency_token: String,
        acquire_started_monotonic: Instant,
        lease_cancel: CancellationSource,
    ) -> Self {
        let now = ctx.clock.now();
        let next_renewal = now + ctx.config.lease_renew_interval;
        let deferred = DeferredProgress::from_doc(&doc);
        let is_splitting = doc.splitting;
        Self {
            ctx,
            doc,
            concurrency_token,
            last_heartbeat_monotonic: acquire_started_monotonic,
            next_renewal,
            last_checkpoint_monotonic: now,
            deferred,
            is_splitting,
            lease_cancel,
            stop_requested: false,
        }
    }

    /// Runs the actor event loop until ownership ends, split completes, or `Stop` finishes.
    pub(crate) async fn run(
        mut self,
        mut cmd_rx: mpsc::UnboundedReceiver<LeaseCommand>,
        exit_tx: mpsc::UnboundedSender<LeaseExit>,
    ) -> LeaseExit {
        let exit = loop {
            let now = self.ctx.clock.now();
            let deadline = self.authority_deadline();
            if now >= deadline {
                self.terminate_as_lost("lease authority expired monotonically");
                break LeaseExit {
                    lease_id: self.doc.id.clone(),
                    reason: LeaseExitReason::Lost,
                };
            }

            let wake_at = self.next_renewal.min(deadline);
            let wait = wake_at.saturating_duration_since(now);
            let event = {
                let timer = self.ctx.clock.sleep(wait);
                let next_cmd = cmd_rx.next();
                pin_mut!(timer);
                pin_mut!(next_cmd);
                match future::select(next_cmd, timer).await {
                    Either::Left((cmd, _)) => Either::Left(cmd),
                    Either::Right(((), _)) => Either::Right(()),
                }
            };

            match event {
                Either::Left(Some(cmd)) => match self.handle_command(cmd).await {
                    ActorLoopState::Continue => {}
                    ActorLoopState::Exit(reason) => {
                        break LeaseExit {
                            lease_id: self.doc.id.clone(),
                            reason,
                        };
                    }
                },
                Either::Left(None) => {
                    self.terminate_as_lost("supervisor command channel closed");
                    break LeaseExit {
                        lease_id: self.doc.id.clone(),
                        reason: LeaseExitReason::Lost,
                    };
                }
                Either::Right(()) => {
                    if self.ctx.clock.now() >= self.authority_deadline() {
                        self.terminate_as_lost("lease authority expired before heartbeat renewal");
                        break LeaseExit {
                            lease_id: self.doc.id.clone(),
                            reason: LeaseExitReason::Lost,
                        };
                    }
                    if let ActorLoopState::Exit(reason) = self.handle_heartbeat().await {
                        break LeaseExit {
                            lease_id: self.doc.id.clone(),
                            reason,
                        };
                    }
                }
            }
        };

        let _ = exit_tx.unbounded_send(exit.clone());
        exit
    }

    fn authority_deadline(&self) -> Instant {
        self.last_heartbeat_monotonic + self.ctx.config.lease_expiration_interval
    }

    fn is_stop_pending(&self) -> bool {
        self.stop_requested || self.ctx.stop_signal.is_cancelled()
    }

    async fn handle_command(&mut self, cmd: LeaseCommand) -> ActorLoopState {
        match cmd {
            LeaseCommand::Ack {
                next_continuation,
                is_non_empty,
                callback_completed_utc,
                reply,
            } => {
                if self.is_stop_pending() {
                    let _ = reply.send(AckOutcome::LeaseEnded);
                    return ActorLoopState::Continue;
                }
                let (outcome, state) = self
                    .handle_ack(next_continuation, is_non_empty, callback_completed_utc)
                    .await;
                let _ = reply.send(outcome);
                state
            }
            LeaseCommand::RecoverTopology { reply } => {
                if self.is_stop_pending() {
                    let _ = reply.send(TopologyOutcome::LeaseEnded);
                    return ActorLoopState::Continue;
                }
                let (outcome, state) = self.handle_recover_topology().await;
                let _ = reply.send(outcome);
                state
            }
            LeaseCommand::Stop { reply } => {
                let (result, reason) = self.handle_stop().await;
                let _ = reply.send(result);
                ActorLoopState::Exit(reason)
            }
        }
    }

    fn terminate_as_lost(&mut self, reason: &str) {
        self.lease_cancel.cancel();
        self.ctx.poll_queue.remove(&self.doc.id);
        self.ctx.status.remove_lease(&self.doc.id);
        tracing::warn!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.lease_lost",
            workload_name = %self.ctx.config.workload_name,
            worker_name = %self.ctx.config.worker_name,
            container_rid = %self.ctx.container.rid(),
            lease_token = %self.doc.id,
            reason,
            "lease ownership lost; skipping release"
        );
        self.ctx
            .notifications
            .push(ProcessorNotification::LeaseLost {
                lease_token: self.doc.id.clone(),
                reason: reason.to_owned(),
            });
    }

    // =========================================================================
    // 3. Shared commit_mutation Helper (Gray & Cheriton Pre-RPC Anchor)
    // =========================================================================

    /// Executes an ETag-conditional lease `replace` through one unified path.
    ///
    /// Anchors `last_heartbeat_monotonic` at the monotonic instant captured
    /// *before* the winning `replace` attempt starts (`U-CLK-04`), piggybacks
    /// heartbeat renewal onto every confirmed checkpoint (`U-CLK-05`), and
    /// caps retry budgets at `authority_deadline()`.
    async fn commit_mutation(
        &mut self,
        phase: &'static str,
        candidate: LeaseDocument,
    ) -> CommitOutcome {
        let deadline = self.authority_deadline();
        if self.ctx.clock.now() >= deadline {
            return CommitOutcome::Lost(format!(
                "{phase} skipped: monotonic lease authority already expired"
            ));
        }

        let payload = match CoordinationRecord::Lease(candidate.clone()).to_json_bytes() {
            Ok(bytes) => bytes,
            Err(err) => {
                return CommitOutcome::Lost(format!(
                    "{phase} failed to serialize lease document: {err}"
                ));
            }
        };

        let store = Arc::clone(&self.ctx.store);
        let workload_key = self.ctx.workload_key.clone();
        let lease_id = self.doc.id.clone();
        let expected_token = self.concurrency_token.clone();
        let clock = self.ctx.clock.clone();
        let attempt_started = Arc::new(std::sync::Mutex::new(clock.now()));
        let attempt_started_capture = Arc::clone(&attempt_started);

        // Do not cancel an already-issued mutating store write mid-flight;
        // let it settle within its 30s / authority_deadline budget (Spec 0034 §9).
        let result = execute_lease_store_mutation(
            phase,
            &self.ctx.clock,
            Some(deadline),
            None,
            move |ctx| {
                let store = Arc::clone(&store);
                let workload_key = workload_key.clone();
                let lease_id = lease_id.clone();
                let expected_token = expected_token.clone();
                let payload = payload.clone();
                let clock = clock.clone();
                let attempt_started_capture = Arc::clone(&attempt_started_capture);
                async move {
                    // Capture monotonic timestamp BEFORE the store RPC begins.
                    let started = clock.now();
                    *attempt_started_capture
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = started;
                    store
                        .replace(&ctx, &workload_key, &lease_id, &expected_token, &payload)
                        .await
                }
            },
        )
        .await;

        match result {
            Ok(ConditionalOutcome::Applied(new_token)) => {
                let pre_rpc_anchor = *attempt_started.lock().unwrap_or_else(|e| e.into_inner());
                self.doc = candidate;
                self.concurrency_token = new_token;
                self.last_heartbeat_monotonic = pre_rpc_anchor;
                self.next_renewal = self.ctx.clock.now() + self.ctx.config.lease_renew_interval;
                self.ctx
                    .status
                    .record_heartbeat_confirmed(&self.doc.id, pre_rpc_anchor);
                CommitOutcome::Applied
            }
            Ok(ConditionalOutcome::ConcurrencyMismatch) => {
                CommitOutcome::Lost(format!("{phase} rejected with concurrency mismatch (412)"))
            }
            Ok(ConditionalOutcome::NotFound) => {
                CommitOutcome::Lost(format!("{phase} target lease no longer exists (404)"))
            }
            Err(err) => {
                self.record_store_error(phase, &err, false);
                if err.is_write_not_applied() && self.ctx.clock.now() < deadline {
                    CommitOutcome::NotApplied
                } else {
                    CommitOutcome::Lost(format!(
                        "{phase} ended with uncertain or expired outcome: {err}"
                    ))
                }
            }
        }
    }

    fn record_store_error(&self, phase: &'static str, err: &LeaseStoreError, terminal: bool) {
        self.ctx
            .status
            .record_lease_store_error(&self.doc.id, phase, err);
        log_store_failure(
            &self.ctx.config.workload_name,
            &self.ctx.config.worker_name,
            Some(self.ctx.container.rid()),
            Some(&self.doc.id),
            phase,
            err,
            terminal,
        );
        self.ctx.notifications.push(ProcessorNotification::Error {
            lease_token: Some(self.doc.id.clone()),
            phase,
            status: find_cosmos_error_in_chain(err).map(|ce| ce.status()),
            is_transient: err.is_transient(),
            message: err.to_string(),
        });
    }

    // =========================================================================
    // 4. Heartbeat Renewal
    // =========================================================================

    async fn handle_heartbeat(&mut self) -> ActorLoopState {
        // Clone ONLY the durably confirmed `self.doc` — never leak unsaved
        // Deferred progress during a heartbeat renewal.
        let mut candidate = self.doc.clone();
        candidate.last_heartbeat_at = Some(format_rfc3339_utc(self.ctx.clock.utc_now()));

        match self.commit_mutation("heartbeat", candidate).await {
            CommitOutcome::Applied => {
                tracing::info!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.lease_renewed",
                    workload_name = %self.ctx.config.workload_name,
                    worker_name = %self.ctx.config.worker_name,
                    container_rid = %self.ctx.container.rid(),
                    lease_token = %self.doc.id,
                    "renewed lease heartbeat"
                );
                ActorLoopState::Continue
            }
            CommitOutcome::NotApplied => {
                // No-spin scheduling: advance to min(now + renew, authority_deadline) (U-CLK-06).
                let deadline = self.authority_deadline();
                let next = self.ctx.clock.now() + self.ctx.config.lease_renew_interval;
                self.next_renewal = next.min(deadline);
                ActorLoopState::Continue
            }
            CommitOutcome::Lost(reason) => {
                self.terminate_as_lost(&reason);
                ActorLoopState::Exit(LeaseExitReason::Lost)
            }
        }
    }

    // =========================================================================
    // 5. Checkpointing (Eager & Deferred)
    // =========================================================================

    async fn handle_ack(
        &mut self,
        next_continuation: Option<String>,
        is_non_empty: bool,
        callback_completed_utc: OffsetDateTime,
    ) -> (AckOutcome, ActorLoopState) {
        // Once the parent lease is fenced for splitting (`splitting == true`),
        // its durable continuation is frozen and may never advance again.
        if self.is_splitting || self.doc.splitting {
            return (AckOutcome::LeaseEnded, ActorLoopState::Continue);
        }

        let current_continuation = match self.ctx.config.checkpoint_policy {
            ChangeFeedCheckpointPolicy::Eager => self.doc.continuation_token.as_ref(),
            ChangeFeedCheckpointPolicy::Deferred { .. } => {
                self.deferred.pending_continuation.as_ref()
            }
        };

        // `processed_at` single source of truth (Spec 0034 §4):
        // - Non-empty batch: always update `processed_at` to callback completion UTC.
        // - Empty page (`304` / empty `200`): update ONLY when continuation advances;
        //   when continuation is unchanged, never modify `processed_at`, but if
        //   dirty Deferred progress is due after `max_interval` (and `!is_splitting`),
        //   flush that previously accepted Deferred snapshot now.
        if !is_non_empty && next_continuation.as_ref() == current_continuation {
            if let ChangeFeedCheckpointPolicy::Deferred { max_interval } =
                self.ctx.config.checkpoint_policy
            {
                let now = self.ctx.clock.now();
                let is_baseline = self.doc.processed_at.is_none();
                let flush_due = self.deferred.is_dirty()
                    && !self.is_splitting
                    && (is_baseline
                        || now.saturating_duration_since(self.last_checkpoint_monotonic)
                            >= max_interval);
                if flush_due {
                    let reason = if is_baseline {
                        "baseline"
                    } else {
                        "deferred_interval"
                    };
                    return self.flush_dirty_deferred(reason).await;
                }
            }
            tracing::trace!(
                target: "azure_data_cosmos::change_feed",
                event = "cfp.checkpoint_skipped",
                lease_token = %self.doc.id,
                reason = "empty_unchanged",
                "skipping checkpoint for unchanged empty poll"
            );
            return (
                AckOutcome::Accepted {
                    cursor: current_continuation.cloned(),
                },
                ActorLoopState::Continue,
            );
        }

        let next_processed_at = Some(format_rfc3339_utc(if is_non_empty {
            callback_completed_utc
        } else {
            self.ctx.clock.utc_now()
        }));

        match self.ctx.config.checkpoint_policy {
            ChangeFeedCheckpointPolicy::Eager => {
                self.ctx
                    .status
                    .set_lease_activity(&self.doc.id, LeaseActivity::Checkpointing);
                let mut candidate = self.doc.clone();
                candidate.continuation_token = next_continuation.clone();
                candidate.processed_at = next_processed_at;
                candidate.last_heartbeat_at = Some(format_rfc3339_utc(self.ctx.clock.utc_now()));

                match self.commit_mutation("checkpoint", candidate).await {
                    CommitOutcome::Applied => {
                        let now = self.ctx.clock.now();
                        self.last_checkpoint_monotonic = now;
                        self.deferred = DeferredProgress::from_doc(&self.doc);
                        self.ctx
                            .status
                            .record_checkpoint_confirmed(&self.doc.id, now, false);
                        tracing::info!(
                            target: "azure_data_cosmos::change_feed",
                            event = "cfp.checkpoint_committed",
                            workload_name = %self.ctx.config.workload_name,
                            worker_name = %self.ctx.config.worker_name,
                            container_rid = %self.ctx.container.rid(),
                            lease_token = %self.doc.id,
                            reason = "eager",
                            "committed change feed checkpoint"
                        );
                        (
                            AckOutcome::Accepted {
                                cursor: self.doc.continuation_token.clone(),
                            },
                            ActorLoopState::Continue,
                        )
                    }
                    CommitOutcome::NotApplied => (AckOutcome::RetryLater, ActorLoopState::Continue),
                    CommitOutcome::Lost(reason) => {
                        self.terminate_as_lost(&reason);
                        (
                            AckOutcome::LeaseEnded,
                            ActorLoopState::Exit(LeaseExitReason::Lost),
                        )
                    }
                }
            }
            ChangeFeedCheckpointPolicy::Deferred { max_interval } => {
                // Always update in-memory Deferred state immediately.
                self.deferred.sequence = self.deferred.sequence.saturating_add(1);
                self.deferred.pending_continuation = next_continuation.clone();
                self.deferred.pending_processed_at = next_processed_at;
                self.ctx.status.set_dirty_deferred(&self.doc.id, true);

                let now = self.ctx.clock.now();
                let first_checkpoint = self.doc.processed_at.is_none();
                let interval_elapsed =
                    now.saturating_duration_since(self.last_checkpoint_monotonic) >= max_interval;

                if !first_checkpoint && !interval_elapsed {
                    tracing::trace!(
                        target: "azure_data_cosmos::change_feed",
                        event = "cfp.checkpoint_skipped",
                        lease_token = %self.doc.id,
                        reason = "deferred_window_open",
                        "deferring checkpoint flush within monotonic interval"
                    );
                    return (
                        AckOutcome::Accepted {
                            cursor: self.deferred.pending_continuation.clone(),
                        },
                        ActorLoopState::Continue,
                    );
                }

                let reason = if first_checkpoint {
                    "baseline"
                } else {
                    "deferred_interval"
                };
                self.flush_dirty_deferred(reason).await
            }
        }
    }

    async fn flush_dirty_deferred(&mut self, reason: &'static str) -> (AckOutcome, ActorLoopState) {
        self.ctx
            .status
            .set_lease_activity(&self.doc.id, LeaseActivity::Checkpointing);
        let mut candidate = self.doc.clone();
        candidate.continuation_token = self.deferred.pending_continuation.clone();
        candidate.processed_at = self.deferred.pending_processed_at.clone();
        candidate.last_heartbeat_at = Some(format_rfc3339_utc(self.ctx.clock.utc_now()));

        match self.commit_mutation("checkpoint", candidate).await {
            CommitOutcome::Applied => {
                let confirmed_at = self.ctx.clock.now();
                self.last_checkpoint_monotonic = confirmed_at;
                self.deferred.durable_sequence = self.deferred.sequence;
                self.ctx
                    .status
                    .record_checkpoint_confirmed(&self.doc.id, confirmed_at, false);
                tracing::info!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.checkpoint_committed",
                    workload_name = %self.ctx.config.workload_name,
                    worker_name = %self.ctx.config.worker_name,
                    container_rid = %self.ctx.container.rid(),
                    lease_token = %self.doc.id,
                    reason,
                    "committed change feed checkpoint"
                );
                (
                    AckOutcome::Accepted {
                        cursor: self.deferred.pending_continuation.clone(),
                    },
                    ActorLoopState::Continue,
                )
            }
            CommitOutcome::NotApplied => {
                // Spec 0034 §7 & E-REC-02: preserve dirty Deferred progress,
                // keep lease active (never wedge), and retry persistence on
                // the next eligible turn and on stop().
                self.ctx.status.set_dirty_deferred(&self.doc.id, true);
                (
                    AckOutcome::Accepted {
                        cursor: self.deferred.pending_continuation.clone(),
                    },
                    ActorLoopState::Continue,
                )
            }
            CommitOutcome::Lost(reason) => {
                self.terminate_as_lost(&reason);
                (
                    AckOutcome::LeaseEnded,
                    ActorLoopState::Exit(LeaseExitReason::Lost),
                )
            }
        }
    }

    // =========================================================================
    // 6. 4-Step Fenced Split & Physical Merge Recovery
    // =========================================================================

    async fn handle_recover_topology(&mut self) -> (TopologyOutcome, ActorLoopState) {
        self.ctx
            .status
            .set_lease_activity(&self.doc.id, LeaseActivity::RecoveringSplit);

        // Stage 1: Refresh & validate overlapping online ranges (30s budget).
        let overlapping = match self.stage1_refresh_overlapping_ranges().await {
            Ok(ranges) => ranges,
            Err(StageError::Stopped) => {
                return (TopologyOutcome::LeaseEnded, ActorLoopState::Continue);
            }
            Err(StageError::Recoverable) => {
                return (TopologyOutcome::RetryLater, ActorLoopState::Continue);
            }
        };

        // 1 intersection: physical merge or migration remap — keep logical bounds,
        // continuation, and ownership intact, UNLESS an earlier interrupted split
        // already created partial sub-leases for this parent.
        let existing_split_subleases = if overlapping.len() == 1 {
            if !self.is_splitting && !self.doc.splitting {
                return (TopologyOutcome::Merged, ActorLoopState::Continue);
            }
            let subleases = match self.list_strict_sublease_ranges().await {
                Ok(ranges) => ranges,
                Err(StageError::Stopped) => {
                    return (TopologyOutcome::LeaseEnded, ActorLoopState::Continue);
                }
                Err(StageError::Recoverable) => {
                    return (TopologyOutcome::RetryLater, ActorLoopState::Continue);
                }
            };
            if subleases.is_empty() {
                if self.doc.splitting {
                    // Rare split -> fence -> merge-back before any child was created:
                    // clear `splitting` so this lease resumes cleanly without self-deleting.
                    let mut clear_fence = self.doc.clone();
                    clear_fence.splitting = false;
                    clear_fence.last_heartbeat_at =
                        Some(format_rfc3339_utc(self.ctx.clock.utc_now()));
                    match self
                        .commit_mutation("split_clear_fence_merged", clear_fence)
                        .await
                    {
                        CommitOutcome::Applied => {}
                        CommitOutcome::NotApplied => {
                            return (TopologyOutcome::RetryLater, ActorLoopState::Continue);
                        }
                        CommitOutcome::Lost(reason) => {
                            self.terminate_as_lost(&reason);
                            return (
                                TopologyOutcome::LeaseEnded,
                                ActorLoopState::Exit(LeaseExitReason::Lost),
                            );
                        }
                    }
                }
                self.is_splitting = false;
                self.ctx
                    .status
                    .set_dirty_deferred(&self.doc.id, self.deferred.is_dirty());
                return (TopologyOutcome::Merged, ActorLoopState::Continue);
            }
            Some(subleases)
        } else {
            None
        };

        // Stage-boundary hygiene before admitting Stage 2 Pre-Split CAS Fence.
        match self.stage_boundary_hygiene().await {
            BoundaryCheck::Proceed => {}
            BoundaryCheck::StopRequested => {
                return (TopologyOutcome::LeaseEnded, ActorLoopState::Continue);
            }
            BoundaryCheck::Lost => {
                return (
                    TopologyOutcome::LeaseEnded,
                    ActorLoopState::Exit(LeaseExitReason::Lost),
                );
            }
        }

        // Stage 2: Pre-Split CAS Fence (`splitting = true`) using ONLY the
        // durably confirmed `self.doc` continuation before creating any child.
        // If another worker stole this lease, CAS fails with 412 and zero
        // children are created, preventing stale-child checkpoint rewinds.
        if !self.doc.splitting {
            let mut fence_doc = self.doc.clone();
            fence_doc.splitting = true;
            fence_doc.last_heartbeat_at = Some(format_rfc3339_utc(self.ctx.clock.utc_now()));
            match self.commit_mutation("pre_split_fence", fence_doc).await {
                CommitOutcome::Applied => {
                    self.is_splitting = true;
                    self.ctx.status.set_dirty_deferred(&self.doc.id, false);
                    self.ctx
                        .status
                        .set_lease_activity(&self.doc.id, LeaseActivity::RecoveringSplit);
                    tracing::info!(
                        target: "azure_data_cosmos::change_feed",
                        event = "cfp.pre_split_fenced",
                        workload_name = %self.ctx.config.workload_name,
                        worker_name = %self.ctx.config.worker_name,
                        container_rid = %self.ctx.container.rid(),
                        lease_token = %self.doc.id,
                        child_count = overlapping.len(),
                        "fenced parent lease (splitting=true) before creating split children"
                    );
                }
                CommitOutcome::NotApplied => {
                    return (TopologyOutcome::RetryLater, ActorLoopState::Continue);
                }
                CommitOutcome::Lost(reason) => {
                    self.terminate_as_lost(&reason);
                    return (
                        TopologyOutcome::LeaseEnded,
                        ActorLoopState::Exit(LeaseExitReason::Lost),
                    );
                }
            }
        } else {
            self.is_splitting = true;
            self.ctx.status.set_dirty_deferred(&self.doc.id, false);
        }

        // Snapshot existing strictly narrower sub-leases so an interrupted split
        // followed by a physical merge never creates a duplicate wider child over
        // already-progressed finer sub-leases.
        let existing_subleases = match existing_split_subleases {
            Some(ranges) => ranges,
            None => match self.list_strict_sublease_ranges().await {
                Ok(ranges) => ranges,
                Err(StageError::Stopped) => {
                    return (TopologyOutcome::LeaseEnded, ActorLoopState::Continue);
                }
                Err(StageError::Recoverable) => {
                    return (TopologyOutcome::RetryLater, ActorLoopState::Continue);
                }
            },
        };

        // Stage 3: Subtract already-existing strictly narrower sub-leases from each target
        // physical child so an interrupted partial split followed by a physical
        // merge creates ONLY the uncovered gaps without overlapping or rewinding
        // already-progressed sub-leases.
        let mut children_to_create = Vec::new();
        for target_child in &overlapping {
            children_to_create.extend(uncovered_sub_ranges(target_child, &existing_subleases));
        }

        for child_range in &children_to_create {
            match self.stage_boundary_hygiene().await {
                BoundaryCheck::Proceed => {}
                BoundaryCheck::StopRequested => {
                    return (TopologyOutcome::LeaseEnded, ActorLoopState::Continue);
                }
                BoundaryCheck::Lost => {
                    return (
                        TopologyOutcome::LeaseEnded,
                        ActorLoopState::Exit(LeaseExitReason::Lost),
                    );
                }
            }

            let child_id = canonical_lease_id(child_range);
            let child_continuation = self
                .ctx
                .source
                .scope_continuation_for_child(self.doc.continuation_token.as_deref(), child_range);
            let child_doc = LeaseDocument {
                id: child_id.clone(),
                workload_identity: self.ctx.workload_identity.clone(),
                feed_mode: self.ctx.config.feed_mode,
                feed_range: child_range.clone(),
                owner: None,
                owner_instance_id: None,
                splitting: false,
                continuation_token: child_continuation,
                last_heartbeat_at: None,
                processed_at: self.doc.processed_at.clone(),
            };

            match self.ensure_split_child_durable(&child_doc).await {
                ChildCreateOutcome::Durable => {
                    self.is_splitting = true;
                    self.ctx.status.set_dirty_deferred(&self.doc.id, false);
                }
                ChildCreateOutcome::UncertainRetryLater => {
                    // Write outcome unknown and absence could not be verified:
                    // conservatively latch `is_splitting = true` until verified.
                    self.is_splitting = true;
                    self.ctx.status.set_dirty_deferred(&self.doc.id, false);
                    return (TopologyOutcome::RetryLater, ActorLoopState::Continue);
                }
                ChildCreateOutcome::ProvenNotCreatedRetryLater => {
                    return (TopologyOutcome::RetryLater, ActorLoopState::Continue);
                }
            }
        }

        // Stage-boundary hygiene before Stage 3 conditional parent delete.
        match self.stage_boundary_hygiene().await {
            BoundaryCheck::Proceed => {}
            BoundaryCheck::StopRequested => {
                return (TopologyOutcome::LeaseEnded, ActorLoopState::Continue);
            }
            BoundaryCheck::Lost => {
                return (
                    TopologyOutcome::LeaseEnded,
                    ActorLoopState::Exit(LeaseExitReason::Lost),
                );
            }
        }

        // Stage 3: Conditionally delete parent lease (30s capped by authority_deadline).
        let deadline = self.authority_deadline();
        if self.ctx.clock.now() >= deadline {
            self.terminate_as_lost("lease authority expired before split parent delete");
            return (
                TopologyOutcome::LeaseEnded,
                ActorLoopState::Exit(LeaseExitReason::Lost),
            );
        }

        let store = Arc::clone(&self.ctx.store);
        let workload_key = self.ctx.workload_key.clone();
        let parent_id = self.doc.id.clone();
        let expected_token = self.concurrency_token.clone();

        let delete_res = execute_lease_store_mutation(
            "split_delete_parent",
            &self.ctx.clock,
            Some(deadline),
            None,
            move |ctx| {
                let store = Arc::clone(&store);
                let workload_key = workload_key.clone();
                let parent_id = parent_id.clone();
                let expected_token = expected_token.clone();
                async move {
                    store
                        .delete(&ctx, &workload_key, &parent_id, &expected_token)
                        .await
                }
            },
        )
        .await;

        match delete_res {
            Ok(ConditionalOutcome::Applied(()) | ConditionalOutcome::NotFound) => {
                self.lease_cancel.cancel();
                self.ctx.poll_queue.remove(&self.doc.id);
                self.ctx.status.remove_lease(&self.doc.id);
                tracing::info!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.split_completed",
                    workload_name = %self.ctx.config.workload_name,
                    worker_name = %self.ctx.config.worker_name,
                    container_rid = %self.ctx.container.rid(),
                    lease_token = %self.doc.id,
                    child_count = overlapping.len(),
                    "split recovery completed and parent lease deleted"
                );
                self.ctx
                    .notifications
                    .push(ProcessorNotification::LeaseReleased {
                        lease_token: self.doc.id.clone(),
                    });
                (
                    TopologyOutcome::SplitDeleted,
                    ActorLoopState::Exit(LeaseExitReason::SplitDeleted),
                )
            }
            Ok(ConditionalOutcome::ConcurrencyMismatch) => {
                self.terminate_as_lost("split parent delete rejected with concurrency mismatch");
                (
                    TopologyOutcome::LeaseEnded,
                    ActorLoopState::Exit(LeaseExitReason::Lost),
                )
            }
            Err(err) => {
                self.record_store_error("split_delete_parent", &err, false);
                if err.is_write_not_applied() && self.ctx.clock.now() < deadline {
                    (TopologyOutcome::RetryLater, ActorLoopState::Continue)
                } else {
                    self.terminate_as_lost(&format!(
                        "split parent delete ended with uncertain or expired outcome: {err}"
                    ));
                    (
                        TopologyOutcome::LeaseEnded,
                        ActorLoopState::Exit(LeaseExitReason::Lost),
                    )
                }
            }
        }
    }

    async fn stage1_refresh_overlapping_ranges(
        &self,
    ) -> Result<Vec<crate::models::FeedRange>, StageError> {
        const BACKOFF_MS: [u64; 5] = [100, 200, 400, 800, 1600];
        let deadline = self.ctx.clock.now() + LEASE_OPERATION_TIMEOUT;
        let mut attempt = 0usize;

        loop {
            if self.is_stop_pending() {
                return Err(StageError::Stopped);
            }
            attempt += 1;

            let res = self
                .ctx
                .source
                .resolve_overlapping_online_ranges(&self.ctx.container, &self.doc.feed_range, true)
                .await;

            match res {
                Ok(ranges) => return Ok(ranges),
                Err(err) => {
                    self.ctx.status.record_lease_cosmos_error(
                        &self.doc.id,
                        "split_refresh_ranges",
                        &err,
                    );
                    log_cosmos_failure(
                        &self.ctx.config.workload_name,
                        &self.ctx.config.worker_name,
                        Some(self.ctx.container.rid()),
                        Some(&self.doc.id),
                        "split_refresh_ranges",
                        &err,
                        false,
                    );
                    self.ctx.notifications.push(ProcessorNotification::Error {
                        lease_token: Some(self.doc.id.clone()),
                        phase: "split_refresh_ranges",
                        status: Some(err.status()),
                        is_transient: err.status().is_transient(),
                        message: err.to_string(),
                    });

                    if !err.status().is_transient() || self.ctx.clock.now() >= deadline {
                        return Err(StageError::Recoverable);
                    }

                    let remaining = deadline.saturating_duration_since(self.ctx.clock.now());
                    let backoff = Duration::from_millis(
                        BACKOFF_MS
                            .get(attempt.saturating_sub(1))
                            .copied()
                            .unwrap_or(1600),
                    );
                    let wait = source_retry_after_delay(&err)
                        .unwrap_or(backoff)
                        .min(remaining);
                    if wait.is_zero() {
                        return Err(StageError::Recoverable);
                    }
                    if !sleep_or_cancel(&self.ctx.clock, wait, Some(&self.ctx.stop_signal)).await {
                        return Err(StageError::Stopped);
                    }
                }
            }
        }
    }

    /// Lists existing lease ranges strictly narrower than `self.doc.feed_range`
    /// so Stage 2 never creates duplicate overlapping children over already-created
    /// finer sub-leases after an interrupted split + physical merge.
    async fn list_strict_sublease_ranges(
        &self,
    ) -> Result<Vec<crate::models::FeedRange>, StageError> {
        let mut subleases = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            if self.is_stop_pending() {
                return Err(StageError::Stopped);
            }
            let store = Arc::clone(&self.ctx.store);
            let workload_key = self.ctx.workload_key.clone();
            let page_cont = continuation.clone();

            let page = execute_lease_store_read(
                "split_list_subleases",
                &self.ctx.clock,
                Some(&self.ctx.stop_signal),
                move |ctx| {
                    let store = Arc::clone(&store);
                    let workload_key = workload_key.clone();
                    let page_cont = page_cont.clone();
                    async move {
                        store
                            .list(&ctx, &workload_key, page_cont.as_deref(), None)
                            .await
                    }
                },
            )
            .await
            .map_err(|err| {
                if self.is_stop_pending() {
                    StageError::Stopped
                } else {
                    self.record_store_error("split_list_subleases", &err, false);
                    StageError::Recoverable
                }
            })?;

            for record in page.records {
                if let Ok(CoordinationRecord::Lease(existing)) = parse_coordination_record(
                    &record,
                    &self.ctx.workload_identity,
                    self.ctx.config.feed_mode,
                ) {
                    if existing.id != self.doc.id
                        && existing.feed_range.is_subset_of(&self.doc.feed_range)
                    {
                        subleases.push(existing.feed_range);
                    }
                }
            }

            match page.continuation {
                Some(next) if !next.is_empty() => continuation = Some(next),
                _ => return Ok(subleases),
            }
        }
    }

    /// Creates one split child lease idempotently; on `AlreadyExists` or
    /// uncertain `Unknown` error, reads back and validates without overwriting
    /// or rewinding any progress the child already made (`E-REC-04`).
    async fn ensure_split_child_durable(&self, child_doc: &LeaseDocument) -> ChildCreateOutcome {
        let Ok(payload) = CoordinationRecord::Lease(child_doc.clone()).to_json_bytes() else {
            return ChildCreateOutcome::ProvenNotCreatedRetryLater;
        };

        let store = Arc::clone(&self.ctx.store);
        let workload_key = self.ctx.workload_key.clone();
        let child_id = child_doc.id.clone();

        let create_res = execute_lease_store_mutation(
            "split_create_child",
            &self.ctx.clock,
            None,
            None,
            move |ctx| {
                let store = Arc::clone(&store);
                let workload_key = workload_key.clone();
                let child_id = child_id.clone();
                let payload = payload.clone();
                async move { store.create(&ctx, &workload_key, &child_id, &payload).await }
            },
        )
        .await;

        match create_res {
            Ok(CreateOutcome::Applied(_)) => ChildCreateOutcome::Durable,
            Ok(CreateOutcome::AlreadyExists) => self.verify_existing_split_child(child_doc).await,
            Err(err) => {
                self.record_store_error("split_create_child", &err, false);
                if err.is_write_not_applied() {
                    ChildCreateOutcome::ProvenNotCreatedRetryLater
                } else {
                    // Uncertain write outcome (transient OR permanent panic):
                    // read back to check whether the child actually landed
                    // without overwriting any progress.
                    self.verify_existing_split_child(child_doc).await
                }
            }
        }
    }

    async fn verify_existing_split_child(&self, expected: &LeaseDocument) -> ChildCreateOutcome {
        let store = Arc::clone(&self.ctx.store);
        let workload_key = self.ctx.workload_key.clone();
        let child_id = expected.id.clone();

        let read_res = execute_lease_store_read(
            "split_verify_child",
            &self.ctx.clock,
            Some(&self.ctx.stop_signal),
            move |ctx| {
                let store = Arc::clone(&store);
                let workload_key = workload_key.clone();
                let child_id = child_id.clone();
                async move { store.read(&ctx, &workload_key, &child_id).await }
            },
        )
        .await;

        let Some(record) = (match read_res {
            Ok(rec) => rec,
            Err(err) => {
                self.record_store_error("split_verify_child", &err, false);
                return ChildCreateOutcome::UncertainRetryLater;
            }
        }) else {
            return ChildCreateOutcome::ProvenNotCreatedRetryLater;
        };

        match parse_coordination_record(
            &record,
            &self.ctx.workload_identity,
            self.ctx.config.feed_mode,
        ) {
            Ok(CoordinationRecord::Lease(existing))
                if existing.id == expected.id && existing.feed_range == expected.feed_range =>
            {
                ChildCreateOutcome::Durable
            }
            Ok(_) | Err(_) => ChildCreateOutcome::UncertainRetryLater,
        }
    }

    /// Stage-boundary hygiene (Spec 0034 §8): checks `stop_requested` and runs
    /// a due heartbeat renewal if `clock.now() >= next_renewal`.
    async fn stage_boundary_hygiene(&mut self) -> BoundaryCheck {
        if self.is_stop_pending() {
            return BoundaryCheck::StopRequested;
        }
        let now = self.ctx.clock.now();
        if now >= self.authority_deadline() {
            self.terminate_as_lost("lease authority expired during split recovery");
            return BoundaryCheck::Lost;
        }
        if now >= self.next_renewal {
            match self.handle_heartbeat().await {
                ActorLoopState::Continue => {
                    // Restore split activity label after due heartbeat renewal.
                    self.ctx
                        .status
                        .set_lease_activity(&self.doc.id, LeaseActivity::RecoveringSplit);
                }
                ActorLoopState::Exit(_) => return BoundaryCheck::Lost,
            }
        }
        if self.is_stop_pending() {
            return BoundaryCheck::StopRequested;
        }
        BoundaryCheck::Proceed
    }

    // =========================================================================
    // 7. Graceful Shutdown (1-Write Atomic Flush + Release)
    // =========================================================================

    async fn handle_stop(&mut self) -> (crate::error::Result<()>, LeaseExitReason) {
        self.stop_requested = true;
        self.lease_cancel.cancel();
        self.ctx.poll_queue.remove(&self.doc.id);
        self.ctx
            .status
            .set_lease_activity(&self.doc.id, LeaseActivity::Releasing);

        let deadline = self.authority_deadline();
        let dirty_deferred = self.deferred.is_dirty() && !self.is_splitting && !self.doc.splitting;

        if self.ctx.clock.now() >= deadline {
            self.terminate_as_lost("lease authority expired before shutdown release");
            let result = if dirty_deferred {
                Err(CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
                    .with_message(format!(
                        "lease '{}' authority expired before dirty Deferred checkpoint could flush",
                        self.doc.id
                    ))
                    .build())
            } else {
                Ok(())
            };
            return (result, LeaseExitReason::Lost);
        }

        // Execute ONE atomic conditional replace:
        // - Dirty Deferred & !is_splitting: flush checkpoint + owner = null in 1 write.
        // - Clean or is_splitting: clear owner/owner_instance_id only (preserving persisted
        //   parent continuation and `splitting = true` if already fenced).
        let mut candidate = self.doc.clone();
        if dirty_deferred {
            candidate.continuation_token = self.deferred.pending_continuation.clone();
            candidate.processed_at = self.deferred.pending_processed_at.clone();
        }
        candidate.owner = None;
        candidate.owner_instance_id = None;
        candidate.last_heartbeat_at = None;

        let payload = match CoordinationRecord::Lease(candidate.clone()).to_json_bytes() {
            Ok(bytes) => bytes,
            Err(err) => {
                self.terminate_as_lost("failed to serialize lease document during shutdown");
                return (Err(err), LeaseExitReason::Lost);
            }
        };

        let store = Arc::clone(&self.ctx.store);
        let workload_key = self.ctx.workload_key.clone();
        let lease_id = self.doc.id.clone();
        let expected_token = self.concurrency_token.clone();

        let res = execute_lease_store_mutation(
            "shutdown_flush_release",
            &self.ctx.clock,
            Some(deadline),
            None,
            move |ctx| {
                let store = Arc::clone(&store);
                let workload_key = workload_key.clone();
                let lease_id = lease_id.clone();
                let expected_token = expected_token.clone();
                let payload = payload.clone();
                async move {
                    store
                        .replace(&ctx, &workload_key, &lease_id, &expected_token, &payload)
                        .await
                }
            },
        )
        .await;

        match res {
            Ok(ConditionalOutcome::Applied(new_token)) => {
                self.doc = candidate;
                self.concurrency_token = new_token;
                if dirty_deferred {
                    self.deferred.durable_sequence = self.deferred.sequence;
                    tracing::info!(
                        target: "azure_data_cosmos::change_feed",
                        event = "cfp.checkpoint_committed",
                        workload_name = %self.ctx.config.workload_name,
                        worker_name = %self.ctx.config.worker_name,
                        container_rid = %self.ctx.container.rid(),
                        lease_token = %self.doc.id,
                        reason = "shutdown",
                        "committed change feed checkpoint"
                    );
                }
                self.ctx.status.remove_lease(&self.doc.id);
                tracing::info!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.lease_released",
                    workload_name = %self.ctx.config.workload_name,
                    worker_name = %self.ctx.config.worker_name,
                    container_rid = %self.ctx.container.rid(),
                    lease_token = %self.doc.id,
                    flushed_deferred = dirty_deferred,
                    "gracefully released lease on shutdown"
                );
                self.ctx
                    .notifications
                    .push(ProcessorNotification::LeaseReleased {
                        lease_token: self.doc.id.clone(),
                    });
                (Ok(()), LeaseExitReason::Released)
            }
            Ok(ConditionalOutcome::ConcurrencyMismatch | ConditionalOutcome::NotFound) => {
                if dirty_deferred {
                    self.terminate_as_lost(
                        "shutdown atomic flush+release rejected with 412/404; dirty Deferred progress lost",
                    );
                    (
                        Err(CosmosError::builder()
                            .with_status(CosmosStatus::new(StatusCode::PreconditionFailed))
                            .with_message(format!(
                                "shutdown flush+release for lease '{}' failed concurrency check",
                                self.doc.id
                            ))
                            .build()),
                        LeaseExitReason::Lost,
                    )
                } else {
                    self.terminate_as_lost("ownership already gone during shutdown release");
                    (Ok(()), LeaseExitReason::Lost)
                }
            }
            Err(err) => {
                self.record_store_error("shutdown_flush_release", &err, true);
                self.terminate_as_lost(&format!("shutdown flush+release failed: {err}"));
                (
                    Err(CosmosError::builder()
                        .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                        .with_message(format!(
                            "shutdown flush+release failed for lease '{}': {err}",
                            self.doc.id
                        ))
                        .build()),
                    LeaseExitReason::Lost,
                )
            }
        }
    }
}

enum StageError {
    Stopped,
    Recoverable,
}

enum ChildCreateOutcome {
    Durable,
    ProvenNotCreatedRetryLater,
    UncertainRetryLater,
}

enum BoundaryCheck {
    Proceed,
    StopRequested,
    Lost,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        change_feed::processor::{
            lease_store::{LeaseStoreContext, LeaseStoreListPage, LeaseStoreRecord},
            records::ChangeFeedProcessorMode,
            source::ChangeFeedPage,
        },
        models::{
            AccountReference, ContainerProperties, EffectivePartitionKey, FeedRange,
            PartitionKeyDefinition, SystemProperties,
        },
    };
    use async_trait::async_trait;
    use std::{
        collections::HashMap,
        io,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Mutex,
        },
    };

    fn test_identity() -> WorkloadIdentity {
        WorkloadIdentity {
            workload_name: "orders".to_owned(),
            account_id: "acc1".to_owned(),
            feed_database_rid: "db-rid".to_owned(),
            feed_container_rid: "coll-rid".to_owned(),
        }
    }

    fn test_doc(
        id: &str,
        feed_range: FeedRange,
        owner: Option<&str>,
        continuation_token: Option<&str>,
        last_heartbeat_at: Option<String>,
        processed_at: Option<String>,
    ) -> LeaseDocument {
        LeaseDocument {
            id: id.to_owned(),
            workload_identity: test_identity(),
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            feed_range,
            owner: owner.map(str::to_owned),
            owner_instance_id: None,
            splitting: false,
            continuation_token: continuation_token.map(str::to_owned),
            last_heartbeat_at,
            processed_at,
        }
    }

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

    fn range(min: &str, max: &str) -> FeedRange {
        FeedRange::new(
            EffectivePartitionKey::try_from(min).unwrap(),
            EffectivePartitionKey::try_from(max).unwrap(),
        )
        .unwrap()
    }

    #[derive(Clone)]
    enum ReplaceBehavior {
        Apply,
        DelayAndApply(Duration),
        NotApplied,
        UnknownDrop,
        Conflict,
    }

    struct ScriptedLeaseStore {
        clock: Clock,
        records: Mutex<HashMap<String, (Vec<u8>, String)>>,
        next_etag: AtomicUsize,
        replace_count: AtomicUsize,
        delete_count: AtomicUsize,
        replace_script: Mutex<Vec<ReplaceBehavior>>,
    }

    impl ScriptedLeaseStore {
        fn new(clock: Clock) -> Self {
            Self {
                clock,
                records: Mutex::new(HashMap::new()),
                next_etag: AtomicUsize::new(1),
                replace_count: AtomicUsize::new(0),
                delete_count: AtomicUsize::new(0),
                replace_script: Mutex::new(Vec::new()),
            }
        }

        fn insert_doc(&self, doc: &LeaseDocument) -> String {
            let etag = format!("etag-{}", self.next_etag.fetch_add(1, Ordering::SeqCst));
            let payload = CoordinationRecord::Lease(doc.clone())
                .to_json_bytes()
                .unwrap();
            self.records
                .lock()
                .unwrap()
                .insert(doc.id.clone(), (payload, etag.clone()));
            etag
        }

        fn read_doc(&self, id: &str) -> Option<LeaseDocument> {
            let guard = self.records.lock().unwrap();
            let (payload, etag) = guard.get(id)?;
            let record = LeaseStoreRecord {
                id: id.to_owned(),
                payload: payload.clone(),
                concurrency_token: etag.clone(),
            };
            match parse_coordination_record(
                &record,
                &test_identity(),
                ChangeFeedProcessorMode::LatestVersion,
            )
            .ok()?
            {
                CoordinationRecord::Lease(doc) => Some(doc),
                _ => None,
            }
        }

        fn push_replace_behaviors(&self, behaviors: Vec<ReplaceBehavior>) {
            let mut guard = self.replace_script.lock().unwrap();
            guard.extend(behaviors);
        }
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for ScriptedLeaseStore {
        async fn validate(&self, _ctx: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
            Ok(())
        }

        async fn read(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            record_id: &str,
        ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
            let guard = self.records.lock().unwrap();
            Ok(guard
                .get(record_id)
                .map(|(payload, etag)| LeaseStoreRecord {
                    id: record_id.to_owned(),
                    payload: payload.clone(),
                    concurrency_token: etag.clone(),
                }))
        }

        async fn list(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            _continuation: Option<&str>,
            _limit: Option<u32>,
        ) -> Result<LeaseStoreListPage, LeaseStoreError> {
            let guard = self.records.lock().unwrap();
            let records = guard
                .iter()
                .map(|(id, (payload, etag))| LeaseStoreRecord {
                    id: id.clone(),
                    payload: payload.clone(),
                    concurrency_token: etag.clone(),
                })
                .collect();
            Ok(LeaseStoreListPage {
                records,
                continuation: None,
            })
        }

        async fn create(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            record_id: &str,
            payload: &[u8],
        ) -> Result<CreateOutcome, LeaseStoreError> {
            let mut guard = self.records.lock().unwrap();
            if guard.contains_key(record_id) {
                return Ok(CreateOutcome::AlreadyExists);
            }
            let etag = format!("etag-{}", self.next_etag.fetch_add(1, Ordering::SeqCst));
            guard.insert(record_id.to_owned(), (payload.to_vec(), etag.clone()));
            Ok(CreateOutcome::Applied(etag))
        }

        async fn replace(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            record_id: &str,
            expected_concurrency_token: &str,
            payload: &[u8],
        ) -> Result<ConditionalOutcome<String>, LeaseStoreError> {
            self.replace_count.fetch_add(1, Ordering::SeqCst);
            let behavior = {
                let mut script = self.replace_script.lock().unwrap();
                if script.is_empty() {
                    ReplaceBehavior::Apply
                } else {
                    script.remove(0)
                }
            };

            match behavior {
                ReplaceBehavior::Apply => {}
                ReplaceBehavior::DelayAndApply(delay) => {
                    self.clock.sleep(delay).await;
                }
                ReplaceBehavior::NotApplied => {
                    return Err(LeaseStoreError::permanent(io::Error::other(
                        "scripted permanent NotApplied",
                    ))
                    .with_write_not_applied());
                }
                ReplaceBehavior::UnknownDrop => {
                    return Err(LeaseStoreError::transient(io::Error::other(
                        "scripted dropped Unknown",
                    )));
                }
                ReplaceBehavior::Conflict => {
                    return Ok(ConditionalOutcome::ConcurrencyMismatch);
                }
            }

            let mut guard = self.records.lock().unwrap();
            let Some((stored_payload, stored_etag)) = guard.get_mut(record_id) else {
                return Ok(ConditionalOutcome::NotFound);
            };
            if stored_etag != expected_concurrency_token {
                return Ok(ConditionalOutcome::ConcurrencyMismatch);
            }
            let new_etag = format!("etag-{}", self.next_etag.fetch_add(1, Ordering::SeqCst));
            *stored_payload = payload.to_vec();
            *stored_etag = new_etag.clone();
            Ok(ConditionalOutcome::Applied(new_etag))
        }

        async fn delete(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            record_id: &str,
            expected_concurrency_token: &str,
        ) -> Result<ConditionalOutcome<()>, LeaseStoreError> {
            self.delete_count.fetch_add(1, Ordering::SeqCst);
            let mut guard = self.records.lock().unwrap();
            let Some((_, stored_etag)) = guard.get(record_id) else {
                return Ok(ConditionalOutcome::NotFound);
            };
            if stored_etag != expected_concurrency_token {
                return Ok(ConditionalOutcome::ConcurrencyMismatch);
            }
            guard.remove(record_id);
            Ok(ConditionalOutcome::Applied(()))
        }
    }

    struct ScriptedSource {
        overlapping: Mutex<Vec<FeedRange>>,
    }

    #[async_trait]
    impl ChangeFeedSource for ScriptedSource {
        async fn poll_range(
            &self,
            _container: &ContainerReference,
            _feed_range: &FeedRange,
            _mode: ChangeFeedProcessorMode,
            _start_from: &crate::models::ChangeFeedStartFrom,
            _continuation: Option<&str>,
            _max_item_count: crate::models::MaxItemCountHint,
        ) -> crate::error::Result<ChangeFeedPage> {
            unreachable!("LeaseActor unit tests drive RecoverTopology directly")
        }

        async fn resolve_overlapping_online_ranges(
            &self,
            _container: &ContainerReference,
            _feed_range: &FeedRange,
            _force_refresh: bool,
        ) -> crate::error::Result<Vec<FeedRange>> {
            Ok(self.overlapping.lock().unwrap().clone())
        }
    }

    fn spawn_test_actor(
        clock: &Clock,
        cfg: ChangeFeedProcessorConfig,
        store: Arc<ScriptedLeaseStore>,
        source: Arc<ScriptedSource>,
        doc: LeaseDocument,
    ) -> (
        mpsc::UnboundedSender<LeaseCommand>,
        mpsc::UnboundedReceiver<LeaseExit>,
        CancellationSource,
        tokio::task::JoinHandle<LeaseExit>,
    ) {
        let etag = store.insert_doc(&doc);
        let status = StatusRegistry::new(&cfg, clock.clone());
        status.register_lease(&doc.id, clock.now());
        let notifications = NotificationRingBuffer::new(32, status.clone());
        let stop = CancellationSource::new();
        let identity = test_identity();
        let ctx = LeaseActorContext {
            workload_key: identity.workload_key(),
            workload_identity: identity,
            config: Arc::new(cfg),
            container: test_container(),
            store,
            source,
            poll_queue: PollQueue::new(clock.clone()),
            status,
            notifications,
            stop_signal: stop.signal(),
            clock: clock.clone(),
        };
        let lease_cancel = CancellationSource::new();
        let actor = LeaseActor::new(ctx, doc, etag, clock.now(), lease_cancel);
        let (cmd_tx, cmd_rx) = mpsc::unbounded();
        let (exit_tx, exit_rx) = mpsc::unbounded();
        let handle = tokio::spawn(actor.run(cmd_rx, exit_tx));
        (cmd_tx, exit_rx, stop, handle)
    }

    /// U-CLK-01: +2h and -2h UTC wall-clock jumps never affect heartbeat,
    /// 300s Deferred flush, or monotonic authority cap.
    #[tokio::test]
    async fn u_clk_01_utc_jumps_do_not_affect_heartbeat_deferred_or_expiry() {
        let clock = Clock::new_test();
        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let store = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        let source = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "FF")]),
        });
        let doc = test_doc(
            "-FF",
            range("", "FF"),
            Some("worker-1"),
            Some("\"t0\""),
            Some(format_rfc3339_utc(clock.utc_now())),
            Some(format_rfc3339_utc(clock.utc_now())),
        );

        let (cmd_tx, mut exit_rx, _stop, handle) =
            spawn_test_actor(&clock, cfg, Arc::clone(&store), source, doc);
        tokio::task::yield_now().await;

        // Jump UTC forward +2h and backward -2h with ZERO monotonic advance.
        clock.advance_utc(time::Duration::hours(2));
        tokio::task::yield_now().await;
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 0);

        // Deferred Ack must NOT flush just because UTC jumped +2h!
        let (reply_tx, reply_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Ack {
                next_continuation: Some("\"t1\"".to_owned()),
                is_non_empty: true,
                callback_completed_utc: clock.utc_now(),
                reply: reply_tx,
            })
            .unwrap();
        assert_eq!(
            reply_rx.await.unwrap(),
            AckOutcome::Accepted {
                cursor: Some("\"t1\"".to_owned())
            }
        );
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 0);

        clock.advance_utc(time::Duration::hours(-4));
        tokio::task::yield_now().await;
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 0);
        assert!(exit_rx.try_recv().is_err());

        // Stop flushes dirty Deferred + releases atomically in 1 replace.
        let (stop_tx, stop_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Stop { reply: stop_tx })
            .unwrap();
        stop_rx.await.unwrap().expect("clean stop");
        assert_eq!(handle.await.unwrap().reason, LeaseExitReason::Released);
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 1);
        let final_doc = store.read_doc("-FF").unwrap();
        assert_eq!(final_doc.owner, None);
        assert_eq!(final_doc.continuation_token.as_deref(), Some("\"t1\""));
    }

    /// U-CLK-04: Pre-RPC expiry anchor (Gray & Cheriton): heartbeat replace starts
    /// at t=10s, delayed 20s, returns Applied at t=30s -> local authority expires
    /// at t=10s + 90s = t=100s (NOT t=120s).
    #[tokio::test]
    async fn u_clk_04_pre_rpc_expiry_anchor_caps_local_authority() {
        let clock = Clock::new_test();
        let mut cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        cfg.lease_renew_interval = Duration::from_secs(10);
        cfg.lease_expiration_interval = Duration::from_secs(90);

        let store = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        store.push_replace_behaviors(vec![
            ReplaceBehavior::DelayAndApply(Duration::from_secs(20)),
            ReplaceBehavior::NotApplied,
            ReplaceBehavior::NotApplied,
            ReplaceBehavior::NotApplied,
            ReplaceBehavior::NotApplied,
            ReplaceBehavior::NotApplied,
            ReplaceBehavior::NotApplied,
            ReplaceBehavior::NotApplied,
        ]);
        let source = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "FF")]),
        });
        let doc = test_doc(
            "-FF",
            range("", "FF"),
            Some("worker-1"),
            None,
            Some(format_rfc3339_utc(clock.utc_now())),
            None,
        );

        let (_cmd_tx, mut exit_rx, _stop, handle) =
            spawn_test_actor(&clock, cfg, Arc::clone(&store), source, doc);
        tokio::task::yield_now().await;

        // t=10s: heartbeat starts (pre-RPC anchor = t=10s).
        clock.advance(Duration::from_secs(10));
        tokio::task::yield_now().await;
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 1);

        // t=30s: delayed heartbeat finishes Applied; authority_deadline MUST be t=100s.
        clock.advance(Duration::from_secs(20));
        tokio::task::yield_now().await;
        assert!(exit_rx.try_recv().is_err());

        // Advance in 10s steps up to t=99s -> still alive (t=100s not yet reached).
        for _ in 0..6 {
            clock.advance(Duration::from_secs(10));
            tokio::task::yield_now().await;
        }
        clock.advance(Duration::from_secs(9));
        tokio::task::yield_now().await;
        assert!(exit_rx.try_recv().is_err(), "still valid at t=99s");

        // Advance 1s to exact t=100s (10s + 90s) -> actor MUST exit Lost immediately!
        clock.advance(Duration::from_secs(1));
        let exit = exit_rx.next().await.expect("expired at t=100s");
        assert_eq!(exit.reason, LeaseExitReason::Lost);
        handle.await.unwrap();
    }

    /// U-CLK-05: Applied checkpoint at t=9s piggybacks heartbeat and resets
    /// next_renewal to t+10s = t=19s (no redundant heartbeat at t=10s).
    #[tokio::test]
    async fn u_clk_05_checkpoint_piggybacks_heartbeat_and_resets_renewal() {
        let clock = Clock::new_test();
        let mut cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        cfg.checkpoint_policy = ChangeFeedCheckpointPolicy::Eager;
        cfg.lease_renew_interval = Duration::from_secs(10);
        cfg.lease_expiration_interval = Duration::from_secs(90);

        let store = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        let source = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "FF")]),
        });
        let doc = test_doc(
            "-FF",
            range("", "FF"),
            Some("worker-1"),
            None,
            Some(format_rfc3339_utc(clock.utc_now())),
            None,
        );

        let (cmd_tx, _exit_rx, _stop, handle) =
            spawn_test_actor(&clock, cfg, Arc::clone(&store), source, doc);
        tokio::task::yield_now().await;

        // Advance to t=9s and commit an Eager Ack.
        clock.advance(Duration::from_secs(9));
        let (tx, rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Ack {
                next_continuation: Some("\"t1\"".to_owned()),
                is_non_empty: true,
                callback_completed_utc: clock.utc_now(),
                reply: tx,
            })
            .unwrap();
        assert_eq!(
            rx.await.unwrap(),
            AckOutcome::Accepted {
                cursor: Some("\"t1\"".to_owned())
            }
        );
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 1);

        // Advance to t=18s (past original t=10s deadline): NO heartbeat should fire!
        clock.advance(Duration::from_secs(9));
        tokio::task::yield_now().await;
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 1);

        // Advance 1s to t=19s -> piggybacked renewal timer now fires!
        clock.advance(Duration::from_secs(1));
        tokio::task::yield_now().await;
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 2);

        let (stop_tx, stop_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Stop { reply: stop_tx })
            .unwrap();
        stop_rx.await.unwrap().unwrap();
        handle.await.unwrap();
    }

    /// U-CLK-06: Heartbeat NotApplied while < expiry preserves doc/token and
    /// schedules next_renewal = min(now + renew, authority_deadline) without hot spinning.
    #[tokio::test]
    async fn u_clk_06_heartbeat_not_applied_advances_renewal_without_hot_spin() {
        let clock = Clock::new_test();
        let mut cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        cfg.lease_renew_interval = Duration::from_secs(10);
        cfg.lease_expiration_interval = Duration::from_secs(90);

        let store = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        store.push_replace_behaviors(vec![ReplaceBehavior::NotApplied, ReplaceBehavior::Apply]);
        let source = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "FF")]),
        });
        let doc = test_doc(
            "-FF",
            range("", "FF"),
            Some("worker-1"),
            Some("\"t0\""),
            Some(format_rfc3339_utc(clock.utc_now())),
            None,
        );

        let (cmd_tx, mut exit_rx, _stop, handle) =
            spawn_test_actor(&clock, cfg, Arc::clone(&store), source, doc);
        tokio::task::yield_now().await;

        // t=10s: heartbeat hits NotApplied -> must NOT hot-spin at t=10..19s!
        clock.advance(Duration::from_secs(10));
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 1);
        assert!(exit_rx.try_recv().is_err());

        // t=19s: still no retry.
        clock.advance(Duration::from_secs(9));
        tokio::task::yield_now().await;
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 1);

        // t=20s: scheduled next heartbeat fires and succeeds!
        clock.advance(Duration::from_secs(1));
        tokio::task::yield_now().await;
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 2);

        let (stop_tx, stop_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Stop { reply: stop_tx })
            .unwrap();
        stop_rx.await.unwrap().unwrap();
        handle.await.unwrap();
    }

    /// 3-step split creates children from persisted continuation only (never
    /// overwrites/rewinds an already-progressed child) and deletes parent cleanly.
    #[tokio::test]
    async fn split_recovery_preserves_existing_progressed_child_and_deletes_parent() {
        let clock = Clock::new_test();
        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let store = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        // Pre-seed child 1 (`-80`) as if a previous interrupted split created it
        // and another worker already progressed it to `"child-lsn-99"`.
        store.insert_doc(&test_doc(
            "-80",
            range("", "80"),
            None,
            Some("\"child-lsn-99\""),
            None,
            Some(format_rfc3339_utc(clock.utc_now())),
        ));

        let source = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "80"), range("80", "FF")]),
        });
        let parent_doc = test_doc(
            "-FF",
            range("", "FF"),
            Some("worker-1"),
            Some("\"parent-lsn-10\""),
            Some(format_rfc3339_utc(clock.utc_now())),
            Some(format_rfc3339_utc(clock.utc_now())),
        );

        let (cmd_tx, mut exit_rx, _stop, handle) =
            spawn_test_actor(&clock, cfg, Arc::clone(&store), source, parent_doc);
        tokio::task::yield_now().await;

        // Buffer an unsaved Deferred Ack `"parent-lsn-20"` before split hits.
        let (ack_tx, ack_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Ack {
                next_continuation: Some("\"parent-lsn-20\"".to_owned()),
                is_non_empty: true,
                callback_completed_utc: clock.utc_now(),
                reply: ack_tx,
            })
            .unwrap();
        ack_rx.await.unwrap();

        // Trigger split recovery.
        let (split_tx, split_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::RecoverTopology { reply: split_tx })
            .unwrap();
        assert_eq!(split_rx.await.unwrap(), TopologyOutcome::SplitDeleted);
        assert_eq!(
            exit_rx.next().await.unwrap().reason,
            LeaseExitReason::SplitDeleted
        );
        handle.await.unwrap();

        // Parent deleted, child 1 NOT rewound, child 2 inherits persisted parent `"parent-lsn-10"`.
        assert!(store.read_doc("-FF").is_none());
        assert_eq!(
            store.read_doc("-80").unwrap().continuation_token.as_deref(),
            Some("\"child-lsn-99\"")
        );
        assert_eq!(
            store
                .read_doc("80-FF")
                .unwrap()
                .continuation_token
                .as_deref(),
            Some("\"parent-lsn-10\"")
        );
    }

    /// Physical merge (1 overlapping range) keeps logical bounds and ownership intact.
    #[tokio::test]
    async fn physical_merge_preserves_logical_bounds_and_ownership() {
        let clock = Clock::new_test();
        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let store = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        let source = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "80")]),
        });
        let doc = test_doc(
            "-80",
            range("", "80"),
            Some("worker-1"),
            Some("\"t5\""),
            Some(format_rfc3339_utc(clock.utc_now())),
            None,
        );

        let (cmd_tx, _exit_rx, _stop, handle) =
            spawn_test_actor(&clock, cfg, Arc::clone(&store), source, doc);
        tokio::task::yield_now().await;

        let (tx, rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::RecoverTopology { reply: tx })
            .unwrap();
        assert_eq!(rx.await.unwrap(), TopologyOutcome::Merged);
        assert_eq!(store.delete_count.load(Ordering::SeqCst), 0);

        let (stop_tx, stop_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Stop { reply: stop_tx })
            .unwrap();
        stop_rx.await.unwrap().unwrap();
        handle.await.unwrap();
    }

    /// Shutdown 412/404 distinction: fails on dirty Deferred flush, succeeds on clean release.
    #[tokio::test]
    async fn shutdown_conflict_fails_when_dirty_deferred_but_succeeds_when_clean() {
        // 1) Dirty Deferred + 412 -> stop returns Err.
        let clock = Clock::new_test();
        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let store = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        store.push_replace_behaviors(vec![ReplaceBehavior::Conflict]);
        let source = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "FF")]),
        });
        let doc = test_doc(
            "-FF",
            range("", "FF"),
            Some("worker-1"),
            Some("\"t0\""),
            Some(format_rfc3339_utc(clock.utc_now())),
            Some(format_rfc3339_utc(clock.utc_now())),
        );

        let (cmd_tx, _exit_rx, _stop, handle) =
            spawn_test_actor(&clock, cfg.clone(), Arc::clone(&store), source, doc.clone());
        tokio::task::yield_now().await;

        let (ack_tx, ack_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Ack {
                next_continuation: Some("\"t1\"".to_owned()),
                is_non_empty: true,
                callback_completed_utc: clock.utc_now(),
                reply: ack_tx,
            })
            .unwrap();
        ack_rx.await.unwrap();

        let (stop_tx, stop_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Stop { reply: stop_tx })
            .unwrap();
        assert!(
            stop_rx.await.unwrap().is_err(),
            "dirty Deferred 412 must fail stop"
        );
        assert_eq!(handle.await.unwrap().reason, LeaseExitReason::Lost);

        // 2) Clean lease + 412 -> stop returns Ok(()) because ownership is already gone.
        let store2 = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        store2.push_replace_behaviors(vec![ReplaceBehavior::Conflict]);
        let source2 = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "FF")]),
        });
        let (cmd_tx2, _exit_rx2, _stop2, handle2) =
            spawn_test_actor(&clock, cfg, store2, source2, doc);
        tokio::task::yield_now().await;

        let (stop_tx2, stop_rx2) = oneshot::channel();
        cmd_tx2
            .unbounded_send(LeaseCommand::Stop { reply: stop_tx2 })
            .unwrap();
        stop_rx2
            .await
            .unwrap()
            .expect("clean release 412 returns Ok(())");
        assert_eq!(handle2.await.unwrap().reason, LeaseExitReason::Lost);
    }

    /// Deferred checkpoint NotApplied keeps lease active and retries on stop().
    #[tokio::test]
    async fn deferred_checkpoint_not_applied_does_not_wedge_and_flushes_on_stop() {
        let clock = Clock::new_test();
        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let store = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        store.push_replace_behaviors(vec![ReplaceBehavior::NotApplied, ReplaceBehavior::Apply]);
        let source = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "FF")]),
        });
        let doc = test_doc(
            "-FF",
            range("", "FF"),
            Some("worker-1"),
            None,
            Some(format_rfc3339_utc(clock.utc_now())),
            None,
        );

        let (cmd_tx, mut exit_rx, _stop, handle) =
            spawn_test_actor(&clock, cfg, Arc::clone(&store), source, doc);
        tokio::task::yield_now().await;

        let (tx, rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Ack {
                next_continuation: Some("\"t1\"".to_owned()),
                is_non_empty: true,
                callback_completed_utc: clock.utc_now(),
                reply: tx,
            })
            .unwrap();
        assert_eq!(
            rx.await.unwrap(),
            AckOutcome::Accepted {
                cursor: Some("\"t1\"".to_owned())
            }
        );
        assert!(exit_rx.try_recv().is_err(), "lease stays active");

        let (stop_tx, stop_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Stop { reply: stop_tx })
            .unwrap();
        stop_rx.await.unwrap().expect("stop flushes dirty deferred");
        assert_eq!(handle.await.unwrap().reason, LeaseExitReason::Released);
        assert_eq!(
            store.read_doc("-FF").unwrap().continuation_token.as_deref(),
            Some("\"t1\"")
        );
    }

    /// Unknown heartbeat failure immediately ends lease without releasing.
    #[tokio::test]
    async fn unknown_heartbeat_ends_lease_and_skips_release() {
        let clock = Clock::new_test();
        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let store = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        store.push_replace_behaviors(vec![ReplaceBehavior::UnknownDrop]);
        let source = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "FF")]),
        });
        let doc = test_doc(
            "-FF",
            range("", "FF"),
            Some("worker-1"),
            None,
            Some(format_rfc3339_utc(clock.utc_now())),
            None,
        );

        let (_cmd_tx, mut exit_rx, _stop, handle) =
            spawn_test_actor(&clock, cfg, Arc::clone(&store), source, doc);
        tokio::task::yield_now().await;

        clock.advance(Duration::from_secs(10));
        let exit = exit_rx.next().await.expect("unknown heartbeat exits Lost");
        assert_eq!(exit.reason, LeaseExitReason::Lost);
        handle.await.unwrap();
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 1);
    }

    /// Stage-boundary hygiene: slow split executes a due heartbeat renewal
    /// between stages so ownership does not drift toward lease_expiration_interval.
    #[tokio::test]
    async fn split_stage_boundary_runs_due_heartbeat_renewal() {
        let clock = Clock::new_test();
        let mut cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        cfg.lease_renew_interval = Duration::from_secs(10);
        cfg.lease_expiration_interval = Duration::from_secs(90);

        let store = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        let source = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "80"), range("80", "FF")]),
        });
        let doc = test_doc(
            "-FF",
            range("", "FF"),
            Some("worker-1"),
            Some("\"p1\""),
            Some(format_rfc3339_utc(clock.utc_now())),
            None,
        );

        let (cmd_tx, mut exit_rx, _stop, handle) =
            spawn_test_actor(&clock, cfg, Arc::clone(&store), source, doc);
        tokio::task::yield_now().await;

        // Advance right up to 10s so next_renewal is due when RecoverTopology hits Stage 2 boundary.
        clock.advance(Duration::from_secs(10));
        let (split_tx, split_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::RecoverTopology { reply: split_tx })
            .unwrap();
        assert_eq!(split_rx.await.unwrap(), TopologyOutcome::SplitDeleted);
        assert_eq!(
            exit_rx.next().await.unwrap().reason,
            LeaseExitReason::SplitDeleted
        );
        handle.await.unwrap();

        // At least 1 heartbeat replace ran before Stage 3 delete, and parent is deleted.
        assert!(store.replace_count.load(Ordering::SeqCst) >= 1);
        assert!(store.read_doc("-FF").is_none());
        assert!(store.read_doc("-80").is_some());
        assert!(store.read_doc("80-FF").is_some());
    }

    /// Idle 304 after Deferred `max_interval` elapses flushes dirty Deferred
    /// progress without modifying `processed_at` for the unchanged empty poll.
    #[tokio::test]
    async fn deferred_dirty_progress_flushes_on_idle_304_preserving_processed_at() {
        let clock = Clock::new_test();
        let mut cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        cfg.checkpoint_policy = ChangeFeedCheckpointPolicy::Deferred {
            max_interval: Duration::from_secs(30),
        };
        cfg.lease_renew_interval = Duration::from_secs(60);
        cfg.lease_expiration_interval = Duration::from_secs(180);

        let store = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        let source = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "FF")]),
        });
        let doc = test_doc(
            "-FF",
            range("", "FF"),
            Some("worker-1"),
            Some("\"t0\""),
            Some(format_rfc3339_utc(clock.utc_now())),
            Some(format_rfc3339_utc(clock.utc_now())),
        );

        let (cmd_tx, _exit_rx, _stop, handle) =
            spawn_test_actor(&clock, cfg, Arc::clone(&store), source, doc);
        tokio::task::yield_now().await;

        // Accept a non-empty batch inside the 30s Deferred window (stays dirty in RAM).
        clock.advance(Duration::from_secs(5));
        clock.advance_utc(time::Duration::seconds(5));
        let batch_completed_utc = clock.utc_now();
        let expected_processed_at = format_rfc3339_utc(batch_completed_utc);

        let (ack_tx, ack_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Ack {
                next_continuation: Some("\"t1\"".to_owned()),
                is_non_empty: true,
                callback_completed_utc: batch_completed_utc,
                reply: ack_tx,
            })
            .unwrap();
        ack_rx.await.unwrap();
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 0);

        // Advance past 30s max_interval AND advance UTC further, then send an idle unchanged 304 Ack.
        clock.advance(Duration::from_secs(30));
        clock.advance_utc(time::Duration::seconds(30));
        let (idle_tx, idle_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Ack {
                next_continuation: Some("\"t1\"".to_owned()),
                is_non_empty: false,
                callback_completed_utc: clock.utc_now(),
                reply: idle_tx,
            })
            .unwrap();
        assert_eq!(
            idle_rx.await.unwrap(),
            AckOutcome::Accepted {
                cursor: Some("\"t1\"".to_owned())
            }
        );

        // Dirty Deferred progress flushed to storage while preserving the original
        // batch's `processed_at` (NOT overwritten with the later idle 304 timestamp!).
        assert_eq!(store.replace_count.load(Ordering::SeqCst), 1);
        let persisted = store.read_doc("-FF").unwrap();
        assert_eq!(persisted.continuation_token.as_deref(), Some("\"t1\""));
        assert_eq!(
            persisted.processed_at.as_deref(),
            Some(expected_processed_at.as_str())
        );

        let (stop_tx, stop_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::Stop { reply: stop_tx })
            .unwrap();
        stop_rx.await.unwrap().unwrap();
        handle.await.unwrap();
    }

    /// MW-ACT-07: Pre-Split CAS Fence prevents a stolen victim with a stale ETag
    /// from creating rewound children; thief fences parent and creates children
    /// at its advanced continuation (`LSN = 6`).
    #[tokio::test]
    async fn pre_split_cas_fence_prevents_stolen_victim_from_rewinding_children() {
        let clock = Clock::new_test();
        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-victim",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let store = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        let source = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "80"), range("80", "FF")]),
        });
        let doc = test_doc(
            "-FF",
            range("", "FF"),
            Some("worker-victim"),
            Some("\"5\""),
            Some(format_rfc3339_utc(clock.utc_now())),
            Some(format_rfc3339_utc(clock.utc_now())),
        );

        let (victim_tx, mut victim_exit, _stop, victim_handle) =
            spawn_test_actor(&clock, cfg, Arc::clone(&store), Arc::clone(&source), doc);
        tokio::task::yield_now().await;

        // Thief steals `-FF` and advances its durable continuation to LSN "6" with a fresh ETag.
        let mut thief_doc = test_doc(
            "-FF",
            range("", "FF"),
            Some("worker-thief"),
            Some("\"6\""),
            Some(format_rfc3339_utc(clock.utc_now())),
            Some(format_rfc3339_utc(clock.utc_now())),
        );
        thief_doc.owner_instance_id = Some("inst-thief".to_owned());
        let thief_cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-thief",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let (thief_tx, mut thief_exit, _stop2, thief_handle) =
            spawn_test_actor(&clock, thief_cfg, Arc::clone(&store), source, thief_doc);
        tokio::task::yield_now().await;

        // Victim hits 410 -> Stage 2 Pre-Split CAS Fence MUST fail with 412,
        // create 0 children, and exit LeaseLost!
        let (v_tx, v_rx) = oneshot::channel();
        victim_tx
            .unbounded_send(LeaseCommand::RecoverTopology { reply: v_tx })
            .unwrap();
        assert_eq!(v_rx.await.unwrap(), TopologyOutcome::LeaseEnded);
        assert_eq!(
            victim_exit.next().await.unwrap().reason,
            LeaseExitReason::Lost
        );
        victim_handle.await.unwrap();
        assert!(
            store.read_doc("-80").is_none() && store.read_doc("80-FF").is_none(),
            "stolen victim must create ZERO children when pre-split fence hits 412"
        );

        // Thief hits 410 -> Stage 2 fences parent (splitting=true) and creates children at LSN "6".
        let (t_tx, t_rx) = oneshot::channel();
        thief_tx
            .unbounded_send(LeaseCommand::RecoverTopology { reply: t_tx })
            .unwrap();
        assert_eq!(t_rx.await.unwrap(), TopologyOutcome::SplitDeleted);
        assert_eq!(
            thief_exit.next().await.unwrap().reason,
            LeaseExitReason::SplitDeleted
        );
        thief_handle.await.unwrap();

        assert!(store.read_doc("-FF").is_none());
        assert_eq!(
            store.read_doc("-80").unwrap().continuation_token.as_deref(),
            Some("\"6\"")
        );
        assert_eq!(
            store
                .read_doc("80-FF")
                .unwrap()
                .continuation_token
                .as_deref(),
            Some("\"6\"")
        );
    }

    /// MW-ACT-09: Split still validates and deletes obsolete parent when another
    /// host already created both children, without rewinding child continuations.
    #[tokio::test]
    async fn split_still_deletes_parent_when_peer_already_created_children() {
        let clock = Clock::new_test();
        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let store = Arc::new(ScriptedLeaseStore::new(clock.clone()));
        let source = Arc::new(ScriptedSource {
            overlapping: Mutex::new(vec![range("", "80"), range("80", "FF")]),
        });

        // Pre-populate BOTH children already progressed by a peer.
        store.insert_doc(&test_doc(
            "-80",
            range("", "80"),
            Some("worker-peer"),
            Some("\"child-L-99\""),
            Some(format_rfc3339_utc(clock.utc_now())),
            None,
        ));
        store.insert_doc(&test_doc(
            "80-FF",
            range("80", "FF"),
            Some("worker-peer"),
            Some("\"child-R-99\""),
            Some(format_rfc3339_utc(clock.utc_now())),
            None,
        ));

        let parent = test_doc(
            "-FF",
            range("", "FF"),
            Some("worker-1"),
            Some("\"parent-0\""),
            Some(format_rfc3339_utc(clock.utc_now())),
            None,
        );
        let (cmd_tx, mut exit_rx, _stop, handle) =
            spawn_test_actor(&clock, cfg, Arc::clone(&store), source, parent);
        tokio::task::yield_now().await;

        let (reply_tx, reply_rx) = oneshot::channel();
        cmd_tx
            .unbounded_send(LeaseCommand::RecoverTopology { reply: reply_tx })
            .unwrap();
        assert_eq!(reply_rx.await.unwrap(), TopologyOutcome::SplitDeleted);
        assert_eq!(
            exit_rx.next().await.unwrap().reason,
            LeaseExitReason::SplitDeleted
        );
        handle.await.unwrap();

        assert!(store.read_doc("-FF").is_none(), "obsolete parent deleted");
        assert_eq!(
            store.read_doc("-80").unwrap().continuation_token.as_deref(),
            Some("\"child-L-99\"")
        );
        assert_eq!(
            store
                .read_doc("80-FF")
                .unwrap()
                .continuation_token
                .as_deref(),
            Some("\"child-R-99\"")
        );
    }
}
