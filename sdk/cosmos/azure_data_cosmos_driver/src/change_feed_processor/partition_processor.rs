// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use crate::{
    change_feed::processor::{
        alerts::{AlertQueue, SkipRisk},
        batch_delivery::{Acknowledgement, PendingBatch},
        change_feed_source::{
            is_topology_change_error, source_retry_after_delay, SOURCE_IO_TIMEOUT,
            SOURCE_READ_MAX_ATTEMPTS,
        },
        config::{log_cosmos_failure, StatusRegistry},
        lease_actor::{CheckpointOutcome, LeaseActorFactory, LeaseHandle},
        lease_store::CancellationSignal,
        lease_store_records::{invalid_record, Checkpoint, DurableCheckpoint},
        topology_recovery::TopologyCoordinator,
        BatchAckHandle, ChangeFeedCheckpointPolicy, ChangeFeedPage, ChangeFeedProcessorConfig,
        ChangeFeedSource, LeaseActivity, ReadyBatch,
    },
    clock::Clock,
    error::{CosmosError, CosmosStatus, Result},
    models::{ContainerReference, FeedRange},
    timeout::with_timeout,
};
use async_lock::{Semaphore, SemaphoreGuardArc};
use azure_core::http::StatusCode;
use futures::{
    channel::{mpsc, oneshot},
    FutureExt,
};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use time::OffsetDateTime;

enum ReadPosition {
    Resume(Option<String>),
    Pending(Checkpoint),
    Splitting(Option<DurableCheckpoint>),
}

impl ReadPosition {
    fn continuation(&self) -> Option<&str> {
        match self {
            Self::Resume(token) => token.as_deref(),
            Self::Pending(progress) => Some(&progress.continuation_token),
            Self::Splitting(saved) => saved
                .as_ref()
                .map(|c| c.position().continuation_token.as_str()),
        }
    }
}

pub(super) struct PartitionProcessor<'a> {
    id: String,
    range: FeedRange,
    container: &'a ContainerReference,
    source: &'a dyn ChangeFeedSource,
    config: &'a ChangeFeedProcessorConfig,
    capacity: &'a Arc<Semaphore>,
    ready: &'a mpsc::UnboundedSender<PendingBatch>,
    lease: LeaseHandle,
    topology: TopologyCoordinator<'a>,
    status: &'a StatusRegistry,
    alerts: Option<&'a AlertQueue>,
    clock: &'a Clock,
    shutdown: &'a CancellationSignal,
    period: CancellationSignal,
    position: ReadPosition,
    last_checkpoint: Option<Instant>,
}

impl<'a> PartitionProcessor<'a> {
    pub(super) fn new(
        run: &'a LeaseActorFactory,
        id: String,
        range: FeedRange,
        lease: LeaseHandle,
        initial_checkpoint: Option<DurableCheckpoint>,
        period: CancellationSignal,
    ) -> Self {
        let last_checkpoint = initial_checkpoint.as_ref().map(|_| run.clock.now());
        Self {
            id,
            range,
            container: &run.container,
            source: run.source.as_ref(),
            config: &run.config,
            capacity: &run.poll_capacity,
            ready: &run.batch_tx,
            lease,
            topology: TopologyCoordinator::new(
                run.store.as_ref(),
                &run.workload_key,
                run.config.feed_mode,
                &run.clock,
                &run.shutdown,
            ),
            status: &run.status,
            alerts: run.alerts.as_deref(),
            clock: &run.clock,
            shutdown: &run.shutdown,
            period,
            position: ReadPosition::Resume(
                initial_checkpoint.map(|c| c.into_position().continuation_token),
            ),
            last_checkpoint,
        }
    }

    pub(super) async fn run(mut self) -> Result<()> {
        let shutdown = self.shutdown;
        let period = self.period.clone();
        // Cancellation drops pending reads, permit requests and delivery waits,
        // but a batch already taken by the SDK keeps its permit.
        futures::select_biased! {
            () = shutdown.cancelled().fuse() => Ok(()),
            () = period.cancelled().fuse() => Ok(()),
            result = self.process().fuse() => result,
        }
    }

    fn can_process(&self) -> bool {
        self.lease.is_owned() && !self.shutdown.is_cancelled() && !self.period.is_cancelled()
    }

