// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use crate::{
    change_feed::processor::{
        change_feed_source::{clip_and_validate_overlapping_ranges, source_retry_after_delay},
        lease_actor::LeaseHandle,
        lease_persistence::{create_or_confirm, list_leases, map_store_error},
        lease_store::CancellationSignal,
        lease_store_records::{invalid_record, Checkpoint, DurableCheckpoint, Lease},
        workload_bootstrap::find_uncovered_sub_ranges,
        ChangeFeedLeaseStore, ChangeFeedProcessorMode, ChangeFeedSource, LeaseStoreRecordKey,
    },
    clock::Clock,
    driver::dataflow::validate_exact_coverage,
    error::{CosmosError, CosmosStatus, Result},
    models::{ContainerReference, FeedRange},
    timeout::with_timeout,
};
use azure_core::http::StatusCode;
use std::time::Duration;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct TopologyCoordinator<'a> {
    store: &'a dyn ChangeFeedLeaseStore,
    workload_key: &'a str,
    mode: ChangeFeedProcessorMode,
    clock: &'a Clock,
    shutdown: &'a CancellationSignal,
}

impl<'a> TopologyCoordinator<'a> {
    pub(super) fn new(
        store: &'a dyn ChangeFeedLeaseStore,
        workload_key: &'a str,
        mode: ChangeFeedProcessorMode,
        clock: &'a Clock,
        shutdown: &'a CancellationSignal,
    ) -> Self {
        Self {
            store,
            workload_key,
            mode,
            clock,
            shutdown,
        }
    }

    pub(super) async fn resolve_ranges(
        &self,
        source: &dyn ChangeFeedSource,
        container: &ContainerReference,
        lease: &LeaseHandle,
        parent: &FeedRange,
    ) -> Result<Vec<FeedRange>> {
        let deadline = self.clock.now() + LOOKUP_TIMEOUT;
        let lookup = async {
            let mut delay = Duration::from_millis(100);
            loop {
                if self.shutdown.is_cancelled() || !lease.is_owned() || self.clock.now() >= deadline
                {
                    return Err(lookup_timeout());
                }
                let result = source
                    .resolve_overlapping_online_ranges(container, parent, true)
                    .await
                    .and_then(|ranges| clip_and_validate_overlapping_ranges(parent, &ranges));
                match result {
                    Err(error) if error.status().is_transient() => {
                        self.clock
                            .sleep(source_retry_after_delay(&error).unwrap_or(delay))
                            .await;
                        delay = (delay * 2).min(Duration::from_millis(1600));
                    }
                    other => return other,
                }
            }
        };
        with_timeout(LOOKUP_TIMEOUT, lookup, self.clock.clone())
            .await
            .map_err(|_| lookup_timeout())?
    }

    pub(super) async fn recover_split(
        &self,
        source: &dyn ChangeFeedSource,
        lease: &mut LeaseHandle,
        parent: &FeedRange,
        physical: &[FeedRange],
        saved: Option<&DurableCheckpoint>,
        on_missing_without_checkpoint: impl FnOnce(),
    ) -> Result<()> {
        if !lease.is_owned() || self.shutdown.is_cancelled() {
            return Ok(());
        }
        let leases = list_leases(
            self.store,
            self.workload_key,
            self.mode,
            self.clock,
            self.shutdown,
        )
        .await
        .map_err(|error| map_store_error("list_leases", error))?;
        let missing = plan_missing_children(parent, physical, leases)?;
        if !missing.is_empty()
            && saved.is_none()
            && lease.is_owned()
            && !self.shutdown.is_cancelled()
        {
            on_missing_without_checkpoint();
        }
        for range in missing {
            if !lease.is_owned() || self.shutdown.is_cancelled() {
                return Ok(());
            }
            let child = Lease::initial(range);
            let candidate = saved
                .map(|checkpoint| scope_child_checkpoint(source, checkpoint, &child.feed_range))
                .transpose()?;
            let payload = child.payload(self.mode, candidate.as_ref())?;
            let key = LeaseStoreRecordKey {
                workload_key: self.workload_key,
                id: &child.id,
            };
            if !lease.is_owned() || self.shutdown.is_cancelled() {
                return Ok(());
            }
            create_or_confirm(
                self.store,
                key,
                self.mode,
                &payload,
                "create_child",
                self.clock,
                self.shutdown,
            )
            .await
            .map_err(|error| map_store_error("create_child", error))?;
        }
        if lease.is_owned() && !self.shutdown.is_cancelled() {
            lease.retire().await?;
        }
        Ok(())
    }
}

fn lookup_timeout() -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
        .with_message("change feed topology lookup timed out")
        .build()
}

