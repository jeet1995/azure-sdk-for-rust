// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use crate::{
    change_feed::processor::{
        config::{find_cosmos_error_in_chain, ChangeFeedProcessorConfig},
        lease_store::{
            execute_lease_store_mutation, execute_lease_store_read, CancellationSignal,
            ChangeFeedLeaseStore, CreateOutcome, DeleteCondition, LeaseStoreError,
            LeaseStoreRecordKey, ReplaceOutcome,
        },
        lease_store_records::{
            invalid_record, parse_coordination_record, ChangeFeedProcessorMode, Checkpoint,
            CoordinationRecord, Lease, ObservedLease,
        },
    },
    clock::Clock,
    error::{CosmosError, CosmosStatus},
};
use azure_core::http::StatusCode;
use std::{collections::HashSet, time::Instant};
use time::OffsetDateTime;

pub(super) fn map_store_error(operation: &str, err: LeaseStoreError) -> CosmosError {
    if let Some(cosmos_err) = find_cosmos_error_in_chain(&err) {
        return cosmos_err.clone();
    }
    let status = if err.is_transient() {
        CosmosStatus::new(StatusCode::ServiceUnavailable)
    } else {
        CosmosStatus::new(StatusCode::InternalServerError)
    };
    CosmosError::builder()
        .with_status(status)
        .with_message(format!("lease store '{operation}' failed: {err}"))
        .with_source(err)
        .build()
}

// Only a complete, validated listing can establish missing coverage.
pub(super) async fn list_leases(
    store: &dyn ChangeFeedLeaseStore,
    workload_key: &str,
    mode: ChangeFeedProcessorMode,
    clock: &Clock,
    stop: &CancellationSignal,
) -> Result<Vec<Lease>, LeaseStoreError> {
    let mut leases = Vec::new();
    let mut cursors = HashSet::new();
    let mut continuation = None;
    loop {
        let cursor = continuation.as_deref();
        let page = execute_lease_store_read("list_leases", clock, Some(stop), |ctx| async move {
            store.list(&ctx, workload_key, cursor, None).await
        })
        .await?;
        for record in page.records {
            if let CoordinationRecord::Lease(lease) =
                parse_coordination_record(&record, mode).map_err(LeaseStoreError::permanent)?
            {
                leases.push(lease);
            }
        }
        let Some(next) = page.continuation else {
            return Ok(leases);
        };
        if next.is_empty() || !cursors.insert(next.clone()) {
            return Err(LeaseStoreError::permanent(invalid_record(
                "invalid lease listing continuation",
            )));
        }
        continuation = Some(next);
    }
}

pub(super) async fn create_or_confirm(
    store: &dyn ChangeFeedLeaseStore,
    key: LeaseStoreRecordKey<'_>,
    mode: ChangeFeedProcessorMode,
    payload: &[u8],
    operation: &str,
    clock: &Clock,
    stop: &CancellationSignal,
) -> Result<(), LeaseStoreError> {
    let outcome =
        execute_lease_store_mutation(operation, clock, None, Some(stop), |ctx| async move {
            store.create(&ctx, key, payload).await
        })
        .await;
    let original = match outcome {
        Ok(CreateOutcome::Created(token)) if !token.trim().is_empty() => return Ok(()),
        Ok(CreateOutcome::Created(_)) => {
            return Err(LeaseStoreError::permanent(invalid_record(
                "create returned a blank OCC token",
            )))
        }
        Ok(CreateOutcome::AlreadyExists) => None,
        Err(err) if err.is_write_not_applied() => return Err(err),
        Err(err) => Some(err),
    };
    let confirmation = execute_lease_store_read("read", clock, Some(stop), |ctx| async move {
        store.read(&ctx, key).await
    })
    .await
    .and_then(|record| {
        let Some(record) = record.filter(|record| record.id == key.id) else {
            return Err(LeaseStoreError::permanent(invalid_record(format!(
                "could not confirm record '{}'",
                key.id
            ))));
        };
        // Parsing verifies the mode and that the bounds produce exactly the requested ID.
        parse_coordination_record(&record, mode).map_err(LeaseStoreError::permanent)?;
        Ok(())
    });
    confirmation.map_err(|err| original.unwrap_or(err))
}