    async fn process(&mut self) -> Result<()> {
        let mut next_read = self.clock.now();
        let mut attempts = 0;
        let mut remapped = false;
        loop {
            if !self.can_process() {
                return Ok(());
            }
            self.status
                .set_lease_activity(&self.id, LeaseActivity::Idle);
            let now = self.clock.now();
            if let Some(deadline) = self.checkpoint_deadline(now) {
                if now >= deadline {
                    if !self.persist(&mut next_read).await? {
                        return Ok(());
                    }
                    continue;
                }
                if deadline < next_read {
                    self.clock.sleep(deadline - now).await;
                    continue;
                }
            }
            if now < next_read {
                self.clock.sleep(next_read - now).await;
                continue;
            }

            #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
            crate::change_feed::processor::test_support::observe(|store| {
                store.mark(
                    crate::change_feed::processor::test_support::Op::Queue,
                    &self.id,
                );
            });
            let permit = self.capacity.acquire_arc().await;
            if !self.can_process() {
                return Ok(());
            }
            let now = self.clock.now();
            if self.checkpoint_deadline(now).is_some_and(|d| d <= now) {
                continue;
            }
            self.status
                .set_lease_activity(&self.id, LeaseActivity::PollingSource);
            attempts += 1;
            let read = self.source.poll_range(
                self.container,
                &self.range,
                self.config.feed_mode,
                &self.config.start_from,
                self.position.continuation(),
                self.config.max_item_count,
            );
            let result = with_timeout(SOURCE_IO_TIMEOUT, read, self.clock.clone())
                .await
                .unwrap_or_else(|_| {
                    Err(CosmosError::builder()
                        .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
                        .with_message("change feed read timed out")
                        .build())
                });
            let completed = self.clock.now();
            self.status.record_poll_completed(&self.id);
            if !self.can_process() {
                return Ok(());
            }
            let page = match result {
                Ok(page) => page,
                Err(error) => {
                    drop(permit);
                    if is_topology_change_error(&error) {
                        attempts = 0;
                        self.status
                            .set_lease_activity(&self.id, LeaseActivity::RecoveringSplit);
                        let immediate = match self.recover_topology().await {
                            Ok(()) if !matches!(self.position, ReadPosition::Splitting(_)) => {
                                let first = !remapped;
                                remapped = true;
                                first
                            }
                            Ok(()) => false,
                            Err(error) => {
                                if self.can_process() {
                                    self.report_error("topology", &error);
                                }
                                false
                            }
                        };
                        next_read = self.clock.now();
                        if !immediate {
                            next_read += self.config.feed_poll_delay;
                        }
                        continue;
                    }
                    if attempts < SOURCE_READ_MAX_ATTEMPTS {
                        if let Some(delay) = source_retry_after_delay(&error) {
                            next_read = completed + delay;
                            continue;
                        }
                    }
                    self.report_error("read", &error);
                    next_read = completed + self.config.feed_poll_delay;
                    attempts = 0;
                    continue;
                }
            };
            attempts = 0;
            remapped = false;
            if matches!(self.position, ReadPosition::Splitting(_)) {
                return Err(invalid_record(
                    "cannot advance a split parent with unresolved child coverage",
                ));
            }
            let continuation = page
                .continuation_token
                .as_ref()
                .filter(|token| !token.trim().is_empty())
                .ok_or_else(|| invalid_record("change feed page has no usable continuation"))?
                .clone();
            if page.items.is_empty() {
                drop(permit);
                next_read = completed + self.config.feed_poll_delay;
                if self.position.continuation() != Some(continuation.as_str()) {
                    self.accept(continuation, OffsetDateTime::now_utc());
                }
                continue;
            }
            if !self.can_process() {
                return Ok(());
            }
            let Some((processed_at, ack_completed)) = self.deliver(page, permit).await? else {
                if self.can_process() && self.position.continuation().is_none() {
                    if let Some(alerts) = self.alerts {
                        alerts.warn_if_restarting_from_now(
                            &self.id,
                            &self.config.start_from,
                            SkipRisk::AbandonedFirstPage,
                        );
                    }
                }
                next_read = self.clock.now() + self.config.feed_poll_delay;
                continue;
            };
            if !self.can_process() {
                return Ok(());
            }
            self.accept(continuation, processed_at);
            self.status.record_batch_acked(&self.id);
            next_read = self.clock.now();
            let active = if self
                .checkpoint_deadline(next_read)
                .is_some_and(|d| d <= next_read)
            {
                self.persist(&mut next_read).await?
            } else {
                true
            };
            let _ = ack_completed.send(());
            if !active {
                return Ok(());
            }
        }
    }

    async fn recover_topology(&mut self) -> Result<()> {
        let children = self
            .topology
            .resolve_ranges(self.source, self.container, &self.lease, &self.range)
            .await?;
        if children.len() == 1 || !self.can_process() {
            return Ok(());
        }
        if !matches!(self.position, ReadPosition::Splitting(_)) {
            let saved = self.lease.begin_split().await?;
            self.position = ReadPosition::Splitting(saved);
            self.status.set_dirty_deferred(&self.id, false);
        }
        if let ReadPosition::Splitting(saved) = &self.position {
            self.topology
                .recover_split(
                    self.source,
                    &mut self.lease,
                    &self.range,
                    &children,
                    saved.as_ref(),
                    || {
                        if let Some(alerts) = self.alerts {
                            alerts.warn_if_restarting_from_now(
                                &self.id,
                                &self.config.start_from,
                                SkipRisk::SplitWithoutCheckpoint,
                            );
                        }
                    },
                )
                .await?;
        }
        Ok(())
    }

    async fn deliver(
        &self,
        page: ChangeFeedPage,
        permit: SemaphoreGuardArc,
    ) -> Result<Option<Acknowledgement>> {
        let (reply, decision) = oneshot::channel();
        let batch = Arc::new(Mutex::new(Some(ReadyBatch {
            lease_token: self.id.clone(),
            items: page.items,
            diagnostics: page.diagnostics,
            ack_handle: BatchAckHandle::new(permit, reply),
        })));
        self.status
            .set_lease_activity(&self.id, LeaseActivity::BufferedForHost);
        self.ready
            .unbounded_send(PendingBatch::new(
                &batch,
                self.period.clone(),
                self.status.clone(),
            ))
            .map_err(|_| invalid_record("batch receiver closed"))?;
        // Closing the reply without an acknowledgement abandons the entire page.
        Ok(decision.await.ok())
    }

    fn accept(&mut self, continuation_token: String, processed_at: OffsetDateTime) {
        self.position = ReadPosition::Pending(Checkpoint {
            continuation_token,
            processed_at: Some(processed_at),
        });
        if matches!(
            self.config.checkpoint_policy,
            ChangeFeedCheckpointPolicy::Deferred { .. }
        ) {
            self.status.set_dirty_deferred(&self.id, true);
        }
    }

    fn checkpoint_deadline(&self, now: Instant) -> Option<Instant> {
        if !matches!(self.position, ReadPosition::Pending(_)) {
            return None;
        }
        Some(
            match (self.config.checkpoint_policy, self.last_checkpoint) {
                (ChangeFeedCheckpointPolicy::Deferred { max_interval }, Some(saved)) => {
                    saved + max_interval
                }
                _ => now,
            },
        )
    }