fn scope_child_checkpoint(
    source: &dyn ChangeFeedSource,
    parent: &DurableCheckpoint,
    child: &FeedRange,
) -> Result<Checkpoint> {
    let position = parent.position();
    let continuation_token = source
        .scope_continuation_for_child(Some(&position.continuation_token), child)
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| invalid_record("could not scope the parent checkpoint to the child"))?;
    Ok(Checkpoint {
        continuation_token,
        processed_at: position.processed_at,
    })
}

fn plan_missing_children(
    parent: &FeedRange,
    physical: &[FeedRange],
    leases: Vec<Lease>,
) -> Result<Vec<FeedRange>> {
    let mut coverage = Vec::new();
    for lease in leases {
        let range = lease.feed_range;
        if !range.overlaps(parent) || parent.is_subset_of(&range) {
            continue;
        }
        if !range.is_subset_of(parent) {
            return Err(invalid_record("lease crosses the split parent boundary"));
        }
        coverage.push(range);
    }
    // A previously created child may already have split again. Never replace
    // a narrower descendant with an older checkpoint from the parent.
    let missing: Vec<_> = find_uncovered_sub_ranges(parent, &coverage)
        .into_iter()
        .flat_map(|gap| {
            physical.iter().filter_map(move |partition| {
                let min = partition.min_inclusive().max(gap.min_inclusive());
                let max = partition.max_exclusive().min(gap.max_exclusive());
                (min < max).then(|| FeedRange::new(min.clone(), max.clone()))
            })
        })
        .collect::<Result<_>>()?;
    let mut planned: Vec<_> = coverage.iter().chain(&missing).collect();
    planned.sort_unstable_by(|a, b| a.min_inclusive().cmp(b.min_inclusive()));
    validate_exact_coverage(parent, planned.into_iter())?;
    Ok(missing)
}

#[cfg(all(test, feature = "__internal_in_memory_emulator"))]
mod tests {
    use super::FeedRange;
    use crate::change_feed::processor::{
        test_support::{
            config, deferred, range, record, secs, with_test_runtime, Action, Op, Store,
            TestRuntime, Trace, A, TICK,
        },
        ChangeFeedCheckpointPolicy as Policy, DriverProcessorRuntime, LeaseStoreRecord,
    };
    use serde_json::{json, Value};
    use time::{format_description::well_known::Rfc3339, OffsetDateTime};

    const LEFT: &str = "-40";
    const RIGHT: &str = "40-80";

    async fn accept_parent_batch(
        runtime: &TestRuntime,
        store: &Store,
        worker: &DriverProcessorRuntime,
    ) -> Value {
        runtime.settle().await;
        runtime.feed.deliver(A, "C120");
        let batch = worker.next_batch().await.expect("expected orders batch");
        assert_eq!(batch.lease_token, A);
        batch.ack_handle.ack().await;
        runtime.settle().await;
        let parent = store.body(A);
        assert_eq!(
            runtime.trace.calls(Op::Poll, A).last().unwrap().token,
            "C120"
        );
        assert!(parent["processed_at"].is_string());
        runtime.trace.clear();
        parent
    }

    fn verify_child(trace: &Trace, id: &str, parent: &Value) {
        let creates = trace.calls(Op::Create, id);
        assert_eq!(creates.len(), 1);
        let child = &creates[0].body;
        let bounds: FeedRange = range(id);
        assert_eq!(
            child["feed_range"],
            json!({
                "min":bounds.min_inclusive().to_canonical_hex(),
                "max":bounds.max_exclusive().to_canonical_hex(),
            })
        );
        assert_eq!(child.get("owner"), Some(&Value::Null));
        assert_eq!(
            child["continuation_token"],
            format!("{id}:{}", parent["continuation_token"].as_str().unwrap())
        );
        assert_eq!(child["processed_at"], parent["processed_at"]);
    }

    fn verify_retirement(trace: &Trace) {
        let events = trace.events();
        let delete = events
            .iter()
            .position(|e| e.op == Op::Delete && e.id == A)
            .expect("missing parent retirement");
        assert_eq!(
            trace.operations(A),
            [Op::Route, Op::Read, Op::Delete, Op::Commit, Op::Finished]
        );
        assert!(trace.calls(Op::Route, A)[0].body == true);
        assert!(events[delete].token.is_empty());
        assert_eq!(events[delete - 1].op, Op::Read);
        assert_eq!(events[delete - 1].id, A);
        for child in [LEFT, RIGHT] {
            if let Some(create) = events
                .iter()
                .position(|e| e.op == Op::Create && e.id == child)
            {
                assert!(events[create + 1..delete - 1]
                    .iter()
                    .any(|e| e.op == Op::Commit && e.id == child));
            }
        }
    }

