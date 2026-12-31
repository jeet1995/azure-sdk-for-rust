// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

#[cfg(all(test, feature = "__internal_in_memory_emulator"))]
use crate::change_feed::processor::test_support::observe;
use crate::{
    change_feed::processor::{
        alerts::AlertQueue,
        batch_delivery::PendingBatch,
        config::{log_store_failure, StatusRegistry},
        lease_persistence::{self, Failure, OwnedLease},
        lease_store::{CancellationSignal, CancellationSource},
        lease_store_records::{Checkpoint, DurableCheckpoint},
        panic_payload_message,
        partition_processor::PartitionProcessor,
        ChangeFeedLeaseStore, ChangeFeedProcessorConfig, ChangeFeedSource, LeaseActivity,
        LeaseStoreError, LeaseStoreRecordKey,
    },
    clock::Clock,
    error::{CosmosError, CosmosStatus, Result},
    models::ContainerReference,
};
use async_lock::Semaphore;
use azure_core::{async_runtime::get_async_runtime, http::StatusCode};
use futures::{
    channel::{mpsc, oneshot},
    future::BoxFuture,
    FutureExt, SinkExt, StreamExt,
};
use std::{
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tracing::instrument::WithSubscriber;

pub(super) enum LeaseExit {
    Ended(Result<()>),
    LeaseRetired,
}

pub(super) type LeaseActorCompletion = BoxFuture<'static, (String, Result<LeaseExit>)>;

pub(super) struct LeaseActorHandle {
    pub cancellation: CancellationSource,
    pub completion: LeaseActorCompletion,
}

pub(super) struct LeaseActorFactory {
    pub workload_key: String,
    pub config: Arc<ChangeFeedProcessorConfig>,
    pub container: ContainerReference,
    pub store: Arc<dyn ChangeFeedLeaseStore>,
    pub source: Arc<dyn ChangeFeedSource>,
    pub poll_capacity: Arc<Semaphore>,
    pub batch_tx: mpsc::UnboundedSender<PendingBatch>,
    pub status: StatusRegistry,
    pub alerts: Option<Arc<AlertQueue>>,
    pub clock: Clock,
    pub shutdown: CancellationSignal,
    pub abort_cleanup: CancellationSource,
    #[cfg(test)]
    pub renewal_panic: Option<Arc<tests::RenewalPanicProbe>>,
}

pub(super) enum CheckpointOutcome {
    Persisted,
    Replay(Option<DurableCheckpoint>, Option<Duration>),
    LeaseOwnershipLost,
    Failed,
    Stopped,
}

enum LeaseCommand {
    Checkpoint(Checkpoint, oneshot::Sender<CheckpointOutcome>),
    BeginSplit(oneshot::Sender<Option<DurableCheckpoint>>),
    Retire(oneshot::Sender<()>),
}

pub(super) struct LeaseHandle {
    owned: Arc<AtomicBool>,
    commands: mpsc::Sender<LeaseCommand>,
}

impl LeaseHandle {
    pub(super) fn is_owned(&self) -> bool {
        self.owned.load(Ordering::Acquire)
    }

    async fn request<T>(
        &mut self,
        command: impl FnOnce(oneshot::Sender<T>) -> LeaseCommand,
    ) -> Result<T> {
        if !self.is_owned() {
            return Err(task_error("lease ownership period ended"));
        }
        let (reply, response) = oneshot::channel();
        self.commands
            .send(command(reply))
            .await
            .map_err(|_| task_error("lease actor stopped"))?;
        response
            .await
            .map_err(|_| task_error("lease actor closed the reply"))
    }

    pub(super) async fn checkpoint(&mut self, candidate: Checkpoint) -> Result<CheckpointOutcome> {
        self.request(|reply| LeaseCommand::Checkpoint(candidate, reply))
            .await
    }

    pub(super) async fn begin_split(&mut self) -> Result<Option<DurableCheckpoint>> {
        self.request(LeaseCommand::BeginSplit).await
    }

    pub(super) async fn retire(&mut self) -> Result<()> {
        self.request(LeaseCommand::Retire).await
    }
}

fn task_error(message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::InternalServerError))
        .with_message(message.into())
        .build()
}

impl LeaseActorFactory {
    pub(super) fn start(
        self: &Arc<Self>,
        owned: OwnedLease,
        claim_started_at: Instant,
    ) -> LeaseActorHandle {
        let lease_id = owned.lease().id.clone();
        self.status.register_lease(&lease_id, claim_started_at);
        let cancellation = CancellationSource::new();
        let lease_actor = LeaseActor {
            run: Arc::clone(self),
            owned,
            ownership: Arc::new(AtomicBool::new(true)),
            next_renewal_at: claim_started_at + self.config.lease_renew_interval,
            period: cancellation.clone(),
            release: Release::Eligible,
        };
        let (lease_actor_completed, lease_actor_result) = oneshot::channel();
        let lease_actor_task = get_async_runtime().spawn(Box::pin(
            async move {
                let _ = lease_actor_completed.send(lease_actor.run().await);
                #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
                crate::change_feed::processor::lease_supervisor::tests::record("actor exited");
            }
            .with_current_subscriber(),
        ));
        let completion = async move {
            let result = match lease_actor_task.await {
                Err(error) => Err(task_error(format!("lease actor join failed: {error}"))),
                Ok(()) => lease_actor_result
                    .await
                    .unwrap_or_else(|_| Err(task_error("lease actor exited without a result"))),
            };
            (lease_id, result)
        }
        .boxed();
        LeaseActorHandle {
            cancellation,
            completion,
        }
    }
}

struct LeaseActor {
    run: Arc<LeaseActorFactory>,
    owned: OwnedLease,
    ownership: Arc<AtomicBool>,
    next_renewal_at: Instant,
    period: CancellationSource,
    release: Release,
}

#[derive(Default)]
enum Release {
    #[default]
    Skip,
    Eligible,
    CheckpointRecovery,
}