    async fn persist(&mut self, next_read: &mut Instant) -> Result<bool> {
        let ReadPosition::Pending(candidate) = &mut self.position else {
            return Ok(true);
        };
        let outcome = self.lease.checkpoint(candidate.clone()).await?;
        self.status.set_dirty_deferred(&self.id, false);
        match outcome {
            CheckpointOutcome::Persisted => {
                self.last_checkpoint = Some(self.clock.now());
                self.position =
                    ReadPosition::Resume(Some(std::mem::take(&mut candidate.continuation_token)));
            }
            CheckpointOutcome::Replay(saved, hint) => {
                if saved.is_none() && self.can_process() {
                    if let Some(alerts) = self.alerts {
                        alerts.warn_if_restarting_from_now(
                            &self.id,
                            &self.config.start_from,
                            SkipRisk::CheckpointReplay,
                        );
                    }
                }
                self.position =
                    ReadPosition::Resume(saved.map(|c| c.into_position().continuation_token));
                let delay = hint
                    .filter(|hint| !hint.is_zero())
                    .unwrap_or_else(|| self.config.feed_poll_delay.max(Duration::from_millis(100)));
                *next_read = self.clock.now() + delay;
            }
            CheckpointOutcome::LeaseOwnershipLost
            | CheckpointOutcome::Stopped
            | CheckpointOutcome::Failed => return Ok(false),
        }
        Ok(true)
    }

    fn report_error(&self, phase: &'static str, error: &CosmosError) {
        self.status
            .record_lease_cosmos_error(&self.id, phase, error);
        log_cosmos_failure(
            &self.config.workload_name,
            &self.config.worker_name,
            Some(self.container.rid()),
            Some(&self.id),
            phase,
            error,
            false,
        );
    }
}

#[cfg(all(test, feature = "__internal_in_memory_emulator"))]
mod tests {
    use super::{ChangeFeedCheckpointPolicy as Policy, Duration, OffsetDateTime, ReadyBatch};
    use crate::change_feed::processor::{
        test_support::{
            config, deferred, ms, record, secs, with_test_runtime, Action, Alerts, LeaseDiagnostic,
            Op, TestRuntime, A, TICK,
        },
        DriverProcessorRuntime, LeaseFailureSummary, LeaseStoreError,
    };
    use serde_json::Value;
    use std::{pin::pin, sync::Arc};
    use time::format_description::well_known::Rfc3339;
    use tracing::instrument::WithSubscriber;

    async fn deliver_batch(
        runtime: &TestRuntime,
        worker: &DriverProcessorRuntime,
        position: &str,
    ) -> ReadyBatch {
        runtime.feed.deliver(A, position);
        let batch = worker
            .next_batch()
            .await
            .expect("worker stopped before delivery");
        assert_eq!(batch.lease_token, A);
        batch
    }

    async fn start_with_pending_batch(
        runtime: &TestRuntime,
        worker: &DriverProcessorRuntime,
        position: &str,
    ) -> ReadyBatch {
        worker.start().await.unwrap();
        runtime.settle().await;
        deliver_batch(runtime, worker, position).await
    }

    fn attempted_positions(runtime: &TestRuntime) -> Vec<String> {
        runtime
            .trace
            .writes(A)
            .iter()
            .map(|write| {
                write.body["continuation_token"]
                    .as_str()
                    .expect("missing checkpoint position")
                    .to_owned()
            })
            .collect()
    }

    fn poll_positions(runtime: &TestRuntime) -> Vec<String> {
        runtime
            .trace
            .calls(Op::Poll, A)
            .into_iter()
            .map(|event| event.token)
            .collect()
    }

    fn assert_no_replay_request(runtime: &TestRuntime) {
        assert!(
            runtime.trace.calls(Op::Queue, A).is_empty(),
            "A queued early at {:?}",
            runtime.trace.times(Op::Queue, A)
        );
        assert!(
            runtime.trace.calls(Op::Poll, A).is_empty(),
            "A polled early at {:?}",
            runtime.trace.times(Op::Poll, A)
        );
    }

    fn last_error(worker: &DriverProcessorRuntime) -> LeaseFailureSummary {
        worker
            .status()
            .leases
            .into_iter()
            .find(|lease| lease.lease_token == A)
            .and_then(|lease| lease.last_error)
            .expect("missing checkpoint error for lease A")
    }

    async fn assert_same_period_replay_at(runtime: &TestRuntime, at: Duration, position: &str) {
        let writes_before_wait = runtime.trace.writes(A).len();
        runtime.advance(at - runtime.trace.now() - TICK).await;
        assert_no_replay_request(runtime);
        runtime.advance(TICK).await;
        assert_eq!(
            runtime.trace.writes(A).len(),
            writes_before_wait,
            "unexpected checkpoint retry"
        );
        assert_eq!(runtime.trace.times(Op::Poll, A), [at]);
        assert_eq!(runtime.trace.calls(Op::Poll, A)[0].token, position);
        assert!(runtime.trace.calls(Op::Finished, A).is_empty());
        assert!(runtime.trace.calls(Op::Started, A).is_empty());
    }

    fn assert_saved_before_next_poll(runtime: &TestRuntime, since: usize, position: &str) {
        assert_eq!(
            runtime.trace.events()[since..]
                .iter()
                .map(|e| e.op)
                .collect::<Vec<_>>(),
            [Op::Read, Op::Replace, Op::Commit, Op::Queue, Op::Poll]
        );
        assert_eq!(runtime.store.body(A)["continuation_token"], position);
    }