pub(super) struct OwnedLease(Lease);

impl OwnedLease {
    pub(super) fn lease(&self) -> &Lease {
        &self.0
    }

    #[cfg(test)]
    pub(super) fn for_test(lease: Lease) -> Self {
        Self(lease)
    }
}

async fn replace(
    store: &dyn ChangeFeedLeaseStore,
    workload_key: &str,
    observation: &ObservedLease,
    config: &ChangeFeedProcessorConfig,
    candidate: Option<&Checkpoint>,
    clock: &Clock,
    stop: Option<&CancellationSignal>,
) -> Result<(ReplaceOutcome, Instant), LeaseStoreError> {
    let key = LeaseStoreRecordKey {
        workload_key,
        id: &observation.lease.id,
    };
    let payload = observation
        .lease
        .payload(config.feed_mode, candidate)
        .map_err(LeaseStoreError::permanent)?;
    let payload = payload.as_slice();
    execute_lease_store_mutation("replace", clock, None, stop, |ctx| async move {
        let started_at = clock.now();
        let result = store
            .replace(&ctx, key, &observation.concurrency_token, payload)
            .await?;
        Ok((result, started_at))
    })
    .await
}

pub(super) async fn try_acquire(
    store: &dyn ChangeFeedLeaseStore,
    workload_key: &str,
    mut observation: ObservedLease,
    config: &ChangeFeedProcessorConfig,
    clock: &Clock,
    stop: &CancellationSignal,
) -> Result<Option<(OwnedLease, Instant)>, LeaseStoreError> {
    observation.lease.owner = Some(config.worker_name.clone());
    observation.lease.last_heartbeat_at = Some(OffsetDateTime::now_utc());
    match replace(
        store,
        workload_key,
        &observation,
        config,
        None,
        clock,
        Some(stop),
    )
    .await?
    {
        (ReplaceOutcome::Replaced(token), started_at) => {
            let lease = observation
                .confirm_replace(token, None)
                .map_err(LeaseStoreError::permanent)?;
            Ok(Some((OwnedLease(lease), started_at)))
        }
        (ReplaceOutcome::ConcurrencyMismatch | ReplaceOutcome::NotFound, _) => Ok(None),
    }
}

async fn read_lease(
    store: &dyn ChangeFeedLeaseStore,
    key: LeaseStoreRecordKey<'_>,
    config: &ChangeFeedProcessorConfig,
    clock: &Clock,
    stop: Option<&CancellationSignal>,
) -> Result<Option<ObservedLease>, LeaseStoreError> {
    let record = execute_lease_store_read("read", clock, stop, |ctx| async move {
        store.read(&ctx, key).await
    })
    .await?;
    let Some(record) = record else {
        return Ok(None);
    };
    if record.id != key.id {
        return Err(LeaseStoreError::permanent(invalid_record(
            "unexpected lease ID",
        )));
    }
    let observation = ObservedLease::parse(record, config.feed_mode)
        .map_err(LeaseStoreError::permanent)?
        .ok_or_else(|| LeaseStoreError::permanent(invalid_record("expected processing lease")))?;
    Ok(Some(observation))
}

// Only the phase and the provider's own error are needed to distinguish
// recoverable rejection from failed revalidation or an uncertain write.
pub(super) enum Failure {
    InitialRead(LeaseStoreError),
    Write(LeaseStoreError),
    Other(LeaseStoreError),
}

impl OwnedLease {
    pub(super) async fn renew(
        &mut self,
        store: &dyn ChangeFeedLeaseStore,
        workload_key: &str,
        config: &ChangeFeedProcessorConfig,
        clock: &Clock,
        stop: &CancellationSignal,
    ) -> Result<Option<Instant>, Failure> {
        self.save_progress(store, workload_key, config, clock, stop, None)
            .await
    }

    pub(super) async fn checkpoint(
        &mut self,
        store: &dyn ChangeFeedLeaseStore,
        workload_key: &str,
        config: &ChangeFeedProcessorConfig,
        clock: &Clock,
        stop: &CancellationSignal,
        candidate: Checkpoint,
    ) -> Result<Option<Instant>, Failure> {
        self.save_progress(store, workload_key, config, clock, stop, Some(candidate))
            .await
    }