impl LeaseActor {
    fn key(&self) -> LeaseStoreRecordKey<'_> {
        LeaseStoreRecordKey {
            workload_key: &self.run.workload_key,
            id: &self.owned.lease().id,
        }
    }

    async fn run(mut self) -> Result<LeaseExit> {
        #[cfg(test)]
        let _lease_actor_exit = self.run.renewal_panic.clone().map(tests::LeaseActorExit);
        // futures mpsc reserves one slot per sender. Recovery borrows the sole sender.
        let (commands, mut inbox) = mpsc::channel(0);
        let handle = LeaseHandle {
            owned: Arc::clone(&self.ownership),
            commands,
        };
        let run = Arc::clone(&self.run);
        let lease = self.owned.lease();
        #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
        observe(|store| store.published(&lease.id, &self.ownership, &run.poll_capacity));
        let id = lease.id.clone();
        let range = lease.feed_range.clone();
        let initial_checkpoint = lease.checkpoint.clone();
        let period = self.period.signal();
        let (processor_completed, processor_result) = oneshot::channel();
        #[cfg(test)]
        let partition_probe = self
            .run
            .renewal_panic
            .clone()
            .map(|probe| (probe, self.period.signal()));
        let mut partition_task = get_async_runtime()
            .spawn(Box::pin(
                async move {
                    let partition_processor = PartitionProcessor::new(
                        &run,
                        id,
                        range,
                        handle,
                        initial_checkpoint,
                        period,
                    );
                    let _ = processor_completed.send(partition_processor.run().await);
                    #[cfg(test)]
                    if let Some((probe, period)) = partition_probe {
                        probe.before_partition_task_exit(&period).await;
                    }
                    #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
                    crate::change_feed::processor::lease_supervisor::tests::record(
                        "partition exited",
                    );
                }
                .with_current_subscriber(),
            ))
            .fuse();

        let stop = self.period.signal();
        let shutdown = self.run.shutdown.clone();
        let clock = self.run.clock.clone();
        let mut joined = None;
        let mut retired = false;
        // The loop borrows the task and inbox. Unwinding must not detach the processor.
        let processing = async {
            while !stop.is_cancelled() && !shutdown.is_cancelled() {
                let delay = self.next_renewal_at.saturating_duration_since(clock.now());
                futures::select_biased! {
                    () = shutdown.cancelled().fuse() => break,
                    () = stop.cancelled().fuse() => break,
                    result = partition_task => {
                        joined = Some(result);
                        break;
                    },
                    command = inbox.next().fuse() => {
                        let Some(command) = command else { break };
                        if stop.is_cancelled() || shutdown.is_cancelled() {
                            if let LeaseCommand::Checkpoint(_, reply) = command {
                                let _ = reply.send(CheckpointOutcome::Stopped);
                            }
                            break;
                        }
                        match command {
                            LeaseCommand::Checkpoint(candidate, reply) => {
                                let _ = reply.send(self.save_checkpoint(candidate).await);
                            }
                            LeaseCommand::BeginSplit(reply) => {
                                // All prior mutations have settled before the actor reads this command.
                                let _ = reply.send(self.owned.lease().checkpoint.clone());
                            }
                            LeaseCommand::Retire(reply) => {
                                retired = self.retire().await;
                                let _ = reply.send(());
                            }
                        }
                    },
                    () = clock.sleep(delay).fuse() => {
                        #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
                        observe(|store|store.before_renewal(&self.owned.lease().id));
                        #[cfg(test)]
                        if let Some(probe) = self.run.renewal_panic.clone() {
                            probe.panic_during_renewal(&mut self).await;
                        }
                        self.renew().await;
                    },
                }
            }
        };
        let processing = AssertUnwindSafe(processing).catch_unwind().await;
        if processing.is_err() {
            if matches!(self.release, Release::CheckpointRecovery) {
                self.release = Release::Skip;
            }
            tracing::error!(target: "azure_data_cosmos::change_feed", event = "cfp.failure",
                phase = "lease_actor_panic", lease_token = self.owned.lease().id.as_str(),
                "lease actor processing loop panicked");
        }
        let cleanup = async {
            self.ownership.store(false, Ordering::Release);
            self.period.cancel();
            drop(inbox);
            let joined = match joined {
                Some(result) => result,
                None => partition_task.await,
            };
            joined.map_err(|err| task_error(format!("partition processor join failed: {err}")))?;
            #[cfg(test)]
            if let Some(probe) = &self.run.renewal_panic {
                probe.partition_joined();
            }
            let result = processor_result
                .await
                .map_err(|_| task_error("partition processor exited without a result"))?;
            if retired {
                return Ok(LeaseExit::LeaseRetired);
            }
            if !matches!(self.release, Release::Skip)
                && !shutdown.is_cancelled()
                && !self.run.abort_cleanup.is_cancelled()
            {
                self.release(&shutdown).await;
            }
            Ok(LeaseExit::Ended(result))
        };
        let Err(panic) = processing else {
            return cleanup.await;
        };

        // Never re-enter the loop or retry cleanup. Preserve the original panic
        // even if the partition join fails or release itself unwinds.
        let cleanup = AssertUnwindSafe(cleanup).catch_unwind().await;
        let message = format!("lease actor panicked: {}", panic_payload_message(panic));
        match cleanup {
            Ok(Ok(_)) => Ok(LeaseExit::Ended(Err(task_error(message)))),
            Ok(Err(error)) => Err(task_error(format!("{message}; cleanup failed: {error}"))),
            Err(payload) => Err(task_error(format!(
                "{message}; cleanup panicked: {}",
                panic_payload_message(payload)
            ))),
        }
    }

    fn report(&self, phase: &'static str, error: &LeaseStoreError) {
        let lease_id = &self.owned.lease().id;
        self.run
            .status
            .record_lease_store_error(lease_id, phase, error);
        log_store_failure(
            &self.run.config.workload_name,
            &self.run.config.worker_name,
            Some(self.run.container.rid()),
            Some(lease_id),
            phase,
            error,
            false,
        );
    }

    fn lose_ownership(&mut self) {
        self.ownership.store(false, Ordering::Release);
        self.release = Release::Skip;
        self.period.cancel();
        tracing::warn!(target: "azure_data_cosmos::change_feed", event = "cfp.lease_lost",
            workload_name = %self.run.config.workload_name, worker_name = %self.run.config.worker_name,
            lease_token = %self.owned.lease().id, "lease missing or owner changed");
    }

    async fn renew(&mut self) {
        let run = &self.run;
        // A panic can interrupt a dispatched write. Only restore eligibility
        // after persistence returns, subject to the usual shutdown rules.
        let previous = std::mem::take(&mut self.release);
        let result = self
            .owned
            .renew(
                run.store.as_ref(),
                &run.workload_key,
                &run.config,
                &run.clock,
                &run.shutdown,
            )
            .await;
        match result {
            Ok(Some(started_at)) => {
                // A confirmed fresh replace fences any earlier uncertain write.
                self.release = Release::Eligible;
                self.next_renewal_at = started_at + run.config.lease_renew_interval;
                run.status
                    .record_heartbeat_confirmed(&self.owned.lease().id, started_at);
            }
            Ok(None) => self.lose_ownership(),
            Err(failure) => {
                if !matches!(&failure, Failure::Write(e) if !e.is_write_not_applied()) {
                    self.release = previous;
                }
                let (Failure::InitialRead(error) | Failure::Write(error) | Failure::Other(error)) =
                    failure;
                if !run.shutdown.is_cancelled() && !self.period.is_cancelled() {
                    if let Some(alerts) = &run.alerts {
                        alerts.renewal_failed(&self.owned.lease().id, &error);
                    }
                }
                self.report("renew", &error);
                self.next_renewal_at = run.clock.now() + run.config.lease_renew_interval;
            }
        }
    }

    async fn save_checkpoint(&mut self, candidate: Checkpoint) -> CheckpointOutcome {
        let run = &self.run;
        run.status
            .set_lease_activity(&self.owned.lease().id, LeaseActivity::Checkpointing);
        let previous = std::mem::take(&mut self.release);
        let result = self
            .owned
            .checkpoint(
                run.store.as_ref(),
                &run.workload_key,
                &run.config,
                &run.clock,
                &run.shutdown,
                candidate,
            )
            .await;
        self.release = previous;
        match result {
            Ok(Some(started_at)) => {
                self.release = Release::Eligible;
                let lease = self.owned.lease();
                self.next_renewal_at = started_at + run.config.lease_renew_interval;
                run.status.record_heartbeat_confirmed(&lease.id, started_at);
                run.status
                    .record_checkpoint_confirmed(&lease.id, run.clock.now(), false);
                CheckpointOutcome::Persisted
            }
            Ok(None) => {
                self.lose_ownership();
                CheckpointOutcome::LeaseOwnershipLost
            }
            Err(failure) => {
                let (error, replay) = match &failure {
                    Failure::InitialRead(err) => (err, err.is_transient()),
                    Failure::Write(err) => {
                        if !err.is_write_not_applied() && matches!(self.release, Release::Eligible)
                        {
                            // Only normal recovery may fence the unknown checkpoint with
                            // a fresh owner-only replace. Shutdown cancels that recovery.
                            self.release = Release::CheckpointRecovery;
                        }
                        (err, err.is_write_not_applied())
                    }
                    Failure::Other(err) => (err, false),
                };
                if !run.shutdown.is_cancelled() && !self.period.is_cancelled() {
                    if let Some(alerts) = &run.alerts {
                        alerts.checkpoint_failed(&self.owned.lease().id, error);
                    }
                }
                self.report("checkpoint", error);
                if replay && !run.shutdown.is_cancelled() {
                    CheckpointOutcome::Replay(
                        self.owned.lease().checkpoint.clone(),
                        error.retry_after(),
                    )
                } else {
                    self.period.cancel();
                    if run.shutdown.is_cancelled() {
                        CheckpointOutcome::Stopped
                    } else {
                        CheckpointOutcome::Failed
                    }
                }
            }
        }
    }

    async fn retire(&mut self) -> bool {
        let run = &self.run;
        let previous = std::mem::take(&mut self.release);
        match lease_persistence::retire(
            run.store.as_ref(),
            self.key(),
            &run.config,
            &run.clock,
            &run.shutdown,
        )
        .await
        {
            Ok(true) => {
                self.ownership.store(false, Ordering::Release);
                self.period.cancel();
                true
            }
            Ok(false) => {
                self.lose_ownership();
                false
            }
            Err(failure) => {
                if matches!(&failure, Failure::Write(error) if !error.is_write_not_applied()) {
                    self.period.cancel();
                } else {
                    self.release = previous;
                }
                let (Failure::InitialRead(error) | Failure::Write(error) | Failure::Other(error)) =
                    failure;
                self.report("retire", &error);
                false
            }
        }
    }

    async fn release(&mut self, cancellation: &CancellationSignal) {
        let run = &self.run;
        run.status
            .set_lease_activity(&self.owned.lease().id, LeaseActivity::Releasing);
        match lease_persistence::release(
            run.store.as_ref(),
            self.key(),
            &run.config,
            &run.clock,
            cancellation,
        )
        .await
        {
            Ok(true) => {
                tracing::info!(target: "azure_data_cosmos::change_feed", event = "cfp.lease_released",
                    workload_name = %run.config.workload_name, worker_name = %run.config.worker_name,
                    lease_token = %self.owned.lease().id, "released change feed lease");
                if let Some(alerts) = &run.alerts {
                    alerts.released(&self.owned.lease().id);
                }
            }
            Ok(false) => self.lose_ownership(),
            Err(error) => self.report("release", &error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CancellationSignal, CancellationSource, ChangeFeedLeaseStore, ChangeFeedProcessorConfig,
        ChangeFeedSource, Clock, ContainerReference, LeaseActor, LeaseActorFactory,
        LeaseActorHandle, LeaseExit, LeaseStoreError, LeaseStoreRecordKey, OwnedLease,
        StatusRegistry,
    };
    use crate::{
        change_feed::processor::{
            lease_store_records::{Checkpoint, DurableCheckpoint, Lease},
            ChangeFeedPage, ChangeFeedProcessorMode, CreateOutcome, DeleteCondition,
            LeaseStoreContext, LeaseStoreListPage, LeaseStoreRecord, ReplaceOutcome,
        },
        error::CosmosError,
        models::{
            AccountReference, ChangeFeedStartFrom, ContainerProperties, EffectivePartitionKey,
            FeedRange, MaxItemCountHint,
        },
    };
    use async_lock::Semaphore;
    use async_trait::async_trait;
    use futures::{channel::mpsc, future::FusedFuture, FutureExt};
    use serde_json::{json, Value};
    use std::{
        future::pending,
        panic::{resume_unwind, AssertUnwindSafe},
        sync::{Arc, Mutex},
        time::Duration,
    };
    use time::OffsetDateTime;
    use tokio::{sync::Notify, time::timeout};
    use url::Url;

    pub(super) const INJECTED_PANIC: &str = "injected lease actor panic";
    const WAIT: Duration = Duration::from_secs(5);

    #[cfg(feature = "__internal_in_memory_emulator")]
    mod renewal {
        use super::LeaseStoreError;
        use crate::change_feed::processor::test_support::{
            config, deferred, record, secs, with_test_runtime, Action, Alerts, LeaseDiagnostic, Op,
            TestRuntime, A, TICK,
        };
        use crate::change_feed::processor::DriverProcessorRuntime;
        use tracing::instrument::WithSubscriber;

        #[test]
        fn heartbeat_preserves_the_freshly_read_checkpoint() {
            with_test_runtime(async |runtime, store| {
                store.seed_unowned(A, "C100");
                let worker = runtime.worker(config(deferred(300)));
                worker.start().await.expect("start billing worker");
                runtime.settle().await;
                runtime.feed.deliver(A, "C120");
                let batch = worker.next_batch().await.expect("expected orders batch");
                assert_eq!(batch.lease_token, A);
                runtime.trace.clear();
                store.seed(record(A, "e2", Some("worker-a"), Some("C150")));
                let mut before = store.body(A);
                let read = store.hold(Op::Read, A);
                let replace = store.hold(Op::Replace, A);
                runtime.advance(secs(10)).await;
                assert_eq!(runtime.trace.operations(A), [Op::Read]);
                runtime.advance(secs(1)).await;
                read.notify_one();
                runtime.settle().await;
                assert_eq!(runtime.trace.operations(A), [Op::Read, Op::Replace]);
                assert_eq!(runtime.trace.times(Op::Replace, A), [secs(11)]);
                runtime.advance(secs(1)).await;
                replace.notify_one();
                runtime.settle().await;
                assert_eq!(runtime.trace.times(Op::Read, A), [secs(10)]);
                assert_eq!(runtime.trace.times(Op::Commit, A), [secs(12)]);
                assert_eq!(runtime.trace.writes(A)[0].token, "e2");
                assert_eq!(store.stored(A).concurrency_token, "e3");
                let after = store.body(A);
                assert_ne!(before["last_heartbeat_at"], after["last_heartbeat_at"]);
                before["last_heartbeat_at"] = after["last_heartbeat_at"].clone();
                assert_eq!(after, before);
                assert!(runtime.tasks.owns_lease_locally(A));
                assert!(runtime.trace.calls(Op::Started, A).is_empty());
                // The 11s write, not the 10s read or 12s confirmation, sets the deadline.
                runtime.advance(secs(9) - TICK).await;
                assert_eq!(runtime.trace.times(Op::Read, A), [secs(10)]);
                runtime.advance(TICK).await;
                assert_eq!(runtime.trace.times(Op::Read, A), [secs(10), secs(21)]);
                assert_eq!(runtime.trace.times(Op::Replace, A), [secs(11), secs(21)]);
                assert_eq!(runtime.trace.writes(A)[1].token, "e3");
                batch.ack_handle.abandon();
            });
        }

        async fn accept_pending_c120(
            runtime: &TestRuntime,
            worker: &DriverProcessorRuntime,
            lost: &LeaseDiagnostic,
        ) {
            worker
                .start()
                .with_subscriber(lost.subscriber())
                .await
                .expect("start worker A");
            runtime.settle().await;
            runtime.feed.deliver(A, "C120");
            let batch = worker.next_batch().await.expect("expected orders batch");
            assert_eq!(batch.lease_token, A);
            batch.ack_handle.ack().await;
            runtime.settle().await;
            assert!(worker.status().leases[0].has_dirty_deferred);
            runtime.trace.clear();
        }

        #[test]
        fn peer_owner_stops_pending_processing() {
            with_test_runtime(async |runtime, store| {
                store.seed_unowned(A, "C100");
                let lost = LeaseDiagnostic::loss(A);
                let worker = runtime.worker(config(deferred(300)));
                accept_pending_c120(runtime, &worker, &lost).await;

                store.seed(record(A, "e2", Some("worker-b"), Some("C100")));
                runtime.advance(secs(10)).await;
                assert!(!runtime.tasks.owns_lease_locally(A));
                lost.assert_reported();
                runtime.advance(secs(10)).await;
                worker.stop().await.unwrap();
                assert_eq!(runtime.trace.operations(A), [Op::Read, Op::Finished]);
            });
        }

        #[test]
        fn cleared_owner_stops_pending_processing() {
            with_test_runtime(async |runtime, store| {
                store.seed_unowned(A, "C100");
                let lost = LeaseDiagnostic::loss(A);
                let worker = runtime.worker(config(deferred(300)));
                accept_pending_c120(runtime, &worker, &lost).await;

                store.seed(record(A, "e2", None, Some("C100")));
                runtime.advance(secs(10)).await;
                assert!(!runtime.tasks.owns_lease_locally(A));
                lost.assert_reported();
                runtime.advance(secs(10)).await;
                worker.stop().await.unwrap();
                assert_eq!(runtime.trace.operations(A), [Op::Read, Op::Finished]);
            });
        }

        #[test]
        fn missing_lease_stops_pending_processing() {
            with_test_runtime(async |runtime, store| {
                store.seed_unowned(A, "C100");
                let lost = LeaseDiagnostic::loss(A);
                let worker = runtime.worker(config(deferred(300)));
                accept_pending_c120(runtime, &worker, &lost).await;

                store.remove(A);
                runtime.advance(secs(10)).await;
                assert!(!runtime.tasks.owns_lease_locally(A));
                lost.assert_reported();
                runtime.advance(secs(10)).await;
                worker.stop().await.unwrap();
                assert_eq!(runtime.trace.operations(A), [Op::Read, Op::Finished]);
            });
        }

        #[test]
        fn reacquisition_resumes_from_the_peers_checkpoint() {
            with_test_runtime(async |runtime, store| {
                store.seed_unowned(A, "C100");
                let worker =
                    runtime.worker(config(deferred(300)).with_lease_acquire_interval(secs(15)));
                worker.start().await.expect("start billing worker");
                runtime.settle().await;
                runtime.feed.deliver(A, "C120");
                let batch = worker.next_batch().await.expect("expected orders batch");
                assert_eq!(batch.lease_token, A);
                batch.ack_handle.ack().await;
                runtime.settle().await;
                assert!(worker.status().leases[0].has_dirty_deferred);
                runtime.trace.clear();
                store.seed(record(A, "e2", Some("worker-b"), Some("C150")));
                runtime.advance(secs(10)).await;
                assert_eq!(runtime.trace.times(Op::Finished, A), [secs(10)]);
                runtime
                    .tasks
                    .set_discovery_utc("2026-01-01T00:00:00Z", secs(5));
                runtime.advance(secs(5)).await;
                assert_eq!(runtime.trace.times(Op::List, ""), [secs(15)]);
                assert!(runtime.trace.writes(A).is_empty());
                runtime.advance(secs(1)).await;
                store.seed(record(A, "e3", None, Some("C150")));
                runtime.advance(secs(14)).await;
                assert_eq!(runtime.trace.times(Op::List, ""), [secs(15), secs(30)]);
                assert_eq!(runtime.trace.times(Op::Replace, A), [secs(30)]);
                assert_eq!(runtime.trace.writes(A)[0].token, "e3");
                assert_eq!(runtime.trace.times(Op::Started, A), [secs(30)]);
                assert_eq!(runtime.trace.calls(Op::Poll, A)[0].token, "C150");
            });
        }

        #[test]
        fn read_failures_past_expiration_do_not_revoke_ownership() {
            with_test_runtime(async |runtime, store| {
                store.seed_unowned(A, "C100");
                let worker = runtime.worker(config(deferred(300)));
                let mut alerts = Alerts::start_worker(runtime, &worker).await;
                runtime.feed.deliver(A, "C120");
                let batch = worker.next_batch().await.expect("expected orders batch");
                assert_eq!(batch.lease_token, A);
                runtime.trace.clear();
                for round in 1..=8 {
                    for _ in 0..6 {
                        store.script(
                            Op::Read,
                            A,
                            Action::Fail(LeaseStoreError::transient("unavailable")),
                        );
                    }
                    runtime.advance(secs(10) - TICK).await;
                    assert_eq!(runtime.trace.calls(Op::Read, A).len(), (round - 1) * 6);
                    runtime.advance(TICK).await;
                    runtime.finish_backoffs().await;
                    assert_eq!(runtime.trace.calls(Op::Read, A).len(), round * 6);
                    alerts.assert_one(A, "lease_renewal_failed");
                    assert!(runtime.tasks.owns_lease_locally(A));
                    assert!(runtime.trace.writes(A).is_empty());
                }
                let failed = runtime.trace.now();
                assert!(failed > secs(90), "faults must span lease expiration");
                batch.ack_handle.ack().await;
                runtime.settle().await;
                assert_eq!(
                    runtime.trace.calls(Op::Poll, A).last().unwrap().token,
                    "C120"
                );
                runtime.advance(secs(10) - TICK).await;
                assert_eq!(runtime.trace.calls(Op::Read, A).len(), 48);
                runtime.advance(TICK).await;
                assert_eq!(
                    runtime.trace.times(Op::Read, A).last(),
                    Some(&(failed + secs(10)))
                );
                assert_eq!(runtime.trace.times(Op::Replace, A), [failed + secs(10)]);
                assert_eq!(runtime.trace.writes(A)[0].token, "e1");
                assert_eq!(store.body(A)["continuation_token"], "C100");
                assert_eq!(store.stored(A).concurrency_token, "e2");
                assert!(
                    runtime.trace.calls(Op::Started, A).is_empty()
                        && runtime.trace.calls(Op::Finished, A).is_empty()
                );
            });
        }

        #[test]
        fn transient_renewal_rejection_exhausts_only_transport_retries() {
            with_test_runtime(async |runtime, store| {
                store.seed_unowned(A, "C100");
                let worker = runtime.worker(config(deferred(300)));
                let mut alerts = Alerts::start_worker(runtime, &worker).await;
                runtime.feed.deliver(A, "C120");
                let batch = worker.next_batch().await.expect("expected orders batch");
                assert_eq!(batch.lease_token, A);
                runtime.trace.clear();

                for _ in 0..6 {
                    let rejected = LeaseStoreError::transient("rejected").with_write_not_applied();
                    store.script(Op::Replace, A, Action::Fail(rejected));
                }
                runtime.advance(secs(10)).await;
                runtime.finish_backoffs().await;
                let failed = runtime.trace.now();
                alerts.assert_one(A, "lease_renewal_failed");
                assert!(runtime.tasks.owns_lease_locally(A));
                assert_eq!(store.stored(A).concurrency_token, "e1");
                batch.ack_handle.ack().await;
                assert_processing_continues_until_next_renewal(runtime).await;
                assert_eq!(runtime.trace.writes(A).len(), 6, "unexpected renewal retry");
                assert!(runtime.trace.writes(A).iter().all(|e| e.token == "e1"));
                runtime.advance(TICK).await;
                let renewed = runtime.trace.writes(A);
                assert_eq!(
                    renewed.len(),
                    7,
                    "only the scheduled renewal may follow the failure"
                );
                assert_eq!(renewed.last().unwrap().token, "e1");
                assert_eq!(runtime.trace.calls(Op::Read, A)[1].token, "e1");
                assert_renewal_on_schedule(runtime, failed + secs(10));
            });
        }

        #[test]
        fn permanent_renewal_rejection_waits_for_the_next_interval() {
            with_test_runtime(async |runtime, store| {
                store.seed_unowned(A, "C100");
                let worker = runtime.worker(config(deferred(300)));
                let mut alerts = Alerts::start_worker(runtime, &worker).await;
                runtime.feed.deliver(A, "C120");
                let batch = worker.next_batch().await.expect("expected orders batch");
                assert_eq!(batch.lease_token, A);
                runtime.trace.clear();

                let rejected = LeaseStoreError::permanent("rejected").with_write_not_applied();
                store.script(Op::Replace, A, Action::Fail(rejected));
                runtime.advance(secs(10)).await;
                let failed = runtime.trace.now();
                alerts.assert_one(A, "lease_renewal_failed");
                assert!(runtime.tasks.owns_lease_locally(A));
                assert_eq!(store.stored(A).concurrency_token, "e1");
                batch.ack_handle.ack().await;
                assert_processing_continues_until_next_renewal(runtime).await;
                assert_eq!(runtime.trace.writes(A).len(), 1, "unexpected renewal retry");
                assert!(runtime.trace.writes(A).iter().all(|e| e.token == "e1"));
                runtime.advance(TICK).await;
                let renewed = runtime.trace.writes(A);
                assert_eq!(
                    renewed.len(),
                    2,
                    "only the scheduled renewal may follow the failure"
                );
                assert_eq!(renewed.last().unwrap().token, "e1");
                assert_eq!(runtime.trace.calls(Op::Read, A)[1].token, "e1");
                assert_renewal_on_schedule(runtime, failed + secs(10));
            });
        }

        #[test]
        fn unknown_uncommitted_renewal_requires_a_fresh_read() {
            with_test_runtime(async |runtime, store| {
                store.seed_unowned(A, "C100");
                let worker = runtime.worker(config(deferred(300)));
                let mut alerts = Alerts::start_worker(runtime, &worker).await;
                runtime.feed.deliver(A, "C120");
                let batch = worker.next_batch().await.expect("expected orders batch");
                assert_eq!(batch.lease_token, A);
                runtime.trace.clear();

                store.script(Op::Replace, A, Action::LoseResponse);
                runtime.advance(secs(10)).await;
                let failed = runtime.trace.now();
                alerts.assert_one(A, "lease_renewal_failed");
                assert!(runtime.tasks.owns_lease_locally(A));
                assert_eq!(store.stored(A).concurrency_token, "e1");
                batch.ack_handle.ack().await;
                assert_processing_continues_until_next_renewal(runtime).await;
                assert_eq!(runtime.trace.writes(A).len(), 1, "unexpected renewal retry");
                assert!(runtime.trace.writes(A).iter().all(|e| e.token == "e1"));
                runtime.advance(TICK).await;
                let renewed = runtime.trace.writes(A);
                assert_eq!(
                    renewed.len(),
                    2,
                    "only the scheduled renewal may follow the failure"
                );
                assert_eq!(renewed.last().unwrap().token, "e1");
                assert_eq!(runtime.trace.calls(Op::Read, A)[1].token, "e1");
                assert_renewal_on_schedule(runtime, failed + secs(10));
            });
        }

        #[test]
        fn unknown_committed_renewal_requires_a_fresh_read() {
            with_test_runtime(async |runtime, store| {
                store.seed_unowned(A, "C100");
                let worker = runtime.worker(config(deferred(300)));
                let mut alerts = Alerts::start_worker(runtime, &worker).await;
                runtime.feed.deliver(A, "C120");
                let batch = worker.next_batch().await.expect("expected orders batch");
                assert_eq!(batch.lease_token, A);
                runtime.trace.clear();

                store.script(Op::Commit, A, Action::LoseResponse);
                runtime.advance(secs(10)).await;
                let failed = runtime.trace.now();
                alerts.assert_one(A, "lease_renewal_failed");
                assert!(runtime.tasks.owns_lease_locally(A));
                assert_eq!(store.stored(A).concurrency_token, "e2");
                batch.ack_handle.ack().await;
                assert_processing_continues_until_next_renewal(runtime).await;
                assert_eq!(runtime.trace.writes(A).len(), 1, "unexpected renewal retry");
                assert!(runtime.trace.writes(A).iter().all(|e| e.token == "e1"));
                runtime.advance(TICK).await;
                let renewed = runtime.trace.writes(A);
                assert_eq!(
                    renewed.len(),
                    2,
                    "only the scheduled renewal may follow the failure"
                );
                assert_eq!(renewed.last().unwrap().token, "e2");
                assert_eq!(runtime.trace.calls(Op::Read, A)[1].token, "e2");
                assert_renewal_on_schedule(runtime, failed + secs(10));
            });
        }

        async fn assert_processing_continues_until_next_renewal(runtime: &TestRuntime) {
            runtime.settle().await;
            assert_eq!(
                runtime.trace.calls(Op::Poll, A).last().unwrap().token,
                "C120"
            );
            runtime.advance(secs(10) - TICK).await;
            assert_eq!(runtime.trace.times(Op::Read, A), [secs(10)]);
        }

        fn assert_renewal_on_schedule(runtime: &TestRuntime, due: std::time::Duration) {
            assert_eq!(runtime.trace.times(Op::Read, A), [secs(10), due]);
            assert_eq!(runtime.trace.calls(Op::Commit, A).last().unwrap().at, due);
            assert_eq!(runtime.store.body(A)["continuation_token"], "C100");
            assert!(
                runtime.trace.calls(Op::Started, A).is_empty()
                    && runtime.trace.calls(Op::Finished, A).is_empty()
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lease_actor_panic_waits_for_partition_processor_termination() {
        // Setup
        let clock = Clock::new_test();
        let renewal = Duration::from_secs(1);
        let shutdown = CancellationSource::new();
        let probe = Arc::new(RenewalPanicProbe::default());
        let lease_actor_factory = lease_actor_factory(&clock, renewal, &shutdown, probe.clone());
        let mut lease = Lease::initial(
            FeedRange::new(EffectivePartitionKey::MIN, "80".try_into().unwrap()).unwrap(),
        );
        lease.owner = Some(lease_actor_factory.config.worker_name.clone());
        lease.last_heartbeat_at = Some(OffsetDateTime::now_utc());
        let LeaseActorHandle {
            cancellation,
            completion,
        } = Arc::new(lease_actor_factory).start(OwnedLease::for_test(lease), clock.now());
        let mut completion = completion.fuse();

        let exercise = async {
            // Action: trigger the renewal panic while the first read is pending.
            probe.first_read_started.notified().await;
            clock.advance(renewal);

            // Verify: the caller still holds the cancellation source, even on unwind.
            let early = futures::select_biased! {
                result = &mut completion => Some(result),
                () = probe.partition_at_exit.notified().fuse() => None,
            };
            probe.allow_partition_exit.notify_one();
            let finished_early = early.is_some();
            let (_, outcome) = match early {
                Some(result) => result,
                None => (&mut completion).await,
            };
            match outcome {
                Err(error) | Ok(LeaseExit::Ended(Err(error))) => assert!(
                    error.to_string().contains(INJECTED_PANIC),
                    "Expected the injected lease actor panic, got {error}"
                ),
                Ok(_) => panic!("Expected the injected panic, not a normal exit"),
            }
            assert!(
                !finished_early,
                "Lease actor completed before partition exit"
            );
            assert_eq!(
                *probe.order.lock().unwrap(),
                [Event::PartitionJoined, Event::LeaseActorFinished],
                "Lease actor finished before its partition task joined"
            );
        };
        let result = timeout(WAIT, AssertUnwindSafe(exercise).catch_unwind()).await;

        // A dropped partition task handle detaches it. Drain its exit independently of the join probe.
        cancellation.cancel();
        probe.allow_partition_exit.notify_one();
        let cleanup = timeout(WAIT, async {
            if !completion.is_terminated() {
                let _ = completion.await;
            }
            probe.partition_finished.notified().await;
        })
        .await;
        match cleanup {
            Ok(()) => {
                eprintln!("Cleanup: lease actor completion drained and partition task exited")
            }
            Err(_) => eprintln!("Cleanup timed out waiting for lease actor or partition task exit"),
        }
        if let Err(payload) =
            result.expect("Timed out waiting for read, cancellation or actor completion")
        {
            resume_unwind(payload);
        }
        cleanup.expect("Lease actor or partition task did not exit");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn panic_before_renewal_releases_only_the_owner_after_partition_join() {
        // Setup
        let owned = owned_lease("worker-a", "C100");
        let durable = stored_lease("worker-a", "C120");

        // Action
        let (error, events) =
            run_panicking_lease_actor(owned, &durable, PanicAt::BeforeRenewal).await;

        // Verify
        assert!(error.to_string().contains(INJECTED_PANIC), "{error}");
        let mut released = durable;
        released["owner"] = Value::Null;
        assert_eq!(
            events,
            [
                Event::PartitionJoined,
                Event::Read("-80".into(), "version-120".into()),
                Event::Replace("-80".into(), "version-120".into(), released),
                Event::LeaseActorFinished,
            ],
            "Release must read after join and clear only the stored owner using the fresh OCC token"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn panic_during_unconfirmed_renewal_skips_release() {
        // Setup
        let owned = owned_lease("worker-a", "C100");
        let durable = stored_lease("worker-a", "C120");

        // Action
        let (error, events) = run_panicking_lease_actor(owned, &durable, PanicAt::WriteSent).await;

        // Verify: the original write may still commit. No release read or second write.
        assert!(error.to_string().contains(INJECTED_PANIC), "{error}");
        let operations: Vec<_> = events
            .iter()
            .filter(|event| matches!(event, Event::Read(..) | Event::Replace(..)))
            .collect();
        assert!(
            matches!(operations.as_slice(), [Event::Read(..), Event::Replace(_, _, payload)] if payload["owner"] == "worker-a"),
            "Expected only the unresolved renewal, got {operations:?}"
        );
    }

    fn owned_lease(owner: &str, cursor: &str) -> OwnedLease {
        let mut lease = Lease::initial(
            FeedRange::new(EffectivePartitionKey::MIN, "80".try_into().unwrap()).unwrap(),
        );
        lease.owner = Some(owner.into());
        lease.last_heartbeat_at = Some(OffsetDateTime::UNIX_EPOCH);
        lease.checkpoint = Some(DurableCheckpoint::for_test(Checkpoint {
            continuation_token: cursor.into(),
            processed_at: Some(OffsetDateTime::UNIX_EPOCH),
        }));
        OwnedLease::for_test(lease)
    }

    fn stored_lease(owner: &str, cursor: &str) -> Value {
        json!({
            "feed_mode": "latest_version",
            "feed_range": {"min": "", "max": "80"},
            "owner": owner,
            "last_heartbeat_at": "2026-01-01T00:00:20Z",
            "continuation_token": cursor,
            "processed_at": "2026-01-01T00:00:15Z"
        })
    }

    async fn run_panicking_lease_actor(
        owned: OwnedLease,
        durable: &Value,
        panic_at: PanicAt,
    ) -> (CosmosError, Vec<Event>) {
        let clock = Clock::new_test();
        let renewal = Duration::from_secs(1);
        let shutdown = CancellationSource::new();
        let probe = Arc::new(RenewalPanicProbe {
            panic_at,
            ..Default::default()
        });
        let mut lease_actor_factory =
            lease_actor_factory(&clock, renewal, &shutdown, probe.clone());
        Arc::make_mut(&mut lease_actor_factory.config).worker_name = "worker-a".into();
        lease_actor_factory.store = Arc::new(TestStore {
            record: Some(LeaseStoreRecord::new(
                "-80",
                "version-120",
                serde_json::to_vec(durable).unwrap(),
            )),
            probe: probe.clone(),
        });
        // These cases observe the join without holding up partition termination.
        probe.allow_partition_exit.notify_one();
        let LeaseActorHandle {
            cancellation,
            completion,
        } = Arc::new(lease_actor_factory).start(owned, clock.now());
        let mut completion = completion.fuse();
        let exercise = async {
            probe.first_read_started.notified().await;
            clock.advance(renewal);
            (&mut completion).await
        };
        let result = timeout(WAIT, AssertUnwindSafe(exercise).catch_unwind()).await;
        cancellation.cancel();
        probe.allow_partition_exit.notify_one();
        let cleanup = timeout(WAIT, async {
            if !completion.is_terminated() {
                let _ = completion.await;
            }
            probe.partition_finished.notified().await;
        })
        .await;
        if cleanup.is_err() {
            eprintln!("Cleanup timed out waiting for lease actor or partition task exit");
        }
        let (_, outcome) = result
            .expect("Timed out waiting for renewal panic")
            .unwrap_or_else(|payload| resume_unwind(payload));
        cleanup.expect("Lease actor or partition task did not exit");
        let error = match outcome {
            Err(error) | Ok(LeaseExit::Ended(Err(error))) => error,
            Ok(_) => panic!("Expected the injected panic, not a normal exit"),
        };
        let events = std::mem::take(&mut *probe.order.lock().unwrap());
        (error, events)
    }

    #[derive(Default)]
    enum PanicAt {
        #[default]
        BeforeRenewal,
        WriteSent,
    }

    #[derive(Debug, PartialEq)]
    enum Event {
        PartitionJoined,
        Read(String, String),
        Replace(String, String, Value),
        LeaseActorFinished,
    }

    #[derive(Default)]
    pub(in crate::change_feed::processor) struct RenewalPanicProbe {
        panic_at: PanicAt,
        write_sent: Notify,
        first_read_started: Notify,
        partition_at_exit: Notify,
        allow_partition_exit: Notify,
        partition_finished: Notify,
        order: Mutex<Vec<Event>>,
    }

    impl RenewalPanicProbe {
        pub(super) async fn panic_during_renewal(&self, lease_actor: &mut LeaseActor) -> ! {
            if matches!(self.panic_at, PanicAt::WriteSent) {
                // Panic outside the provider's unwind boundary, while its response is pending.
                futures::select_biased! {
                    () = lease_actor.renew().fuse() => panic!("Renewal returned before the fault"),
                    () = self.write_sent.notified().fuse() => {}
                }
            }
            panic!("{INJECTED_PANIC}");
        }

        pub(super) async fn before_partition_task_exit(&self, period: &CancellationSignal) {
            if period.is_cancelled() {
                self.partition_at_exit.notify_one();
                self.allow_partition_exit.notified().await;
            }
            self.partition_finished.notify_one();
        }

        pub(super) fn partition_joined(&self) {
            self.order.lock().unwrap().push(Event::PartitionJoined);
        }
    }

    pub(super) struct LeaseActorExit(pub(super) Arc<RenewalPanicProbe>);

    impl Drop for LeaseActorExit {
        fn drop(&mut self) {
            self.0.order.lock().unwrap().push(Event::LeaseActorFinished);
        }
    }

    fn lease_actor_factory(
        clock: &Clock,
        renewal: Duration,
        shutdown: &CancellationSource,
        probe: Arc<RenewalPanicProbe>,
    ) -> LeaseActorFactory {
        let config = ChangeFeedProcessorConfig::new(
            "billing",
            "worker-01",
            ChangeFeedProcessorMode::LatestVersion,
        )
        .with_lease_renew_interval(renewal)
        .with_poller_count(1);
        let status = StatusRegistry::new(&config, clock.clone());
        let account = AccountReference::with_account_key(
            Url::parse("https://example.invalid/").unwrap(),
            "test-key",
        );
        let properties = ContainerProperties {
            id: "orders".into(),
            partition_key: "/pk".into(),
            vector_embedding_policy: None,
            system_properties: Default::default(),
        };
        LeaseActorFactory {
            workload_key: "billing_example_db_orders".into(),
            container: ContainerReference::new(
                account,
                "db",
                "db-rid",
                "orders",
                "orders-rid",
                &properties,
            ),
            poll_capacity: Arc::new(Semaphore::new(config.poller_count)),
            config: Arc::new(config),
            store: Arc::new(TestStore {
                record: None,
                probe: probe.clone(),
            }),
            source: probe.clone(),
            batch_tx: mpsc::unbounded().0,
            status,
            alerts: None,
            clock: clock.clone(),
            shutdown: shutdown.signal(),
            abort_cleanup: CancellationSource::new(),
            renewal_panic: Some(probe),
        }
    }

    #[async_trait]
    impl ChangeFeedSource for RenewalPanicProbe {
        async fn poll_range(
            &self,
            _: &ContainerReference,
            _: &FeedRange,
            _: ChangeFeedProcessorMode,
            _: &ChangeFeedStartFrom,
            _: Option<&str>,
            _: MaxItemCountHint,
        ) -> Result<ChangeFeedPage, CosmosError> {
            self.first_read_started.notify_one();
            pending().await
        }

        async fn resolve_overlapping_online_ranges(
            &self,
            _: &ContainerReference,
            _: &FeedRange,
            _: bool,
        ) -> Result<Vec<FeedRange>, CosmosError> {
            unreachable!("the partition never completes its first read")
        }
    }

    struct TestStore {
        record: Option<LeaseStoreRecord>,
        probe: Arc<RenewalPanicProbe>,
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for TestStore {
        async fn read(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
        ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
            if let Some(record) = &self.record {
                self.probe
                    .order
                    .lock()
                    .unwrap()
                    .push(Event::Read(key.id.into(), record.concurrency_token.clone()));
            }
            Ok(self.record.clone())
        }

        async fn list(
            &self,
            _: &LeaseStoreContext,
            _: &str,
            _: Option<&str>,
            _: Option<u32>,
        ) -> Result<LeaseStoreListPage, LeaseStoreError> {
            unreachable!("no discovery")
        }

        async fn create(
            &self,
            _: &LeaseStoreContext,
            _: LeaseStoreRecordKey<'_>,
            _: &[u8],
        ) -> Result<CreateOutcome, LeaseStoreError> {
            unreachable!("lease already claimed")
        }

        async fn replace(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
            token: &str,
            payload: &[u8],
        ) -> Result<ReplaceOutcome, LeaseStoreError> {
            let payload: Value = serde_json::from_slice(payload).unwrap();
            let renewal = !payload["owner"].is_null();
            self.probe.order.lock().unwrap().push(Event::Replace(
                key.id.into(),
                token.into(),
                payload,
            ));
            if renewal && matches!(self.probe.panic_at, PanicAt::WriteSent) {
                self.probe.write_sent.notify_one();
                return pending().await;
            }
            if self
                .record
                .as_ref()
                .is_some_and(|record| record.concurrency_token == token)
            {
                Ok(ReplaceOutcome::Replaced("version-121".into()))
            } else {
                Ok(ReplaceOutcome::ConcurrencyMismatch)
            }
        }

        async fn delete(
            &self,
            _: &LeaseStoreContext,
            _: LeaseStoreRecordKey<'_>,
            _: DeleteCondition<'_>,
        ) -> Result<(), LeaseStoreError> {
            unreachable!("no topology changes")
        }
    }
}
