// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use crate::{
    change_feed::processor::{
        config::{find_cosmos_error_in_chain, StatusRegistry},
        LeaseStoreError,
    },
    error::CosmosStatus,
    models::ChangeFeedStartFrom,
};
use futures::{stream, Stream};
use serde_json::json;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    task::{Poll, Waker},
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use uuid::Uuid;

const CAPACITY: usize = 64;

pub(super) enum SkipRisk {
    AbandonedFirstPage,
    CheckpointReplay,
    SplitWithoutCheckpoint,
}

struct Failure {
    transient: bool,
    status: Option<CosmosStatus>,
    activity_id: Option<Uuid>,
}

impl Failure {
    fn capture(error: &LeaseStoreError) -> Self {
        let cosmos = find_cosmos_error_in_chain(error);
        let activity_id = cosmos
            .and_then(|error| {
                error
                    .diagnostics_ref()
                    .map(|d| d.activity_id())
                    .or_else(|| error.wire_payload()?.headers().activity_id.as_ref())
            })
            .and_then(|id| Uuid::parse_str(id.as_str()).ok());
        Self {
            transient: error.is_transient(),
            status: cosmos.map(|error| error.status()),
            activity_id,
        }
    }
}

enum Event {
    RenewalFailed(Failure),
    CheckpointFailed(Failure),
    Released,
    PotentialSkip(SkipRisk),
}

struct Record {
    lease_token: String,
    occurred_at: OffsetDateTime,
    event: Event,
}

impl Record {
    fn into_details(self) -> Result<(String, String), time::error::Format> {
        let timestamp = self.occurred_at.format(&Rfc3339)?;
        let mut details = json!({"timestamp": timestamp});
        match self.event {
            Event::RenewalFailed(ref failure) | Event::CheckpointFailed(ref failure) => {
                details["event"] = if matches!(self.event, Event::RenewalFailed(_)) {
                    json!("lease_renewal_failed")
                } else {
                    json!("lease_checkpoint_failed")
                };
                details["errorKind"] = if failure.transient {
                    json!("transient")
                } else {
                    json!("permanent")
                };
                if let Some(status) = failure.status {
                    details["statusCode"] = json!(u16::from(status.status_code()));
                    if let Some(substatus) = status.sub_status() {
                        details["subStatusCode"] = json!(substatus.value());
                    }
                }
                if let Some(id) = failure.activity_id {
                    details["activityId"] = json!(id.to_string());
                }
            }
            Event::Released => details["event"] = json!("lease_released"),
            Event::PotentialSkip(reason) => {
                details["event"] = json!("potential_processing_skip");
                details["startFrom"] = json!("now");
                details["reason"] = json!(match reason {
                    SkipRisk::AbandonedFirstPage => "abandoned_first_page",
                    SkipRisk::CheckpointReplay => "checkpoint_replay_without_position",
                    SkipRisk::SplitWithoutCheckpoint => "split_without_checkpoint",
                });
            }
        }
        Ok((self.lease_token, details.to_string()))
    }
}

#[derive(Default)]
struct Pending {
    records: VecDeque<Record>,
    consumer: Option<Waker>,
    closed: bool,
}

pub(super) struct AlertQueue {
    pending: Mutex<Pending>,
    status: StatusRegistry,
}

impl AlertQueue {
    pub fn new(status: StatusRegistry) -> Self {
        #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
        tests::queue_created();
        Self {
            pending: Mutex::default(),
            status,
        }
    }

    pub fn renewal_failed(&self, lease: &str, error: &LeaseStoreError) {
        self.push(lease, Event::RenewalFailed(Failure::capture(error)));
    }

    pub fn checkpoint_failed(&self, lease: &str, error: &LeaseStoreError) {
        self.push(lease, Event::CheckpointFailed(Failure::capture(error)));
    }

    pub fn released(&self, lease: &str) {
        self.push(lease, Event::Released);
    }