    async fn save_progress(
        &mut self,
        store: &dyn ChangeFeedLeaseStore,
        workload_key: &str,
        config: &ChangeFeedProcessorConfig,
        clock: &Clock,
        stop: &CancellationSignal,
        candidate: Option<Checkpoint>,
    ) -> Result<Option<Instant>, Failure> {
        let key = LeaseStoreRecordKey {
            workload_key,
            id: &self.0.id,
        };
        for conflicts in 0..=5 {
            let current = read_lease(store, key, config, clock, Some(stop))
                .await
                .map_err(if conflicts == 0 {
                    Failure::InitialRead
                } else {
                    Failure::Other
                })?;
            let Some(mut current) =
                current.filter(|o| o.lease.owner.as_ref() == Some(&config.worker_name))
            else {
                return Ok(None);
            };
            current.lease.last_heartbeat_at = Some(OffsetDateTime::now_utc());
            let (outcome, started_at) = replace(
                store,
                workload_key,
                &current,
                config,
                candidate.as_ref(),
                clock,
                Some(stop),
            )
            .await
            .map_err(Failure::Write)?;
            match outcome {
                ReplaceOutcome::Replaced(token) => {
                    self.0 = current
                        .confirm_replace(token, candidate)
                        .map_err(|e| Failure::Write(LeaseStoreError::permanent(e)))?;
                    return Ok(Some(started_at));
                }
                ReplaceOutcome::NotFound => return Ok(None),
                ReplaceOutcome::ConcurrencyMismatch => continue,
            }
        }
        Err(Failure::Other(LeaseStoreError::permanent(
            "lease conflict budget exhausted",
        )))
    }
}

pub(super) async fn retire(
    store: &dyn ChangeFeedLeaseStore,
    key: LeaseStoreRecordKey<'_>,
    config: &ChangeFeedProcessorConfig,
    clock: &Clock,
    stop: &CancellationSignal,
) -> Result<bool, Failure> {
    let Some(parent) = read_lease(store, key, config, clock, Some(stop))
        .await
        .map_err(Failure::InitialRead)?
    else {
        return Ok(true);
    };
    if parent.lease.owner.as_ref() != Some(&config.worker_name) {
        return Ok(false);
    }
    execute_lease_store_mutation("retire", clock, None, Some(stop), |ctx| async move {
        store
            .delete(&ctx, key, DeleteCondition::Unconditional)
            .await
    })
    .await
    .map_err(Failure::Write)?;
    Ok(true)
}

pub(super) async fn release(
    store: &dyn ChangeFeedLeaseStore,
    key: LeaseStoreRecordKey<'_>,
    config: &ChangeFeedProcessorConfig,
    clock: &Clock,
    abort_cleanup: &CancellationSignal,
) -> Result<bool, LeaseStoreError> {
    let Some(mut current) = read_lease(store, key, config, clock, Some(abort_cleanup))
        .await?
        .filter(|o| o.lease.owner.as_ref() == Some(&config.worker_name))
    else {
        return Ok(false);
    };
    current.lease.owner = None;
    match replace(
        store,
        key.workload_key,
        &current,
        config,
        None,
        clock,
        Some(abort_cleanup),
    )
    .await?
    .0
    {
        ReplaceOutcome::Replaced(token) => {
            current
                .confirm_replace(token, None)
                .map_err(LeaseStoreError::permanent)?;
            Ok(true)
        }
        ReplaceOutcome::NotFound => Ok(false),
        ReplaceOutcome::ConcurrencyMismatch => Err(LeaseStoreError::permanent(
            "release lost its observed version",
        )
        .with_write_not_applied()),
    }
}