    #[test]
    fn eager_children_inherit_confirmed_progress_before_retirement() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(Policy::Eager));
            worker.start().await.expect("start Eager parent");
            let parent = accept_parent_batch(runtime, store, &worker).await;
            assert_eq!(parent["continuation_token"], "C120");

            runtime.feed.split(A);
            runtime.settle().await;

            verify_child(&runtime.trace, LEFT, &parent);
            verify_child(&runtime.trace, RIGHT, &parent);
            verify_retirement(&runtime.trace);
        });
    }
    #[test]
    fn deferred_children_inherit_only_durable_progress_before_retirement() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(deferred(300)));
            worker.start().await.expect("start Deferred parent");
            let parent = accept_parent_batch(runtime, store, &worker).await;
            assert!(worker.status().leases[0].has_dirty_deferred);
            assert_eq!(parent["continuation_token"], "C100");

            runtime.feed.split(A);
            runtime.settle().await;

            verify_child(&runtime.trace, LEFT, &parent);
            verify_child(&runtime.trace, RIGHT, &parent);
            verify_retirement(&runtime.trace);
        });
    }

    #[test]
    fn deferred_restart_confirms_the_missing_child_before_retirement() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker =
                runtime.worker(config(deferred(300)).with_lease_expiration_interval(secs(90)));
            worker.start().await.expect("start Deferred parent");
            let parent = accept_parent_batch(runtime, store, &worker).await;
            assert!(worker.status().leases[0].has_dirty_deferred);
            assert_eq!(parent["continuation_token"], "C100");
            let advanced =
                interrupt_after_left_child_commit(runtime, store, &worker, &parent).await;

            worker.start().await.expect("restart after parent expiry");
            runtime.settle().await;
            assert_eq!(
                runtime.trace.calls(Op::Poll, A)[0].token,
                "C100",
                "pending C120 must not survive restart"
            );
            assert!(runtime.tasks.owns_lease_locally(A));
            assert!(runtime.trace.writes(LEFT).is_empty());
            runtime.trace.clear();
            store.script(Op::Commit, RIGHT, Action::LoseResponse);
            let confirmation = store.hold(Op::Read, RIGHT);
            runtime.feed.split(A);
            runtime.settle().await;

            assert!(runtime.tasks.owns_lease_locally(A));
            assert_eq!(
                runtime.trace.operations(RIGHT),
                [Op::Create, Op::Commit, Op::Read]
            );
            assert_eq!(runtime.trace.operations(A), [Op::Route]);
            assert_eq!(runtime.trace.calls(Op::List, "").len(), 1);
            assert!(runtime.trace.writes(LEFT).is_empty());
            verify_child(&runtime.trace, RIGHT, &parent);

            confirmation.notify_one();
            runtime.settle().await;
            verify_retirement(&runtime.trace);
            assert_eq!(runtime.trace.calls(Op::Create, RIGHT).len(), 1);
            assert!(runtime.trace.writes(LEFT).is_empty());
            assert_eq!(store.stored(LEFT), advanced);
        });
    }

    async fn interrupt_after_left_child_commit(
        runtime: &TestRuntime,
        store: &Store,
        worker: &DriverProcessorRuntime,
        parent: &Value,
    ) -> LeaseStoreRecord {
        // Interrupt after the first commit, before the second create.
        let left_response = store.hold(Op::Commit, LEFT);
        runtime.feed.split(A);
        runtime.settle().await;
        verify_child(&runtime.trace, LEFT, parent);
        assert_eq!(runtime.trace.operations(LEFT), [Op::Create, Op::Commit]);
        assert!(runtime.trace.writes(A).is_empty() && runtime.trace.writes(RIGHT).is_empty());
        worker.stop().await.unwrap();
        left_response.notify_one();
        assert!(runtime.trace.writes(RIGHT).is_empty());
        assert!(
            runtime.trace.writes(A).is_empty(),
            "stop must not release or flush the parent"
        );
        assert_eq!(store.body(A), *parent);
        let heartbeat = parent["last_heartbeat_at"]
            .as_str()
            .expect("parent heartbeat");
        let now = OffsetDateTime::parse(heartbeat, &Rfc3339).unwrap() + secs(90) + TICK;
        let mut advanced = record(LEFT, "e2", Some("worker-b"), Some("C150"));
        let mut child: Value = serde_json::from_slice(&advanced.payload).unwrap();
        child["last_heartbeat_at"] = json!(now.format(&Rfc3339).unwrap());
        advanced.payload = serde_json::to_vec(&child).unwrap();
        store.seed(advanced.clone());
        runtime.tasks.set_discovery_utc(heartbeat, secs(90) + TICK);
        runtime.trace.clear();
        advanced
    }
}