    pub fn warn_if_restarting_from_now(
        &self,
        lease: &str,
        start: &ChangeFeedStartFrom,
        reason: SkipRisk,
    ) {
        if matches!(start, ChangeFeedStartFrom::Now) {
            self.push(lease, Event::PotentialSkip(reason));
        }
    }

    fn push(&self, lease: &str, event: Event) {
        #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
        tests::observe_emission(lease, &event);
        let record = Record {
            occurred_at: OffsetDateTime::now_utc(),
            lease_token: lease.to_owned(),
            event,
        };
        let (consumer, dropped) = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if pending.closed {
                return;
            }
            let dropped = pending.records.len() == CAPACITY;
            if dropped {
                pending.records.pop_front();
            }
            pending.records.push_back(record);
            (pending.consumer.take(), dropped)
        };
        if dropped {
            self.status.record_dropped_alert();
        }
        if let Some(waker) = consumer {
            waker.wake();
        }
    }

    pub fn close(&self) {
        let consumer = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.closed = true;
            pending.records.clear();
            pending.consumer.take()
        };
        if let Some(waker) = consumer {
            waker.wake();
        }
    }

    pub fn into_stream(self: Arc<Self>) -> impl Stream<Item = (String, String)> + Send + 'static {
        stream::poll_fn(move |cx| loop {
            let record = {
                let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                match pending.records.pop_front() {
                    Some(record) => record,
                    None if pending.closed => return Poll::Ready(None),
                    None => {
                        pending.consumer = Some(cx.waker().clone());
                        return Poll::Pending;
                    }
                }
            };
            // Formatting and JSON allocation belong to the single consumer, outside the lock.
            match record.into_details() {
                Ok(details) => return Poll::Ready(Some(details)),
                Err(_) => tracing::error!(target: "azure_data_cosmos::change_feed",
                    event = "cfp.alert_format_failed", "invalid alert timestamp"),
            }
        })
    }
}

#[cfg(all(test, feature = "__internal_in_memory_emulator"))]
mod tests {
    use super::{ChangeFeedStartFrom, Event, LeaseStoreError, SkipRisk};
    use crate::change_feed::processor::{
        test_support::{config, deferred, record, secs, with_test_runtime, Action, Alerts, Op, A},
        ChangeFeedCheckpointPolicy, ProcessorState,
    };
    use std::{cell::RefCell, pin::pin};

    #[derive(Default)]
    struct Emissions {
        queues: usize,
        events: Vec<(String, &'static str)>,
    }

    // Observe before the run discards its queue. A closed receiver alone cannot
    // distinguish suppression at the source from cancellation of delivery.
    thread_local! {
        static PROBE: RefCell<Option<Emissions>> = const { RefCell::new(None) };
    }
    pub(super) fn queue_created() {
        PROBE.with_borrow_mut(|p| {
            if let Some(p) = p {
                p.queues += 1;
            }
        });
    }
    pub(super) fn observe_emission(lease: &str, event: &Event) {
        PROBE.with_borrow_mut(|p| {
            if let Some(p) = p {
                let kind = match event {
                    Event::RenewalFailed(_) => "renewal",
                    Event::CheckpointFailed(_) => "checkpoint",
                    Event::Released => "release",
                    Event::PotentialSkip(SkipRisk::AbandonedFirstPage) => "abandon",
                    Event::PotentialSkip(SkipRisk::CheckpointReplay) => "replay",
                    Event::PotentialSkip(SkipRisk::SplitWithoutCheckpoint) => "split",
                };
                p.events.push((lease.into(), kind));
            }
        });
    }
    struct Probe;
    impl Probe {
        fn begin() -> Self {
            PROBE.set(Some(Emissions::default()));
            Self
        }
        fn events(&self) -> Vec<(String, &'static str)> {
            PROBE.with_borrow(|p| p.as_ref().unwrap().events.clone())
        }
        fn no_failures(&self) {
            assert!(
                self.events()
                    .iter()
                    .all(|(_, event)| !matches!(*event, "renewal" | "checkpoint")),
                "{:?}",
                self.events()
            );
        }
    }
    impl Drop for Probe {
        fn drop(&mut self) {
            PROBE.set(None);
        }
    }