#[cfg(all(test, feature = "__internal_in_memory_emulator"))]
mod tests {
    use super::{
        ChangeFeedLeaseStore, ChangeFeedProcessorConfig, ChangeFeedProcessorMode, Clock,
        CreateOutcome, DeleteCondition, LeaseStoreError, LeaseStoreRecordKey, ReplaceOutcome,
    };
    use crate::change_feed::processor::test_support::{
        config as worker_config, deferred, with_test_runtime, LeaseDiagnostic, Op, A,
    };
    use crate::{
        change_feed::processor::{
            lease_store::LEASE_OPERATION_TIMEOUT, ChangeFeedCheckpointPolicy, ChangeFeedPage,
            ChangeFeedSource, DriverProcessorRuntime, LeaseStoreContext, LeaseStoreListPage,
            LeaseStoreRecord, ProcessorState,
        },
        diagnostics::DiagnosticsContextBuilder,
        in_memory_emulator::{
            ContainerConfig, InMemoryEmulatorHttpClient, VirtualAccountConfig, VirtualRegion,
        },
        models::{
            AccountReference, ActivityId, ChangeFeedStartFrom, ContainerReference, FeedRange,
            MaxItemCountHint,
        },
        options::{DriverOptions, OperationOptions},
    };
    use async_trait::async_trait;
    use azure_core::http::StatusCode;
    use bytes::Bytes;
    use futures::FutureExt;
    use serde_json::{json, Value};
    use std::{
        future::{poll_fn, Future},
        panic::{resume_unwind, AssertUnwindSafe},
        pin::pin,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };
    use time::{format_description::well_known::Rfc3339, OffsetDateTime};
    use tokio::{
        sync::{watch, Notify},
        time::timeout,
    };
    use tracing::instrument::WithSubscriber;
    use url::Url;

    const WAIT: Duration = Duration::from_secs(10);
    const EXPIRATION: Duration = Duration::from_secs(2);
    const READ_FAILURE: &str = "injected release point read failure";

    #[test]
    fn release_uses_the_fresh_version_and_preserves_newer_progress() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(worker_config(deferred(300)));
            worker.start().await.expect("start billing worker");
            runtime.settle().await;
            assert_eq!(store.stored(A).concurrency_token, "e1");
            assert_eq!(runtime.trace.calls(Op::Poll, A)[0].token, "C100");
            let mut latest = store.body(A);
            latest["continuation_token"] = json!("C150");
            latest["processed_at"] = json!("2026-01-01T00:02:30Z");
            latest["last_heartbeat_at"] = json!("2026-01-01T00:03:00Z");
            store.seed(LeaseStoreRecord::new(
                A,
                "e2",
                serde_json::to_vec(&latest).unwrap(),
            ));
            runtime.trace.clear();

            // A successful page without a usable continuation ends just this period.
            runtime.feed.deliver(A, "");
            runtime.settle().await;