    fn assert_guarded_release(runtime: &TestRuntime, token: &str, mut expected: Value) {
        let reads = runtime.trace.calls(Op::Read, A);
        assert_eq!(
            reads.len(),
            2,
            "missing fresh guarded release read after unknown checkpoint outcome; stored {}/{}, owner={}",
            runtime.store.stored(A).concurrency_token,
            expected["continuation_token"],
            runtime.store.body(A)["owner"]
        );
        assert_eq!(reads[1].token, token);
        let writes = runtime.trace.writes(A);
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[1].token, token);
        expected["owner"] = Value::Null;
        assert_eq!(writes[1].body, expected);
        assert_eq!(runtime.store.body(A), expected);
    }

    // A failure at 6s leaves a renewal at 10s inside the default 5s replay wait.
    const ACK_AT: Duration = secs(6);

    async fn pending_eager_batch_at_c120(
        runtime: &TestRuntime,
    ) -> (Arc<DriverProcessorRuntime>, ReadyBatch, Alerts) {
        runtime.store.seed_unowned(A, "C100");
        let worker = runtime.worker(config(Policy::Eager).with_poller_count(1));
        let alerts = Alerts::start_worker(runtime, &worker).await;
        let batch = deliver_batch(runtime, &worker, "C120").await;
        assert_eq!(runtime.store.stored(A).concurrency_token, "e1");
        runtime.trace.clear();
        (worker, batch, alerts)
    }

    fn assert_confirmed_loss_after_conflict(runtime: &TestRuntime, lost: &LeaseDiagnostic) {
        assert_eq!(runtime.trace.writes(A)[0].token, "e1");
        assert_eq!(
            runtime.trace.operations(A),
            [Op::Read, Op::Replace, Op::Read, Op::Finished]
        );
        assert!(!runtime.tasks.owns_lease_locally(A));
        lost.assert_reported();
    }

    fn assert_period_ended_without_resubmission(runtime: &TestRuntime, alerts: &mut Alerts) {
        alerts.assert_one(A, "lease_checkpoint_failed");
        assert_eq!(runtime.trace.calls(Op::Finished, A).len(), 1);
        assert!(runtime.trace.calls(Op::Poll, A).is_empty());
        let writes = runtime.trace.writes(A);
        assert_eq!(writes[0].body["continuation_token"], "C120");
        assert_eq!(
            writes.iter().filter(|e| !e.body["owner"].is_null()).count(),
            1,
            "must not resubmit an unconfirmed checkpoint"
        );
    }

    fn assert_saved_with_fresh_version(
        runtime: &TestRuntime,
        old: &Value,
        before: OffsetDateTime,
        after: OffsetDateTime,
    ) {
        assert_eq!(
            runtime.trace.operations(A),
            [Op::Read, Op::Replace, Op::Commit, Op::Queue, Op::Poll]
        );
        assert_eq!(runtime.trace.writes(A)[0].token, "e2");
        assert_eq!(runtime.store.stored(A).concurrency_token, "e3");
        let saved = runtime.store.body(A);
        assert_eq!(saved["continuation_token"], "C120");
        let processed =
            OffsetDateTime::parse(saved["processed_at"].as_str().unwrap(), &Rfc3339).unwrap();
        assert!((before..=after).contains(&processed));
        assert_ne!(saved["last_heartbeat_at"], old["last_heartbeat_at"]);
        assert_eq!(runtime.trace.writes(A)[0].body, saved);
    }

    async fn assert_local_stop_preserves_checkpoint(
        runtime: &TestRuntime,
        worker: &DriverProcessorRuntime,
    ) {
        let saved = runtime.store.stored(A);
        runtime.trace.clear();
        worker.stop().await.expect("stop after checkpoint");
        assert_eq!(runtime.trace.operations(A), [Op::Finished]);
        assert_eq!(
            runtime.store.stored(A),
            saved,
            "stop mutated the saved lease"
        );
    }

    async fn assert_replay_after_renewal(
        runtime: &TestRuntime,
        worker: &DriverProcessorRuntime,
        failed: Duration,
    ) {
        let attempts = runtime.trace.writes(A).len();
        assert!(runtime.tasks.owns_lease_locally(A) && runtime.tasks.poll_permit_available());
        assert!(!worker.status().leases[0].has_dirty_deferred);
        assert_eq!(runtime.store.body(A)["continuation_token"], "C100");

        runtime.advance(secs(10) - failed).await;
        let writes = runtime.trace.writes(A);
        assert_eq!(writes.len(), attempts + 1, "expected only the renewal");
        let renewal = &writes[attempts];
        assert_eq!(renewal.at, secs(10));
        assert_eq!(renewal.body["continuation_token"], "C100");
        assert_eq!(renewal.body["owner"], "worker-a");
        assert_same_period_replay_at(runtime, failed + secs(5), "C100").await;
    }

    async fn acknowledge_through_retry_backoff(runtime: &TestRuntime, batch: ReadyBatch) {
        let mut ack = pin!(batch.ack_handle.ack());
        assert!(futures::poll!(&mut ack).is_pending());
        runtime.settle().await;
        assert!(futures::poll!(&mut ack).is_pending());
        runtime.finish_backoffs().await;
        ack.await;
        runtime.settle().await;
    }

    #[test]
    fn eager_saves_from_a_fresh_read_on_acknowledgement() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(Policy::Eager));
            worker.start().await.unwrap();
            runtime.settle().await;
            runtime.trace.clear();
            let batch = deliver_batch(runtime, &worker, "C120").await;
            store.seed(record(A, "e2", Some("worker-a"), Some("C100")));
            let old = store.body(A);
            assert!(
                runtime.trace.calls(Op::Read, A).is_empty() && runtime.trace.writes(A).is_empty()
            );
            runtime.trace.clear();

            let before = OffsetDateTime::now_utc();
            batch.ack_handle.ack().await;
            let after = OffsetDateTime::now_utc();
            runtime.settle().await;
            assert_saved_with_fresh_version(runtime, &old, before, after);
            assert_local_stop_preserves_checkpoint(runtime, &worker).await;
        });
    }

    #[test]
    fn checkpoint_queues_behind_renewal() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(Policy::Eager).with_poller_count(1));
            let batch = start_with_pending_batch(runtime, &worker, "C120").await;
            assert_eq!(store.stored(A).concurrency_token, "e1");
            runtime.trace.clear();

            let renewal = store.hold(Op::Replace, A);
            runtime.advance(secs(10)).await;
            let read = store.hold(Op::Read, A);
            let checkpoint = store.hold(Op::Replace, A);

            let mut ack = pin!(batch.ack_handle.ack());
            assert!(futures::poll!(&mut ack).is_pending());
            runtime.settle().await;
            assert_eq!(runtime.trace.operations(A), [Op::Read, Op::Replace]);

            runtime.advance(secs(2)).await;
            renewal.notify_one();
            runtime.settle().await;
            assert_eq!(
                runtime.trace.operations(A),
                [Op::Read, Op::Replace, Op::Commit, Op::Read]
            );
            assert_eq!(runtime.trace.times(Op::Read, A), [secs(10), secs(12)]);

            runtime.advance(secs(1)).await;
            read.notify_one();
            runtime.settle().await;
            assert_eq!(runtime.trace.times(Op::Replace, A), [secs(10), secs(13)]);
            assert_eq!(
                runtime.trace.writes(A)[1].body["continuation_token"],
                "C120"
            );

            runtime.advance(secs(1)).await;
            checkpoint.notify_one();
            ack.await;
            runtime.settle().await;
            assert_eq!(runtime.trace.times(Op::Commit, A), [secs(12), secs(14)]);

            let _held = deliver_batch(runtime, &worker, "C130").await;
            for delta in [secs(6), secs(2), secs(1) - TICK] {
                runtime.advance(delta).await;
                assert_eq!(runtime.trace.calls(Op::Read, A).len(), 2);
            }
            runtime.advance(TICK).await;
            assert_eq!(
                runtime.trace.times(Op::Read, A),
                [secs(10), secs(12), secs(23)]
            );
            assert_eq!(
                runtime.trace.writes(A)[2].body["continuation_token"],
                "C120"
            );
        });
    }

    #[test]
    fn conflict_with_same_owner_retries_with_fresh_token() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(Policy::Eager).with_poller_count(1));
            let batch = start_with_pending_batch(runtime, &worker, "C120").await;
            assert_eq!(store.stored(A).concurrency_token, "e1");
            runtime.trace.clear();
            store.script(Op::Replace, A, Action::Conflict);

            batch.ack_handle.ack().await;
            runtime.settle().await;

            assert_eq!(
                runtime.trace.operations(A),
                [
                    Op::Read,
                    Op::Replace,
                    Op::Read,
                    Op::Replace,
                    Op::Commit,
                    Op::Queue,
                    Op::Poll
                ]
            );
            let writes = runtime.trace.writes(A);
            assert_eq!(writes[0].token, "e1");
            assert_eq!(writes[1].token, "e2");
            assert_eq!(store.body(A)["continuation_token"], "C120");
        });
    }

    #[test]
    fn conflict_reread_with_peer_owner_ends_processing() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(Policy::Eager).with_poller_count(1));
            let lost = LeaseDiagnostic::loss(A);
            let batch = start_with_pending_batch(runtime, &worker, "C120")
                .with_subscriber(lost.subscriber())
                .await;
            assert_eq!(store.stored(A).concurrency_token, "e1");
            runtime.trace.clear();
            let peer = record(A, "e2", Some("worker-b"), Some("C100"));
            store.script(Op::Replace, A, Action::ConflictWith(Some(peer)));

            batch.ack_handle.ack().await;
            runtime.settle().await;

            assert_confirmed_loss_after_conflict(runtime, &lost);
        });
    }

    #[test]
    fn conflict_reread_with_cleared_owner_ends_processing() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(Policy::Eager).with_poller_count(1));
            let lost = LeaseDiagnostic::loss(A);
            let batch = start_with_pending_batch(runtime, &worker, "C120")
                .with_subscriber(lost.subscriber())
                .await;
            assert_eq!(store.stored(A).concurrency_token, "e1");
            runtime.trace.clear();
            let unowned = record(A, "e2", None, Some("C100"));
            store.script(Op::Replace, A, Action::ConflictWith(Some(unowned)));

            batch.ack_handle.ack().await;
            runtime.settle().await;

            assert_confirmed_loss_after_conflict(runtime, &lost);
        });
    }

    #[test]
    fn conflict_reread_with_missing_lease_ends_processing() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(Policy::Eager).with_poller_count(1));
            let lost = LeaseDiagnostic::loss(A);
            let batch = start_with_pending_batch(runtime, &worker, "C120")
                .with_subscriber(lost.subscriber())
                .await;
            assert_eq!(store.stored(A).concurrency_token, "e1");
            runtime.trace.clear();
            store.script(Op::Replace, A, Action::ConflictWith(None));

            batch.ack_handle.ack().await;
            runtime.settle().await;

            assert_confirmed_loss_after_conflict(runtime, &lost);
        });
    }

    #[test]
    fn failed_conflict_reread_ends_processing_without_replay() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(Policy::Eager).with_poller_count(1));
            let batch = start_with_pending_batch(runtime, &worker, "C120").await;
            assert_eq!(store.stored(A).concurrency_token, "e1");
            runtime.trace.clear();
            store.script(Op::Replace, A, Action::Conflict);
            store.script(Op::Read, A, Action::Pass);
            store.script(
                Op::Read,
                A,
                Action::Fail(LeaseStoreError::permanent("failed conflict reread")),
            );

            batch.ack_handle.ack().await;
            runtime.settle().await;

            assert_eq!(
                runtime.trace.operations(A),
                [
                    Op::Read,
                    Op::Replace,
                    Op::Read,
                    Op::Read,
                    Op::Replace,
                    Op::Commit,
                    Op::Finished
                ]
            );
            let writes = runtime.trace.writes(A);
            assert_eq!(writes[0].token, "e1");
            assert_eq!(writes[0].body["continuation_token"], "C120");
            assert!(writes[1].body["owner"].is_null());
            assert_eq!(writes[1].body["continuation_token"], "C100");
            runtime.advance(secs(5)).await;
            assert!(runtime.trace.calls(Op::Poll, A).is_empty());
        });
    }

    #[test]
    fn six_conflicts_end_processing_without_replay() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(Policy::Eager).with_poller_count(1));
            let batch = start_with_pending_batch(runtime, &worker, "C120").await;
            assert_eq!(store.stored(A).concurrency_token, "e1");
            runtime.trace.clear();
            for _ in 0..6 {
                store.script(Op::Replace, A, Action::Conflict);
            }

            batch.ack_handle.ack().await;
            runtime.settle().await;

            let mut expected = [Op::Read, Op::Replace].repeat(6);
            expected.extend([Op::Read, Op::Replace, Op::Commit, Op::Finished]);
            assert_eq!(runtime.trace.operations(A), expected);
            let writes = runtime.trace.writes(A);
            for (index, write) in writes[..6].iter().enumerate() {
                assert_eq!(write.token, format!("e{}", index + 1));
                assert_eq!(write.body["continuation_token"], "C120");
            }
            assert!(writes[6].body["owner"].is_null());
            assert_eq!(writes[6].body["continuation_token"], "C100");
            runtime.advance(secs(5)).await;
            assert!(runtime.trace.calls(Op::Poll, A).is_empty());
        });
    }

    #[test]
    fn exhausted_initial_reads_replay_without_checkpoint_replace() {
        with_test_runtime(async |runtime, store| {
            let (worker, batch, mut alerts) = pending_eager_batch_at_c120(runtime).await;
            runtime.advance(ACK_AT).await;
            for _ in 0..6 {
                let failure = LeaseStoreError::transient("read unavailable");
                store.script(Op::Read, A, Action::Fail(failure));
            }

            acknowledge_through_retry_backoff(runtime, batch).await;
            let failed = runtime.trace.now();

            assert_eq!(runtime.trace.calls(Op::Read, A).len(), 6);
            assert!(runtime.trace.writes(A).is_empty());
            alerts.assert_one(A, "lease_checkpoint_failed");
            let error = last_error(&worker);
            assert_eq!(error.phase, "checkpoint");
            assert!(error.is_transient);
            assert_replay_after_renewal(runtime, &worker, failed).await;
            let before = runtime.trace.events().len();
            let replay = deliver_batch(runtime, &worker, "C120").await;
            replay.ack_handle.ack().await;
            runtime.settle().await;
            assert_saved_before_next_poll(runtime, before, "C120");
        });
    }

    #[test]
    fn exhausted_rejected_replaces_replay_the_feed() {
        with_test_runtime(async |runtime, store| {
            let (worker, batch, mut alerts) = pending_eager_batch_at_c120(runtime).await;
            runtime.advance(ACK_AT).await;
            for _ in 0..6 {
                let failure = LeaseStoreError::transient("write rejected").with_write_not_applied();
                store.script(Op::Replace, A, Action::Fail(failure));
            }

            acknowledge_through_retry_backoff(runtime, batch).await;
            let failed = runtime.trace.now();

            assert_eq!(runtime.trace.calls(Op::Read, A).len(), 1);
            assert_eq!(attempted_positions(runtime), ["C120"; 6]);
            alerts.assert_one(A, "lease_checkpoint_failed");
            let error = last_error(&worker);
            assert_eq!(error.phase, "checkpoint");
            assert!(error.is_transient);
            assert_replay_after_renewal(runtime, &worker, failed).await;
            let before = runtime.trace.events().len();
            let replay = deliver_batch(runtime, &worker, "C120").await;
            replay.ack_handle.ack().await;
            runtime.settle().await;
            assert_saved_before_next_poll(runtime, before, "C120");
        });
    }

    #[test]
    fn permanent_initial_read_failure_releases_without_replay() {
        with_test_runtime(async |runtime, store| {
            let (_worker, batch, mut alerts) = pending_eager_batch_at_c120(runtime).await;
            store.script(
                Op::Read,
                A,
                Action::Fail(LeaseStoreError::permanent("initial read failed")),
            );

            batch.ack_handle.ack().await;
            runtime.settle().await;

            alerts.assert_one(A, "lease_checkpoint_failed");

            assert_eq!(
                runtime.trace.operations(A),
                [Op::Read, Op::Read, Op::Replace, Op::Commit, Op::Finished]
            );
            assert!(runtime.trace.writes(A)[0].body["owner"].is_null());
            assert_eq!(store.body(A)["continuation_token"], "C100");
            runtime.advance(secs(5)).await;
            assert!(runtime.trace.calls(Op::Queue, A).is_empty());
        });
    }

    #[test]
    fn permanent_rejection_replays_without_resubmitting_the_write() {
        with_test_runtime(async |runtime, store| {
            let (worker, batch, mut alerts) = pending_eager_batch_at_c120(runtime).await;
            runtime.advance(ACK_AT).await;
            runtime.trace.clear();
            let rejection = LeaseStoreError::permanent("write rejected").with_write_not_applied();
            store.script(Op::Replace, A, Action::Fail(rejection));

            let mut ack = pin!(batch.ack_handle.ack());
            assert!(futures::poll!(&mut ack).is_pending());
            runtime.settle().await;
            ack.await;
            runtime.settle().await;
            let failed = runtime.trace.now();
            assert_eq!(
                failed, ACK_AT,
                "permanent rejection must not back off in the store"
            );

            assert_eq!(runtime.trace.calls(Op::Read, A).len(), 1);
            assert_eq!(attempted_positions(runtime), ["C120"]);
            alerts.assert_one(A, "lease_checkpoint_failed");
            let error = last_error(&worker);
            assert_eq!(error.phase, "checkpoint");
            assert!(!error.is_transient);
            assert_replay_after_renewal(runtime, &worker, failed).await;
            let before = runtime.trace.events().len();
            let replay = deliver_batch(runtime, &worker, "C120").await;
            replay.ack_handle.ack().await;
            runtime.settle().await;
            assert_saved_before_next_poll(runtime, before, "C120");
        });
    }

    #[test]
    fn permanent_rejection_races_shutdown() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(Policy::Eager).with_poller_count(1));
            let batch = start_with_pending_batch(runtime, &worker, "C120").await;
            assert_eq!(store.stored(A).concurrency_token, "e1");
            runtime.trace.clear();
            let gate = store.hold_rejection(A);

            let mut ack = pin!(batch.ack_handle.ack());
            assert!(futures::poll!(&mut ack).is_pending());
            runtime.settle().await;
            assert_eq!(runtime.trace.operations(A), [Op::Read, Op::Replace]);
            let mut stop = pin!(worker.stop());
            assert!(futures::poll!(&mut stop).is_pending());
            gate.notify_one();
            stop.await.unwrap();
            ack.await;
            runtime.advance(secs(5)).await;
            assert_eq!(runtime.trace.calls(Op::Rejected, A).len(), 1);
            assert_eq!(
                runtime
                    .trace
                    .writes(A)
                    .iter()
                    .filter(|e| e.body["continuation_token"] == "C120")
                    .count(),
                1
            );
            assert!(runtime.trace.calls(Op::Poll, A).is_empty());
            assert_eq!(store.body(A)["continuation_token"], "C100");
        });
    }

    #[test]
    fn lost_response_after_commit_releases_at_c120_without_resubmitting() {
        with_test_runtime(async |runtime, store| {
            let (_worker, batch, mut alerts) = pending_eager_batch_at_c120(runtime).await;
            store.script(Op::Commit, A, Action::LoseResponse);

            batch.ack_handle.ack().await;
            runtime.settle().await;

            assert_period_ended_without_resubmission(runtime, &mut alerts);
            assert_eq!(store.body(A)["continuation_token"], "C120");
            assert_guarded_release(runtime, "e2", runtime.trace.writes(A)[0].body.clone());
        });
    }

    #[test]
    fn lost_response_before_commit_releases_at_c100_without_resubmitting() {
        with_test_runtime(async |runtime, store| {
            let (_worker, batch, mut alerts) = pending_eager_batch_at_c120(runtime).await;
            let initial = store.body(A);
            store.script(Op::Replace, A, Action::LoseResponse);

            batch.ack_handle.ack().await;
            runtime.settle().await;

            assert_period_ended_without_resubmission(runtime, &mut alerts);
            assert_eq!(store.body(A)["continuation_token"], "C100");
            assert_guarded_release(runtime, "e1", initial);
        });
    }

    #[test]
    fn deferred_waits_for_the_interval_then_uses_a_fresh_version() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(Policy::Deferred {
                max_interval: ACK_AT,
            }));
            worker.start().await.unwrap();
            runtime.settle().await;
            runtime.trace.clear();
            let first = deliver_batch(runtime, &worker, "C110").await;
            first.ack_handle.ack().await;
            runtime.settle().await;
            let batch = deliver_batch(runtime, &worker, "C120").await;
            store.seed(record(A, "e2", Some("worker-a"), Some("C100")));
            let old = store.body(A);
            runtime.advance(ACK_AT).await;
            assert!(
                runtime.trace.calls(Op::Read, A).is_empty() && runtime.trace.writes(A).is_empty()
            );
            runtime.trace.clear();

            let before = OffsetDateTime::now_utc();
            batch.ack_handle.ack().await;
            let after = OffsetDateTime::now_utc();
            runtime.settle().await;
            assert_saved_with_fresh_version(runtime, &old, before, after);
            assert_local_stop_preserves_checkpoint(runtime, &worker).await;
        });
    }

    #[test]
    fn rejected_deferred_checkpoint_replays_from_before_both_pending_batches() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(
                config(Policy::Deferred {
                    max_interval: ACK_AT,
                })
                .with_poller_count(1),
            );
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            runtime.trace.clear();

            for position in ["C110", "C120"] {
                let batch = deliver_batch(runtime, &worker, position).await;
                batch.ack_handle.ack().await;
                runtime.settle().await;
            }
            assert_eq!(poll_positions(runtime), ["C110", "C120"]);
            assert!(runtime.trace.writes(A).is_empty());

            let batch = deliver_batch(runtime, &worker, "C130").await;
            runtime.advance(ACK_AT).await;
            runtime.trace.clear();
            let rejection = LeaseStoreError::permanent("write rejected").with_write_not_applied();
            store.script(Op::Replace, A, Action::Fail(rejection));

            let mut ack = pin!(batch.ack_handle.ack());
            assert!(futures::poll!(&mut ack).is_pending());
            runtime.settle().await;
            ack.await;
            runtime.settle().await;
            let failed = runtime.trace.now();

            assert_eq!(runtime.trace.calls(Op::Read, A).len(), 1);
            assert_eq!(attempted_positions(runtime), ["C130"]);
            alerts.assert_one(A, "lease_checkpoint_failed");
            let error = last_error(&worker);
            assert_eq!(error.phase, "checkpoint");
            assert!(!error.is_transient);
            assert_replay_after_renewal(runtime, &worker, failed).await;

            let before = runtime.trace.events().len();
            let replay = deliver_batch(runtime, &worker, "C130").await;
            replay.ack_handle.ack().await;
            runtime.settle().await;
            assert_saved_before_next_poll(runtime, before, "C130");
        });
    }

    #[test]
    fn replay_uses_the_100ms_floor_when_polling_is_faster() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(Policy::Eager).with_feed_poll_delay(ms(40)));
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            let batch = deliver_batch(runtime, &worker, "C120").await;
            runtime.trace.clear();
            let rejected =
                LeaseStoreError::permanent("checkpoint rejected").with_write_not_applied();
            store.script(Op::Replace, A, Action::Fail(rejected));

            batch.ack_handle.ack().await;
            runtime.settle().await;

            alerts.assert_one(A, "lease_checkpoint_failed");
            assert_eq!(attempted_positions(runtime), ["C120"]);
            assert_same_period_replay_at(runtime, ms(100), "C100").await;
        });
    }

    #[test]
    fn zero_retry_hint_preserves_a_longer_poll_delay() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(Policy::Eager).with_feed_poll_delay(ms(250)));
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            let batch = deliver_batch(runtime, &worker, "C120").await;
            runtime.trace.clear();
            for _ in 0..6 {
                let rejected = LeaseStoreError::transient("checkpoint rejected")
                    .with_write_not_applied()
                    .with_retry_after(Duration::ZERO);
                store.script(Op::Replace, A, Action::Fail(rejected));
            }

            batch.ack_handle.ack().await;
            runtime.settle().await;

            alerts.assert_one(A, "lease_checkpoint_failed");
            assert_eq!(runtime.trace.calls(Op::Read, A).len(), 1);
            assert_eq!(attempted_positions(runtime), ["C120"; 6]);
            assert_same_period_replay_at(runtime, ms(250), "C100").await;
        });
    }

    #[test]
    fn short_retry_hint_starts_after_the_last_store_attempt() {
        with_test_runtime(async |runtime, store| {
            let (worker, batch, mut alerts) = pending_eager_batch_at_c120(runtime).await;
            for _ in 0..6 {
                let unavailable =
                    LeaseStoreError::transient("read unavailable").with_retry_after(ms(25));
                store.script(Op::Read, A, Action::Fail(unavailable));
            }

            let mut ack = pin!(batch.ack_handle.ack());
            assert!(futures::poll!(&mut ack).is_pending());
            runtime.settle().await;
            for _ in 0..5 {
                runtime.advance(ms(25)).await;
            }
            ack.await;
            runtime.settle().await;

            assert_eq!(
                runtime.trace.times(Op::Read, A),
                [ms(0), ms(25), ms(50), ms(75), ms(100), ms(125)]
            );
            assert!(runtime.trace.writes(A).is_empty());
            alerts.assert_one(A, "lease_checkpoint_failed");
            assert!(last_error(&worker).is_transient);
            assert_same_period_replay_at(runtime, ms(150), "C100").await;
        });
    }

    #[test]
    fn replay_returns_the_only_permit_then_queues_behind_waiting_leases() {
        const B: &str = "80-C0";
        const C: &str = "C0-FF";
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(
                config(deferred(1))
                    .with_lease_acquire_interval(secs(1))
                    .with_feed_poll_delay(Duration::ZERO)
                    .with_poller_count(1),
            );
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            let batch = deliver_batch(runtime, &worker, "C120").await;
            store.seed_unowned(B, "C100");
            store.seed_unowned(C, "C100");
            runtime.advance(secs(1)).await;
            assert_eq!(runtime.trace.times(Op::Queue, B), [secs(1)]);
            assert_eq!(runtime.trace.times(Op::Queue, C), [secs(1)]);
            assert!(runtime.trace.calls(Op::Poll, B).is_empty());
            runtime.trace.clear();
            let rejected = LeaseStoreError::permanent("checkpoint rejected")
                .with_write_not_applied()
                .with_retry_after(Duration::ZERO);
            store.script(Op::Replace, A, Action::Fail(rejected));

            batch.ack_handle.ack().await;
            runtime.settle().await;

            alerts.assert_one(A, "lease_checkpoint_failed");
            assert_eq!(attempted_positions(runtime), ["C120"]);
            assert_eq!(
                runtime.trace.times(Op::Poll, B),
                [secs(1)],
                "B did not receive the permit"
            );
            assert!(runtime.tasks.owns_lease_locally(A));
            runtime.advance(ms(100) - TICK).await;
            assert_no_replay_request(runtime);
            runtime.advance(TICK).await;
            assert_eq!(runtime.trace.times(Op::Queue, A), [ms(1100)]);
            assert!(runtime.trace.calls(Op::Poll, A).is_empty());
            assert!(runtime.trace.calls(Op::Poll, C).is_empty());
            runtime.tasks.cancel_lease(B);
            runtime.settle().await;
            assert_eq!(
                runtime.trace.times(Op::Poll, C),
                [ms(1100)],
                "A jumped ahead of C"
            );
            assert!(runtime.trace.calls(Op::Poll, A).is_empty());
            runtime.tasks.cancel_lease(C);
            runtime.settle().await;
            assert_eq!(runtime.trace.times(Op::Poll, A), [ms(1100)]);
            assert_eq!(poll_positions(runtime), ["C100"]);
        });
    }

    #[test]
    fn stop_during_replay_backoff_prevents_reentry() {
        with_test_runtime(async |runtime, store| {
            let (worker, batch, mut alerts) = pending_eager_batch_at_c120(runtime).await;
            let rejected =
                LeaseStoreError::permanent("checkpoint rejected").with_write_not_applied();
            store.script(Op::Replace, A, Action::Fail(rejected));
            batch.ack_handle.ack().await;
            runtime.settle().await;
            alerts.assert_one(A, "lease_checkpoint_failed");
            assert!(runtime.tasks.poll_permit_available());
            assert!(runtime.tasks.owns_lease_locally(A));
            runtime.advance(secs(5) - TICK).await;
            assert_no_replay_request(runtime);

            worker.stop().await.expect("cancel pending replay");
            runtime.advance(TICK).await;

            assert_no_replay_request(runtime);
            assert_eq!(attempted_positions(runtime), ["C120"]);
            assert_eq!(store.body(A)["continuation_token"], "C100");
        });
    }

    #[test]
    fn replay_floor_does_not_delay_idle_polls_or_abandonment() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(
                config(Policy::Eager)
                    .with_feed_poll_delay(ms(40))
                    .with_poller_count(1),
            );
            worker.start().await.unwrap();
            runtime.settle().await;
            runtime.trace.clear();

            runtime.feed.empty(A, "C100");
            runtime.settle().await;
            runtime.advance(ms(40) - TICK).await;
            assert!(runtime.trace.calls(Op::Queue, A).is_empty());
            runtime.advance(TICK).await;
            assert_eq!(runtime.trace.times(Op::Poll, A), [ms(40)]);

            let batch = deliver_batch(runtime, &worker, "C120").await;
            batch.ack_handle.abandon();
            runtime.settle().await;
            runtime.advance(ms(40)).await;
            assert_eq!(runtime.trace.times(Op::Poll, A), [ms(40), ms(80)]);
        });
    }
}