    #[test]
    fn disabled_run_allocates_no_queue() {
        with_test_runtime(async |runtime, store| {
            let probe = Probe::begin();
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(ChangeFeedCheckpointPolicy::Eager));
            worker.start().await.expect("start billing worker");
            runtime.settle().await;
            store.script(
                Op::Replace,
                A,
                Action::Fail(LeaseStoreError::permanent("rejected").with_write_not_applied()),
            );
            runtime.feed.deliver(A, "C120");
            let batch = worker.next_batch().await.expect("expected orders batch");
            assert_eq!(batch.lease_token, A);
            batch.ack_handle.ack().await;
            runtime.settle().await;
            assert_eq!(runtime.trace.writes(A).len(), 2);
            assert!(probe.events().is_empty());
            PROBE.with_borrow(|p| assert_eq!(p.as_ref().unwrap().queues, 0));
        });
    }

    #[test]
    fn recovered_transport_and_conflict_attempts_are_not_failures() {
        // Renewal while the handler still holds the batch.
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(ChangeFeedCheckpointPolicy::Eager));
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            runtime.feed.deliver(A, "C120");
            let batch = worker.next_batch().await.expect("expected orders batch");
            assert_eq!(batch.lease_token, A);
            runtime.trace.clear();
            store.script(
                Op::Replace,
                A,
                Action::Fail(
                    LeaseStoreError::transient("retry")
                        .with_write_not_applied()
                        .with_retry_after(secs(0)),
                ),
            );
            store.script(Op::Replace, A, Action::Conflict);
            runtime.advance(secs(10)).await;
            assert_eq!(runtime.trace.calls(Op::Read, A).len(), 2);
            assert_eq!(runtime.trace.writes(A).len(), 3);
            assert_eq!(store.stored(A).concurrency_token, "e3");
            assert!(alerts.ready().is_empty());
        });

        // Checkpoint on acknowledgement.
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(ChangeFeedCheckpointPolicy::Eager));
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            runtime.feed.deliver(A, "C120");
            let batch = worker.next_batch().await.expect("expected orders batch");
            assert_eq!(batch.lease_token, A);
            runtime.trace.clear();
            store.script(
                Op::Replace,
                A,
                Action::Fail(
                    LeaseStoreError::transient("retry")
                        .with_write_not_applied()
                        .with_retry_after(secs(0)),
                ),
            );
            store.script(Op::Replace, A, Action::Conflict);
            batch.ack_handle.ack().await;
            runtime.settle().await;
            assert_eq!(runtime.trace.calls(Op::Read, A).len(), 2);
            assert_eq!(runtime.trace.writes(A).len(), 3);
            assert_eq!(store.stored(A).concurrency_token, "e3");
            assert!(alerts.ready().is_empty());
        });
    }

    #[test]
    fn confirmed_loss_is_neither_failure_nor_release() {
        // Renewal while the handler still holds the batch.
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(ChangeFeedCheckpointPolicy::Eager));
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            runtime.feed.deliver(A, "C120");
            let batch = worker.next_batch().await.expect("expected orders batch");
            assert_eq!(batch.lease_token, A);
            store.seed(record(A, "e2", Some("peer"), Some("C100")));
            runtime.advance(secs(10)).await;
            assert!(!runtime.tasks.owns_lease_locally(A));
            assert!(alerts.ready().is_empty());
        });

        // Checkpoint on acknowledgement.
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(ChangeFeedCheckpointPolicy::Eager));
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            runtime.feed.deliver(A, "C120");
            let batch = worker.next_batch().await.expect("expected orders batch");
            assert_eq!(batch.lease_token, A);
            store.seed(record(A, "e2", Some("peer"), Some("C100")));
            batch.ack_handle.ack().await;
            runtime.settle().await;
            assert!(!runtime.tasks.owns_lease_locally(A));
            assert!(alerts.ready().is_empty());
        });
    }

    #[test]
    fn shutdown_cancelling_dispatched_writes_does_not_report_failure() {
        // Renewal while the handler still holds the batch.
        with_test_runtime(async |runtime, store| {
            let probe = Probe::begin();
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(ChangeFeedCheckpointPolicy::Eager));
            let _alerts = Alerts::start_worker(runtime, &worker).await;
            runtime.feed.deliver(A, "C120");
            let batch = worker.next_batch().await.expect("expected orders batch");
            assert_eq!(batch.lease_token, A);
            runtime.trace.clear();
            let _gate = store.hold(Op::Replace, A);
            runtime.advance(secs(10)).await;
            assert_eq!(runtime.trace.operations(A), [Op::Read, Op::Replace]);
            worker.stop().await.unwrap();
            assert_eq!(worker.status().state, ProcessorState::Stopped);
            probe.no_failures();
        });

        // Checkpoint on acknowledgement.
        with_test_runtime(async |runtime, store| {
            let probe = Probe::begin();
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(ChangeFeedCheckpointPolicy::Eager));
            let _alerts = Alerts::start_worker(runtime, &worker).await;
            runtime.feed.deliver(A, "C120");
            let batch = worker.next_batch().await.expect("expected orders batch");
            assert_eq!(batch.lease_token, A);
            runtime.trace.clear();
            let _gate = store.hold(Op::Replace, A);
            let mut ack = pin!(batch.ack_handle.ack());
            assert!(futures::poll!(&mut ack).is_pending());
            runtime.settle().await;
            assert_eq!(runtime.trace.operations(A), [Op::Read, Op::Replace]);
            worker.stop().await.unwrap();
            assert_eq!(worker.status().state, ProcessorState::Stopped);
            probe.no_failures();
        });
    }

    #[test]
    fn bootstrap_lock_renewal_is_not_a_processing_lease_failure() {
        with_test_runtime(async |runtime, store| {
            let probe = Probe::begin();
            store.remove(".info");
            let _gate = store.hold(Op::Create, "-FF");
            store.script(Op::Replace, ".lock", Action::LoseResponse);
            let worker = runtime.worker(config(ChangeFeedCheckpointPolicy::Eager));
            let mut start = pin!(worker.start_with_alerts());
            assert!(futures::poll!(&mut start).is_pending());
            runtime.settle().await;
            assert_eq!(runtime.trace.calls(Op::Create, "-FF").len(), 1);
            runtime.advance(secs(15)).await;
            assert!(start.await.is_err());
            assert_eq!(runtime.trace.times(Op::Replace, ".lock"), [secs(15)]);
            probe.no_failures();
        });
    }

    #[test]
    fn only_confirmed_release_emits_an_alert() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(ChangeFeedCheckpointPolicy::Eager));
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            runtime.trace.clear();
            runtime.tasks.cancel_lease(A);
            runtime.settle().await;
            assert_eq!(runtime.trace.writes(A).len(), 1);
            assert!(store.body(A)["owner"].is_null());
            let events = alerts.ready();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].0, A);
            assert_eq!(events[0].1["event"], "lease_released");
            assert!(events[0].1.get("reason").is_none());
        });
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(ChangeFeedCheckpointPolicy::Eager));
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            runtime.trace.clear();
            store.script(
                Op::Replace,
                A,
                Action::Fail(
                    LeaseStoreError::permanent("release rejected").with_write_not_applied(),
                ),
            );
            runtime.tasks.cancel_lease(A);
            runtime.settle().await;
            assert_eq!(runtime.trace.writes(A).len(), 1);
            assert!(!store.body(A)["owner"].is_null());
            assert!(alerts.ready().is_empty(), "rejection is not a release");
        });
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let worker = runtime.worker(config(ChangeFeedCheckpointPolicy::Eager));
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            runtime.trace.clear();
            store.script(Op::Commit, A, Action::LoseResponse);
            runtime.tasks.cancel_lease(A);
            runtime.settle().await;
            assert_eq!(runtime.trace.writes(A).len(), 1);
            assert!(store.body(A)["owner"].is_null());
            assert!(
                alerts.ready().is_empty(),
                "an unconfirmed commit is not a confirmed release"
            );
        });
    }

    #[test]
    fn abandoned_first_page_warns_only_without_a_repeatable_position() {
        with_test_runtime(async |runtime, store| {
            store.seed_without_checkpoint(A);
            let worker = runtime.worker(
                config(ChangeFeedCheckpointPolicy::Eager).with_start_from(ChangeFeedStartFrom::Now),
            );
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            assert!(alerts.ready().is_empty(), "ordinary startup");
            runtime.feed.deliver(A, "C120");
            let batch = worker.next_batch().await.expect("first nonempty page");
            assert_eq!(batch.lease_token, A);
            batch.ack_handle.abandon();
            runtime.settle().await;
            let events = alerts.ready();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].0, A);
            assert_eq!(events[0].1["event"], "potential_processing_skip");
            assert_eq!(events[0].1["startFrom"], "now");
            assert_eq!(events[0].1["reason"], "abandoned_first_page");
        });
        for (start, saved) in [
            (ChangeFeedStartFrom::Now, Some("C100")),
            (ChangeFeedStartFrom::Beginning, None),
            (
                ChangeFeedStartFrom::PointInTime(time::OffsetDateTime::UNIX_EPOCH),
                None,
            ),
        ] {
            with_test_runtime(async |runtime, store| {
                store.seed(record(A, "e0", None, saved));
                let worker = runtime
                    .worker(config(ChangeFeedCheckpointPolicy::Eager).with_start_from(start));
                let mut alerts = Alerts::start_worker(runtime, &worker).await;
                assert!(alerts.ready().is_empty(), "ordinary startup");
                runtime.feed.deliver(A, "C120");
                let batch = worker.next_batch().await.expect("first nonempty page");
                assert_eq!(batch.lease_token, A);
                batch.ack_handle.abandon();
                runtime.settle().await;
                let events = alerts.ready();
                assert!(
                    events.is_empty(),
                    "repeatable start must not warn: {events:?}"
                );
            });
        }
    }

    #[test]
    fn first_checkpoint_replay_warns_only_when_now_would_be_resolved_again() {
        with_test_runtime(async |runtime, store| {
            store.seed_without_checkpoint(A);
            let worker =
                runtime.worker(config(deferred(1)).with_start_from(ChangeFeedStartFrom::Now));
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            store.script(
                Op::Replace,
                A,
                Action::Fail(LeaseStoreError::permanent("rejected").with_write_not_applied()),
            );
            runtime.feed.deliver(A, "C120");
            let batch = worker.next_batch().await.expect("expected orders batch");
            assert_eq!(batch.lease_token, A);
            // No prior checkpoint: the first save is due even before the interval.
            batch.ack_handle.ack().await;
            runtime.settle().await;
            let events = alerts.ready();
            assert_eq!(events.len(), 2);
            assert!(events.iter().all(|(id, _)| id == A));
            assert_eq!(events[0].1["event"], "lease_checkpoint_failed");
            assert_eq!(events[1].1["event"], "potential_processing_skip");
            assert_eq!(events[1].1["reason"], "checkpoint_replay_without_position");
            assert_eq!(events[1].1["startFrom"], "now");
        });
        for (start, checkpoint) in [
            (ChangeFeedStartFrom::Now, Some("C100")),
            (ChangeFeedStartFrom::Beginning, None),
        ] {
            with_test_runtime(async |runtime, store| {
                store.seed(record(A, "e0", None, checkpoint));
                let worker = runtime.worker(config(deferred(1)).with_start_from(start));
                let mut alerts = Alerts::start_worker(runtime, &worker).await;
                store.script(
                    Op::Replace,
                    A,
                    Action::Fail(LeaseStoreError::permanent("rejected").with_write_not_applied()),
                );
                runtime.feed.deliver(A, "C120");
                let batch = worker.next_batch().await.expect("expected orders batch");
                assert_eq!(batch.lease_token, A);
                runtime.advance(secs(1)).await;
                batch.ack_handle.ack().await;
                runtime.settle().await;
                let events = alerts.ready();
                assert_eq!(
                    events.len(),
                    1,
                    "a usable position must not warn: {events:?}"
                );
                assert_eq!(events[0].0, A);
                assert_eq!(events[0].1["event"], "lease_checkpoint_failed");
            });
        }
    }

    #[test]
    fn an_item_lsn_gap_is_not_a_skip_signal() {
        with_test_runtime(async |runtime, store| {
            store.seed_without_checkpoint(A);
            let worker = runtime.worker(config(ChangeFeedCheckpointPolicy::Eager));
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            runtime.feed.deliver_lsn_gap(A);
            let batch = worker.next_batch().await.unwrap();
            assert_eq!(batch.items.len(), 2);
            batch.ack_handle.ack().await;
            runtime.settle().await;
            assert_eq!(store.body(A)["continuation_token"], "C25");
            assert!(alerts.ready().is_empty());
        });
    }

    #[test]
    fn split_warns_on_the_parent_only_for_missing_coverage_without_a_position() {
        with_test_runtime(async |runtime, store| {
            store.seed_without_checkpoint(A);
            let worker = runtime.worker(
                config(ChangeFeedCheckpointPolicy::Eager).with_start_from(ChangeFeedStartFrom::Now),
            );
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            runtime.feed.split(A);
            runtime.settle().await;
            assert_eq!(runtime.trace.calls(Op::Delete, A).len(), 1);
            let events = alerts.ready();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].0, A);
            assert_eq!(events[0].1["event"], "potential_processing_skip");
            assert_eq!(events[0].1["reason"], "split_without_checkpoint");
            assert_eq!(events[0].1["startFrom"], "now");
        });
        with_test_runtime(async |runtime, store| {
            store.seed_without_checkpoint(A);
            let worker = runtime.worker(
                config(ChangeFeedCheckpointPolicy::Eager).with_start_from(ChangeFeedStartFrom::Now),
            );
            let mut alerts = Alerts::start_worker(runtime, &worker).await;
            for child in ["-40", "40-80"] {
                store.seed_unowned(child, "C100");
            }
            runtime.feed.split(A);
            runtime.settle().await;
            assert_eq!(runtime.trace.calls(Op::Delete, A).len(), 1);
            let events = alerts.ready();
            assert!(events.is_empty(), "both children already exist: {events:?}");
        });
        for (start, checkpoint) in [
            (ChangeFeedStartFrom::Now, Some("C100")),
            (ChangeFeedStartFrom::Beginning, None),
        ] {
            with_test_runtime(async |runtime, store| {
                store.seed(record(A, "e0", None, checkpoint));
                let worker = runtime
                    .worker(config(ChangeFeedCheckpointPolicy::Eager).with_start_from(start));
                let mut alerts = Alerts::start_worker(runtime, &worker).await;
                runtime.feed.split(A);
                runtime.settle().await;
                assert_eq!(runtime.trace.calls(Op::Delete, A).len(), 1);
                let events = alerts.ready();
                assert!(
                    events.is_empty(),
                    "repeatable split must not warn: {events:?}"
                );
            });
        }
    }
}