            assert_eq!(worker.status().state, ProcessorState::Running);
            assert!(!runtime.tasks.owns_lease_locally(A));
            assert_eq!(
                runtime.trace.operations(A),
                [Op::Read, Op::Replace, Op::Commit, Op::Finished]
            );
            assert_eq!(runtime.trace.calls(Op::Read, A)[0].token, "e2");
            assert_eq!(runtime.trace.writes(A)[0].token, "e2");
            assert_eq!(store.stored(A).concurrency_token, "e3");
            latest["owner"] = Value::Null;
            assert_eq!(runtime.trace.writes(A)[0].body, latest);
            assert_eq!(store.body(A), latest);
        });
    }

    #[tokio::test]
    async fn release_does_not_flush_pending_deferred_progress() {
        with_workers(async |a, _| {
            let ended = LeaseDiagnostic::failure("-FF", "lease_actor");
            a.runtime
                .start()
                .with_subscriber(ended.subscriber())
                .await
                .expect("start worker A");
            a.wait_for_claim().await;
            a.feed.page.notify_one();
            let batch = a.runtime.next_batch().await.expect("missing C120 batch");
            batch.ack_handle.ack().await;
            a.feed.wait_for_poll("C120").await;
            assert!(a.runtime.status().leases[0].has_dirty_deferred);
            assert_eq!(a.payload()["continuation_token"], "C100");
            let mut expected = a.publish_new_version("C100");
            expected["owner"] = Value::Null;

            a.feed.return_page_without_continuation();
            ended.wait().await;

            assert_eq!(a.runtime.status().state, ProcessorState::Running);
            assert!(
                a.runtime.status().leases.is_empty(),
                "failed ownership period is still active"
            );
            assert_eq!(
                a.attempts(),
                [
                    Attempt::Read("e2".into()),
                    Attempt::Replace("e2".into(), expected.clone()),
                    Attempt::Committed("e3".into())
                ]
            );
            assert_eq!(a.payload(), expected, "release must not flush pending C120");
        })
        .await;
    }

    #[tokio::test]
    async fn failed_release_read_with_pending_progress_leaves_the_lease_for_takeover() {
        with_workers(async |a, b| {
            let release_failure = LeaseDiagnostic::failure("-FF", "release");
            a.runtime
                .start()
                .with_subscriber(release_failure.subscriber())
                .await
                .expect("start worker A");
            a.wait_for_claim().await;
            a.feed.page.notify_one();
            let batch = a.runtime.next_batch().await.expect("missing C120 batch");
            batch.ack_handle.ack().await;
            a.feed.wait_for_poll("C120").await;
            assert!(a.runtime.status().leases[0].has_dirty_deferred);
            assert_eq!(a.payload()["continuation_token"], "C100");
            let stored = a.record();
            let polls = a.feed.polls.borrow().len();
            a.leases.fail_read.store(true, Ordering::Release);

            a.feed.return_page_without_continuation();
            release_failure.wait().await;
            assert_eq!(a.runtime.status().state, ProcessorState::Running);
            assert_eq!(a.attempts(), [Attempt::Read("e1".into())]);
            a.runtime.stop().await.expect("stop after failed recovery");
            assert_eq!(a.runtime.status().state, ProcessorState::Stopped);
            release_failure.assert_reported();
            assert_eq!(a.record(), stored);
            a.clock.advance(EXPIRATION * 2);
            b.runtime.start().await.expect("start worker B");
            b.wait_for_steal(&stored).await;
            assert_eq!(a.feed.polls.borrow().len(), polls);
            assert_eq!(a.attempts(), [Attempt::Read("e1".into())]);
        })
        .await;
    }

    #[tokio::test]
    async fn steal_fences_the_in_flight_release_with_pending_progress() {
        with_workers(async |a, b| {
            let ended = LeaseDiagnostic::failure("-FF", "lease_actor");
            a.runtime
                .start()
                .with_subscriber(ended.subscriber())
                .await
                .expect("start worker A");
            a.wait_for_claim().await;
            a.feed.page.notify_one();
            let batch = a.runtime.next_batch().await.expect("missing C120 batch");
            batch.ack_handle.ack().await;
            a.feed.wait_for_poll("C120").await;
            assert!(a.runtime.status().leases[0].has_dirty_deferred);
            assert_eq!(a.payload()["continuation_token"], "C100");
            let original = a.record();
            let mut released = a.payload();
            released["owner"] = Value::Null;
            a.hold_release(Hold::BeforeCommit);

            a.feed.return_page_without_continuation();
            a.leases.gate.wait_for_attempt().await;
            b.runtime
                .start()
                .await
                .expect("start worker B during A's release");
            b.wait_for_steal(&original).await;
            let stolen = b.record();
            a.leases.gate.open.notify_one();
            ended.wait().await;

            assert!(a.runtime.status().leases.is_empty());
            assert_eq!(a.runtime.status().state, ProcessorState::Running);
            a.runtime
                .stop()
                .await
                .expect("stop after ownership period ended");
            assert_eq!(a.runtime.status().state, ProcessorState::Stopped);
            assert_eq!(
                a.attempts(),
                [
                    Attempt::Read("e1".into()),
                    Attempt::Replace("e1".into(), released),
                    Attempt::Conflict
                ],
                "a stale release cannot retry with B's token"
            );
            assert_eq!(b.record(), stolen);
            b.feed.page.notify_one();
            let batch = b
                .runtime
                .next_batch()
                .await
                .expect("B stopped after the stale release");
            batch.ack_handle.ack().await;
            b.feed.wait_for_poll("C120").await;
            assert!(b.runtime.status().leases[0].has_dirty_deferred);
            assert_eq!(b.payload()["owner"], "worker-b");
            assert_eq!(b.payload()["continuation_token"], "C100");
        })
        .await;
    }

    #[tokio::test]
    async fn stop_does_not_require_the_full_release_replace_budget() {
        with_workers(async |a, _| {
            let release_failure = LeaseDiagnostic::failure("-FF", "release");
            a.runtime
                .start()
                .with_subscriber(release_failure.subscriber())
                .await
                .expect("start worker A");
            a.wait_for_claim().await;
            let mut released = a.payload();
            released["owner"] = Value::Null;
            a.hold_release(Hold::AfterCommit);
            a.feed.return_page_without_continuation();
            a.leases.gate.wait_for_attempt().await;
            let expected = [
                Attempt::Read("e1".into()),
                Attempt::Replace("e1".into(), released),
                Attempt::Committed("e2".into()),
            ];
            assert_eq!(a.attempts(), expected);
            assert_eq!(a.runtime.status().state, ProcessorState::Running);
            assert_eq!(
                *a.leases.gate.remaining.borrow(),
                Some(LEASE_OPERATION_TIMEOUT)
            );

            // Neither open the response gate nor advance the store's clock.
            let started = a.clock.now();
            a.runtime.stop().await.unwrap();
            let elapsed = a.clock.now() - started;
            assert_eq!(a.runtime.status().state, ProcessorState::Stopped);
            assert!(elapsed < LEASE_OPERATION_TIMEOUT);
            assert_eq!(a.attempts(), expected);
            release_failure.assert_reported();
        })
        .await;
    }

    #[derive(Clone, Debug, PartialEq)]
    enum Attempt {
        Read(String),
        Replace(String, Value),
        Committed(String),
        Conflict,
    }

    #[derive(Clone, Copy)]
    enum Hold {
        BeforeCommit,
        AfterCommit,
    }

    #[derive(Default)]
    struct Gate {
        hold: Mutex<Option<Hold>>,
        remaining: watch::Sender<Option<Duration>>,
        open: Notify,
    }

    impl Gate {
        async fn wait_for_attempt(&self) {
            self.remaining
                .subscribe()
                .wait_for(Option::is_some)
                .await
                .unwrap();
        }

        async fn wait_for_response(&self, ctx: &LeaseStoreContext) {
            let mut open = pin!(self.open.notified());
            poll_fn(|cx| {
                self.remaining.send_replace(ctx.remaining_budget());
                open.as_mut().poll(cx)
            })
            .await;
        }
    }

    // Workers share a persisted record, never their request logs or feed gates.
    struct Worker {
        runtime: DriverProcessorRuntime,
        clock: Clock,
        feed: Arc<OrderFeed>,
        leases: Arc<RecordingLeases>,
    }

    impl Worker {
        fn record(&self) -> LeaseStoreRecord {
            self.leases.record.lock().unwrap().clone()
        }

        fn payload(&self) -> Value {
            serde_json::from_slice(&self.record().payload).unwrap()
        }

        fn attempts(&self) -> Vec<Attempt> {
            self.leases.attempts.lock().unwrap().clone()
        }

        async fn wait_for_claim(&self) {
            self.feed.wait_for_poll("C100").await;
            let record = self.record();
            assert_eq!(record.concurrency_token, "e1");
            assert_eq!(self.payload()["owner"], "worker-a");
            self.leases.attempts.lock().unwrap().clear();
        }

        fn publish_new_version(&self, position: &str) -> Value {
            let mut stored = self.payload();
            stored["continuation_token"] = json!(position);
            stored["processed_at"] = json!("2026-01-01T00:02:30Z");
            stored["last_heartbeat_at"] = json!("2026-01-01T00:03:00Z");
            *self.leases.record.lock().unwrap() =
                LeaseStoreRecord::new("-FF", "e2", serde_json::to_vec(&stored).unwrap());
            stored
        }

        fn hold_release(&self, hold: Hold) {
            *self.leases.gate.hold.lock().unwrap() = Some(hold);
        }

        async fn wait_for_steal(&self, original: &LeaseStoreRecord) {
            // Discovery checks actual UTC, not the fake monotonic release clock.
            let heartbeat = |record: Value| {
                OffsetDateTime::parse(record["last_heartbeat_at"].as_str().unwrap(), &Rfc3339)
                    .unwrap()
            };
            let previous = heartbeat(serde_json::from_slice(&original.payload).unwrap());
            self.feed.wait_for_poll("C100").await;
            let stolen = self.payload();
            assert!(heartbeat(stolen.clone()) - previous > EXPIRATION);
            assert_eq!(stolen["owner"], "worker-b");
            assert_eq!(stolen["continuation_token"], "C100");
            assert_eq!(
                self.attempts(),
                [
                    Attempt::Replace("e1".into(), stolen),
                    Attempt::Committed("e2".into()),
                ]
            );
        }
    }

    async fn with_workers(exercise: impl AsyncFnOnce(&Worker, &Worker)) {
        let (a, b) = timeout(WAIT, workers())
            .await
            .expect("worker setup timed out");
        let outcome = AssertUnwindSafe(timeout(WAIT, exercise(&a, &b)))
            .catch_unwind()
            .await;
        a.leases.gate.open.notify_one();
        let cleanup = timeout(WAIT, async {
            tokio::join!(a.runtime.stop(), b.runtime.stop())
        })
        .await;
        if !matches!(outcome, Ok(Ok(()))) || !matches!(cleanup, Ok((Ok(()), Ok(())))) {
            eprintln!("Release attempts: {:?}; cleanup: {cleanup:?}", a.attempts());
        }
        outcome
            .unwrap_or_else(|panic| resume_unwind(panic))
            .expect("release observation timed out");
        let (a, b) = cleanup.expect("release cleanup timed out");
        a.expect("worker A cleanup failed");
        b.expect("worker B cleanup failed");
    }

    async fn workers() -> (Worker, Worker) {
        let endpoint = Url::parse("https://eastus.emulator.local").unwrap();
        let account =
            VirtualAccountConfig::new(vec![VirtualRegion::new("East US", endpoint.clone())])
                .unwrap();
        let emulator = Arc::new(InMemoryEmulatorHttpClient::new(account));
        emulator.store().create_database("db");
        emulator.store().create_container_with_config(
            "db",
            "orders",
            "/pk".into(),
            ContainerConfig::new()
                .with_partition_count(1)
                .build()
                .unwrap(),
        );
        let runtime = emulator.runtime_builder().build().await.unwrap();
        let account = AccountReference::with_account_key(endpoint, "ZW11bGF0b3Ita2V5");
        let driver = runtime
            .create_driver(DriverOptions::builder(account).build())
            .await
            .unwrap();
        let orders = driver
            .resolve_container("db", "orders", OperationOptions::default())
            .await
            .unwrap();
        let initial = json!({
            "feed_mode": "latest_version", "feed_range": {"min": "", "max": "FF"},
            "owner": null, "last_heartbeat_at": null, "continuation_token": "C100",
            "processed_at": "2026-01-01T00:01:40Z",
        });
        let store = Arc::new(Mutex::new(LeaseStoreRecord::new(
            "-FF",
            "e0",
            serde_json::to_vec(&initial).unwrap(),
        )));
        let worker = |name: &str, clock: Clock| {
            let leases = Arc::new(RecordingLeases {
                record: store.clone(),
                attempts: Mutex::default(),
                fail_read: AtomicBool::new(false),
                gate: Gate::default(),
            });
            let feed = Arc::new(OrderFeed::default());
            let config = ChangeFeedProcessorConfig::new(
                "billing",
                name,
                ChangeFeedProcessorMode::LatestVersion,
            )
            .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
                max_interval: Duration::from_secs(300),
            })
            .with_lease_acquire_interval(Duration::from_secs(1))
            .with_lease_renew_interval(Duration::from_secs(1))
            .with_lease_expiration_interval(EXPIRATION);
            let runtime = DriverProcessorRuntime::new(
                config,
                orders.clone(),
                leases.clone(),
                driver.clone(),
                feed.clone(),
                clock.clone(),
            )
            .unwrap();
            Worker {
                runtime,
                leases,
                feed,
                clock,
            }
        };
        (
            worker("worker-a", Clock::new_test()),
            worker("worker-b", Clock::default()),
        )
    }

    struct RecordingLeases {
        record: Arc<Mutex<LeaseStoreRecord>>,
        attempts: Mutex<Vec<Attempt>>,
        fail_read: AtomicBool,
        gate: Gate,
    }

    #[derive(Default)]
    struct OrderFeed {
        polls: watch::Sender<Vec<Option<String>>>,
        page: Notify,
        malformed_page: AtomicBool,
    }

    impl OrderFeed {
        fn return_page_without_continuation(&self) {
            self.malformed_page.store(true, Ordering::Release);
            self.page.notify_one();
        }

        async fn wait_for_poll(&self, position: &str) {
            self.polls
                .subscribe()
                .wait_for(|polls| polls.last().is_some_and(|p| p.as_deref() == Some(position)))
                .await
                .unwrap();
        }
    }

    #[async_trait]
    impl ChangeFeedSource for OrderFeed {
        async fn poll_range(
            &self,
            _: &ContainerReference,
            _: &FeedRange,
            _: ChangeFeedProcessorMode,
            _: &ChangeFeedStartFrom,
            position: Option<&str>,
            _: MaxItemCountHint,
        ) -> crate::error::Result<ChangeFeedPage> {
            self.polls
                .send_modify(|polls| polls.push(position.map(str::to_owned)));
            self.page.notified().await;
            let diagnostics =
                DiagnosticsContextBuilder::new(ActivityId::new_uuid(), Arc::default()).complete();
            Ok(ChangeFeedPage::new(
                StatusCode::Ok,
                vec![Bytes::from_static(br#"{"id":"order-120"}"#)],
                (!self.malformed_page.load(Ordering::Acquire)).then(|| "C120".into()),
                Arc::new(diagnostics),
                None,
            ))
        }

        async fn resolve_overlapping_online_ranges(
            &self,
            _: &ContainerReference,
            _: &FeedRange,
            _: bool,
        ) -> crate::error::Result<Vec<FeedRange>> {
            Ok(vec![FeedRange::full()])
        }
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for RecordingLeases {
        async fn read(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
        ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
            if key.id == ".info" {
                return Ok(Some(LeaseStoreRecord::new(
                    ".info",
                    "marker",
                    br#"{"feed_mode":"latest_version"}"#.to_vec(),
                )));
            }
            let record = self.record.lock().unwrap().clone();
            self.attempts
                .lock()
                .unwrap()
                .push(Attempt::Read(record.concurrency_token.clone()));
            if self.fail_read.load(Ordering::Acquire) {
                return Err(LeaseStoreError::permanent(READ_FAILURE));
            }
            Ok(Some(record))
        }

        async fn list(
            &self,
            _: &LeaseStoreContext,
            _: &str,
            _: Option<&str>,
            _: Option<u32>,
        ) -> Result<LeaseStoreListPage, LeaseStoreError> {
            Ok(LeaseStoreListPage::new(
                vec![self.record.lock().unwrap().clone()],
                None,
            ))
        }

        async fn create(
            &self,
            _: &LeaseStoreContext,
            _: LeaseStoreRecordKey<'_>,
            _: &[u8],
        ) -> Result<CreateOutcome, LeaseStoreError> {
            unreachable!("the workload is initialized")
        }

        async fn replace(
            &self,
            ctx: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
            token: &str,
            payload: &[u8],
        ) -> Result<ReplaceOutcome, LeaseStoreError> {
            self.attempts.lock().unwrap().push(Attempt::Replace(
                token.into(),
                serde_json::from_slice(payload).unwrap(),
            ));
            let hold = self.gate.hold.lock().unwrap().take();
            if matches!(hold, Some(Hold::BeforeCommit)) {
                self.gate.wait_for_response(ctx).await;
            }
            let next = {
                let mut record = self.record.lock().unwrap();
                if record.concurrency_token != token {
                    self.attempts.lock().unwrap().push(Attempt::Conflict);
                    return Ok(ReplaceOutcome::ConcurrencyMismatch);
                }
                let next = format!("e{}", token[1..].parse::<u32>().unwrap() + 1);
                *record = LeaseStoreRecord::new(key.id, &next, payload.to_vec());
                self.attempts
                    .lock()
                    .unwrap()
                    .push(Attempt::Committed(next.clone()));
                next
            };
            if matches!(hold, Some(Hold::AfterCommit)) {
                self.gate.wait_for_response(ctx).await;
            }
            Ok(ReplaceOutcome::Replaced(next))
        }

        async fn delete(
            &self,
            _: &LeaseStoreContext,
            _: LeaseStoreRecordKey<'_>,
            _: DeleteCondition<'_>,
        ) -> Result<(), LeaseStoreError> {
            unreachable!("there are no topology changes")
        }
    }
}
