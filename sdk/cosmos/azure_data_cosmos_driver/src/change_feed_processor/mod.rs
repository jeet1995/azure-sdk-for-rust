// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Core driver primitives for the Cosmos DB Change Feed Processor.

mod alerts;
mod batch_delivery;
mod change_feed_source;
mod config;
mod cosmos_lease_store;
mod lease_actor;
mod lease_persistence;
mod lease_store;
mod lease_store_records;
mod lease_supervisor;
mod partition_processor;
mod topology_recovery;
mod workload_bootstrap;
mod workload_monitor;

use std::any::Any;

pub use batch_delivery::{BatchAckHandle, ReadyBatch};
pub use change_feed_source::{ChangeFeedPage, ChangeFeedSource};
pub use config::{
    ChangeFeedCheckpointPolicy, ChangeFeedProcessorConfig, LeaseActivity, LeaseFailureSummary,
    LeaseStatusSnapshot, LeaseStoreKind, ProcessorConfigSummary, ProcessorState,
    ProcessorStatusSnapshot, DEFAULT_DEFERRED_CHECKPOINT_INTERVAL, DEFAULT_FEED_POLL_DELAY,
    DEFAULT_LEASE_EXPIRATION_INTERVAL, DEFAULT_LEASE_RENEW_INTERVAL, DEFAULT_MAX_ITEM_COUNT,
    DEFAULT_POLLER_COUNT, MIN_LEASE_RENEW_INTERVAL,
};
pub use cosmos_lease_store::{CosmosDbLeaseStore, LeaseDiagnosticsObserver};
pub use lease_store::{
    ChangeFeedLeaseStore, CreateOutcome, DeleteCondition, LeaseStoreContext, LeaseStoreError,
    LeaseStoreListPage, LeaseStoreRecord, LeaseStoreRecordKey, ReplaceOutcome,
};
pub use lease_store_records::ChangeFeedProcessorMode;
pub use lease_supervisor::DriverProcessorRuntime;
pub use workload_monitor::{
    DriverLagEstimate, DriverLeaseState, DriverPartitionLag, DriverProcessorMonitor,
};

fn panic_payload_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_owned()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

#[cfg(all(test, feature = "__internal_in_memory_emulator"))]
mod test_support {
    use super::{
        change_feed_source::synthetic_split_error, lease_store::CancellationSource,
        lease_store_records::canonical_lease_id, ChangeFeedCheckpointPolicy, ChangeFeedLeaseStore,
        ChangeFeedPage, ChangeFeedProcessorConfig, ChangeFeedProcessorMode, ChangeFeedSource,
        CreateOutcome, DeleteCondition, DriverProcessorRuntime, LeaseStoreContext, LeaseStoreError,
        LeaseStoreListPage, LeaseStoreRecord, LeaseStoreRecordKey, ReplaceOutcome,
    };
    use crate::{
        clock::Clock,
        diagnostics::DiagnosticsContextBuilder,
        driver::CosmosDriver,
        in_memory_emulator::{
            ContainerConfig, InMemoryEmulatorHttpClient, VirtualAccountConfig, VirtualRegion,
        },
        models::{
            AccountReference, ActivityId, ChangeFeedStartFrom, ContainerReference, FeedRange,
            MaxItemCountHint,
        },
        options::{DriverOptions, OperationOptions},
    };
    use async_lock::Semaphore;
    use async_trait::async_trait;
    use azure_core::http::StatusCode;
    use bytes::Bytes;
    use futures::{channel::oneshot, stream::BoxStream, FutureExt, Stream, StreamExt};
    use serde_json::{json, Value};
    use std::{
        cell::RefCell,
        collections::{BTreeMap, HashMap, VecDeque},
        fmt,
        panic::{resume_unwind, AssertUnwindSafe},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex, Weak,
        },
        time::{Duration, Instant},
    };
    use time::{format_description::well_known::Rfc3339, OffsetDateTime};
    use tokio::{runtime::Builder, sync::Notify, time::timeout};
    use tracing::{
        field::{Field, Visit},
        Subscriber,
    };
    use tracing_subscriber::{
        layer::{Context, SubscriberExt},
        Layer,
    };
    use url::Url;

    pub const MODE: ChangeFeedProcessorMode = ChangeFeedProcessorMode::LatestVersion;
    pub const A: &str = "-80";
    pub const B: &str = "80-FF";
    pub const WAIT: Duration = Duration::from_secs(10);
    pub const fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }
    pub const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }
    pub const TICK: Duration = Duration::from_nanos(1);

    #[derive(Clone)]
    pub struct LeaseDiagnostic {
        event: &'static str,
        phase: Option<&'static str>,
        lease: &'static str,
        seen: Arc<AtomicBool>,
        reported: Arc<Notify>,
    }

    impl LeaseDiagnostic {
        pub fn loss(lease: &'static str) -> Self {
            Self {
                event: "cfp.lease_lost",
                phase: None,
                lease,
                seen: Arc::default(),
                reported: Arc::default(),
            }
        }

        pub fn failure(lease: &'static str, phase: &'static str) -> Self {
            Self {
                event: "cfp.failure",
                phase: Some(phase),
                lease,
                seen: Arc::default(),
                reported: Arc::default(),
            }
        }

        pub fn subscriber(&self) -> impl Subscriber + Send + Sync + 'static + use<> {
            tracing_subscriber::registry().with(self.clone())
        }

        pub async fn wait(&self) {
            timeout(WAIT, self.reported.notified())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "missing {} for {}: {:?}",
                        self.event, self.lease, self.phase
                    )
                });
        }

        pub fn assert_reported(&self) {
            assert!(
                self.seen.load(Ordering::Acquire),
                "missing {} diagnostic for {} (phase {:?})",
                self.event,
                self.lease,
                self.phase
            );
        }
    }

    impl<S: Subscriber> Layer<S> for LeaseDiagnostic {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            if event.metadata().target() != "azure_data_cosmos::change_feed" {
                return;
            }
            struct Fields<'a> {
                expected: &'a LeaseDiagnostic,
                event: bool,
                phase: bool,
                lease: bool,
            }
            impl Visit for Fields<'_> {
                fn record_str(&mut self, field: &Field, value: &str) {
                    match field.name() {
                        "event" => self.event = value == self.expected.event,
                        "phase" => {
                            self.phase = self.expected.phase.is_none_or(|phase| value == phase)
                        }
                        "lease_token" => self.lease = value == self.expected.lease,
                        _ => {}
                    }
                }

                fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
                    if field.name() == "lease_token" {
                        self.lease = format!("{value:?}") == self.expected.lease;
                    }
                }
            }
            let mut fields = Fields {
                expected: self,
                event: false,
                phase: self.phase.is_none(),
                lease: false,
            };
            event.record(&mut fields);
            if fields.event && fields.phase && fields.lease {
                self.seen.store(true, Ordering::Release);
                self.reported.notify_one();
            }
        }
    }

    pub fn config(policy: ChangeFeedCheckpointPolicy) -> ChangeFeedProcessorConfig {
        ChangeFeedProcessorConfig::new("billing", "worker-a", MODE)
            .with_checkpoint_policy(policy)
            .with_lease_acquire_interval(secs(120))
    }

    pub fn deferred(seconds: u64) -> ChangeFeedCheckpointPolicy {
        ChangeFeedCheckpointPolicy::Deferred {
            max_interval: secs(seconds),
        }
    }

    pub fn range(id: &str) -> FeedRange {
        let (min, max) = id.split_once('-').unwrap();
        FeedRange::new(min.try_into().unwrap(), max.try_into().unwrap()).unwrap()
    }

    pub fn record(
        id: &str,
        version: &str,
        owner: Option<&str>,
        position: Option<&str>,
    ) -> LeaseStoreRecord {
        let (min, max) = id.split_once('-').unwrap();
        let body = json!({
            "feed_mode":"latest_version","feed_range":{"min":min,"max":max},
            "owner":owner,"last_heartbeat_at":owner.map(|_| "2026-01-01T00:00:00Z"),
            "continuation_token":position,"processed_at":position.map(|_| "2026-01-01T00:01:40Z"),
        });
        LeaseStoreRecord::new(id, version, serde_json::to_vec(&body).unwrap())
    }

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub enum Op {
        Validate,
        List,
        Read,
        Create,
        Replace,
        Delete,
        Commit,
        Poll,
        Route,
        Queue,
        Started,
        Finished,
        ScanDone,
        LateClaimConfirmed,
        LateClaimLost,
        Rejected,
    }

    #[derive(Clone, Debug)]
    pub struct Event {
        pub op: Op,
        pub id: String,
        pub at: Duration,
        pub token: String,
        pub body: Value,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ClaimResponse {
        Confirmed,
        Lost,
    }

    pub enum Action {
        Pass,
        Hold(Arc<Notify>),
        HoldClaim(Arc<Notify>, ClaimResponse),
        RejectAfter(Arc<Notify>),
        Fail(LeaseStoreError),
        LoseResponse,
        Conflict,
        ConflictWith(Option<LeaseStoreRecord>),
    }

    enum Page {
        Orders(String),
        LsnGap,
        Split,
        Empty(String),
    }

    #[derive(Default)]
    struct StoreState {
        records: BTreeMap<String, LeaseStoreRecord>,
        actions: HashMap<(Op, String), VecDeque<Action>>,
        gates: Vec<Arc<Notify>>,
    }

    pub struct Store {
        state: Mutex<StoreState>,
        trace: Arc<Trace>,
    }

    pub struct Feed {
        reads: Mutex<HashMap<String, oneshot::Sender<Page>>>,
        trace: Arc<Trace>,
    }

    // Interleave provider attempts, commits and task observations on one clock.
    pub struct Trace {
        events: Mutex<Vec<Event>>,
        pub clock: Clock,
        origin: Instant,
    }

    impl Trace {
        pub fn now(&self) -> Duration {
            self.clock.now() - self.origin
        }
        fn record(&self, op: Op, id: &str, token: &str, body: Value) {
            self.events.lock().unwrap().push(Event {
                op,
                id: id.into(),
                at: self.now(),
                token: token.into(),
                body,
            });
        }
        pub fn mark(&self, op: Op, id: &str) {
            self.record(op, id, "", Value::Null);
        }
        pub fn clear(&self) {
            self.events.lock().unwrap().clear();
        }
        pub fn events(&self) -> Vec<Event> {
            self.events.lock().unwrap().clone()
        }
        pub fn calls(&self, op: Op, id: &str) -> Vec<Event> {
            self.events()
                .into_iter()
                .filter(|e| e.op == op && e.id == id)
                .collect()
        }
        pub fn times(&self, op: Op, id: &str) -> Vec<Duration> {
            self.calls(op, id).into_iter().map(|e| e.at).collect()
        }
        pub fn operations(&self, id: &str) -> Vec<Op> {
            self.events()
                .into_iter()
                .filter(|e| e.id == id)
                .map(|e| e.op)
                .collect()
        }
        pub fn writes(&self, id: &str) -> Vec<Event> {
            self.events()
                .into_iter()
                .filter(|e| e.id == id && matches!(e.op, Op::Replace | Op::Create | Op::Delete))
                .collect()
        }
    }

    #[derive(Default)]
    struct ActorState {
        actors: HashMap<String, CancellationSource>,
        ownership: HashMap<String, Arc<AtomicBool>>,
        pool: Option<Arc<Semaphore>>,
        panic_on_renew: Option<String>,
        utc: Option<OffsetDateTime>,
    }

    pub struct LocalTasks {
        state: Mutex<ActorState>,
        trace: Arc<Trace>,
    }

    // Only the current-thread test executor installs the per-run observation hooks.
    thread_local! {
        static ACTIVE: RefCell<Weak<LocalTasks>> = const { RefCell::new(Weak::new()) };
    }

    pub fn observe(f: impl FnOnce(&LocalTasks)) {
        if let Some(tasks) = ACTIVE.with_borrow(Weak::upgrade) {
            f(&tasks);
        }
    }

    pub fn discovery_time(real: OffsetDateTime) -> OffsetDateTime {
        ACTIVE
            .with_borrow(Weak::upgrade)
            .and_then(|s| s.state.lock().unwrap().utc)
            .unwrap_or(real)
    }

    impl LocalTasks {
        pub fn mark(&self, op: Op, id: &str) {
            self.trace.mark(op, id);
        }
        pub fn set_discovery_utc(&self, heartbeat: &str, elapsed: Duration) {
            self.state.lock().unwrap().utc =
                Some(OffsetDateTime::parse(heartbeat, &Rfc3339).unwrap() + elapsed);
        }
        pub fn registered(&self, id: &str, cancel: &CancellationSource) {
            self.state
                .lock()
                .unwrap()
                .actors
                .insert(id.into(), cancel.clone());
            self.mark(Op::Started, id);
        }
        pub fn published(&self, id: &str, flag: &Arc<AtomicBool>, pool: &Arc<Semaphore>) {
            let mut s = self.state.lock().unwrap();
            s.ownership.insert(id.into(), Arc::clone(flag));
            s.pool = Some(Arc::clone(pool));
        }
        pub fn cancel_lease(&self, id: &str) {
            let cancel = self.state.lock().unwrap().actors[id].clone();
            cancel.cancel();
        }
        pub fn owns_lease_locally(&self, id: &str) -> bool {
            self.state.lock().unwrap().ownership[id].load(Ordering::Acquire)
        }
        pub fn poll_permit_available(&self) -> bool {
            self.state
                .lock()
                .unwrap()
                .pool
                .as_ref()
                .unwrap()
                .try_acquire()
                .is_some()
        }
        pub fn panic_on_renewal(&self, id: &str) {
            self.state.lock().unwrap().panic_on_renew = Some(id.into());
        }
        pub fn before_renewal(&self, id: &str) {
            let mut state = self.state.lock().unwrap();
            if state.panic_on_renew.as_deref() == Some(id) {
                state.panic_on_renew = None;
                drop(state);
                panic!("injected lease actor renewal panic");
            }
        }
    }

    impl Store {
        pub fn seed(&self, record: LeaseStoreRecord) {
            self.state
                .lock()
                .unwrap()
                .records
                .insert(record.id.clone(), record);
        }
        pub fn seed_unowned(&self, id: &str, position: &str) {
            self.seed(record(id, "e0", None, Some(position)));
        }

        pub fn seed_without_checkpoint(&self, id: &str) {
            self.seed(record(id, "e0", None, None));
        }
        pub fn remove(&self, id: &str) {
            self.state.lock().unwrap().records.remove(id);
        }
        pub fn stored(&self, id: &str) -> LeaseStoreRecord {
            self.state.lock().unwrap().records[id].clone()
        }
        pub fn body(&self, id: &str) -> Value {
            serde_json::from_slice(&self.stored(id).payload).unwrap()
        }
        pub fn script(&self, op: Op, id: &str, action: Action) {
            self.state
                .lock()
                .unwrap()
                .actions
                .entry((op, id.into()))
                .or_default()
                .push_back(action);
        }
        pub fn hold(&self, op: Op, id: &str) -> Arc<Notify> {
            let gate = Arc::new(Notify::new());
            self.state.lock().unwrap().gates.push(gate.clone());
            self.script(op, id, Action::Hold(gate.clone()));
            gate
        }
        pub fn hold_rejection(&self, id: &str) -> Arc<Notify> {
            let gate = Arc::new(Notify::new());
            self.state.lock().unwrap().gates.push(gate.clone());
            self.script(Op::Replace, id, Action::RejectAfter(gate.clone()));
            gate
        }
        pub fn hold_claim(&self, id: &str, response: ClaimResponse) -> Arc<Notify> {
            let gate = Arc::new(Notify::new());
            self.state.lock().unwrap().gates.push(gate.clone());
            self.script(Op::Commit, id, Action::HoldClaim(gate.clone(), response));
            gate
        }
        fn action(&self, op: Op, id: &str) -> Option<Action> {
            self.state
                .lock()
                .unwrap()
                .actions
                .get_mut(&(op, id.into()))
                .and_then(VecDeque::pop_front)
        }
        async fn respond(&self, op: Op, id: &str) -> Result<(), LeaseStoreError> {
            match self.action(op, id) {
                None | Some(Action::Pass) => Ok(()),
                Some(Action::Hold(gate)) => {
                    gate.notified().await;
                    Ok(())
                }
                Some(Action::HoldClaim(gate, response)) => {
                    gate.notified().await;
                    match response {
                        ClaimResponse::Confirmed => {
                            self.trace.mark(Op::LateClaimConfirmed, id);
                            Ok(())
                        }
                        ClaimResponse::Lost => {
                            self.trace.mark(Op::LateClaimLost, id);
                            Err(LeaseStoreError::transient("response lost"))
                        }
                    }
                }
                Some(Action::Fail(error)) => Err(error),
                Some(Action::LoseResponse) => Err(LeaseStoreError::transient("response lost")),
                Some(Action::Conflict | Action::ConflictWith(_) | Action::RejectAfter(_)) => {
                    unreachable!("conflict only on conditional writes")
                }
            }
        }
    }

    impl Feed {
        fn page(&self, id: &str, page: Page) {
            let tx = self
                .reads
                .lock()
                .unwrap()
                .remove(id)
                .unwrap_or_else(|| panic!("no poll for {id}"));
            assert!(tx.send(page).is_ok(), "poll for {id} already cancelled");
        }
        pub fn split(&self, id: &str) {
            self.page(id, Page::Split);
        }
        pub fn deliver_lsn_gap(&self, id: &str) {
            self.page(id, Page::LsnGap);
        }
        pub fn empty(&self, id: &str, position: &str) {
            self.page(id, Page::Empty(position.into()));
        }
        pub fn deliver(&self, id: &str, position: &str) {
            self.page(id, Page::Orders(position.into()));
        }
    }

    pub struct Alerts(BoxStream<'static, (String, String)>);

    impl Alerts {
        pub async fn start_worker(runtime: &TestRuntime, worker: &DriverProcessorRuntime) -> Self {
            let (_, stream) = worker
                .start_with_alerts()
                .await
                .expect("start billing worker");
            runtime.settle().await;
            Self::new(stream)
        }

        pub fn new(stream: impl Stream<Item = (String, String)> + Send + 'static) -> Self {
            Self(stream.boxed())
        }

        pub fn ready(&mut self) -> Vec<(String, Value)> {
            // The logical operation has settled. Inspect only ready records.
            let mut records = Vec::new();
            while let Some(Some((token, details))) = self.0.next().now_or_never() {
                let details: Value = serde_json::from_str(&details).unwrap();
                records.push((token, details));
            }
            records
        }
        pub fn assert_one(&mut self, lease: &str, event: &str) {
            let count = self
                .ready()
                .iter()
                .filter(|(token, details)| token == lease && details["event"] == event)
                .count();
            assert_eq!(count, 1, "expected one {event} alert for {lease}");
        }
    }

    type Idle = Arc<Mutex<Option<oneshot::Sender<()>>>>;
    pub struct TestRuntime {
        pub store: Arc<Store>,
        pub feed: Arc<Feed>,
        pub tasks: Arc<LocalTasks>,
        pub trace: Arc<Trace>,
        pub driver: Arc<CosmosDriver>,
        pub orders: ContainerReference,
        pub emulator: Arc<InMemoryEmulatorHttpClient>,
        runtimes: RefCell<Vec<Arc<DriverProcessorRuntime>>>,
        idle: Idle,
    }

    impl TestRuntime {
        async fn new(idle: Idle) -> Self {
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
            let clock = Clock::new_test();
            let trace = Arc::new(Trace {
                events: Mutex::default(),
                origin: clock.now(),
                clock,
            });
            let store = Arc::new(Store {
                state: Mutex::default(),
                trace: trace.clone(),
            });
            let tasks = Arc::new(LocalTasks {
                state: Mutex::default(),
                trace: trace.clone(),
            });
            let feed = Arc::new(Feed {
                reads: Mutex::default(),
                trace: trace.clone(),
            });
            store.seed(LeaseStoreRecord::new(
                ".info",
                "marker",
                br#"{"feed_mode":"latest_version"}"#.to_vec(),
            ));
            ACTIVE.set(Arc::downgrade(&tasks));
            Self {
                store,
                feed,
                tasks,
                trace,
                driver,
                orders,
                emulator,
                runtimes: RefCell::default(),
                idle,
            }
        }
        pub fn worker(&self, config: ChangeFeedProcessorConfig) -> Arc<DriverProcessorRuntime> {
            let worker = Arc::new(
                DriverProcessorRuntime::new(
                    config,
                    self.orders.clone(),
                    self.store.clone(),
                    self.driver.clone(),
                    self.feed.clone(),
                    self.trace.clock.clone(),
                )
                .unwrap(),
            );
            self.runtimes.borrow_mut().push(worker.clone());
            worker
        }
        pub async fn settle(&self) {
            let (tx, rx) = oneshot::channel();
            *self.idle.lock().unwrap() = Some(tx);
            rx.await.unwrap();
        }
        pub async fn advance(&self, delta: Duration) {
            self.trace.clock.advance(delta);
            self.settle().await;
        }
        pub async fn finish_backoffs(&self) {
            for delay in [100, 200, 400, 800, 1600] {
                self.advance(ms(delay)).await;
            }
        }
        async fn cleanup(&self) {
            let gates = std::mem::take(&mut self.store.state.lock().unwrap().gates);
            for gate in gates {
                gate.notify_one();
            }
            let workers = self.runtimes.take();
            for worker in &workers {
                worker.request_cancel();
            }
            let results =
                futures::future::join_all(workers.iter().map(|worker| worker.stop())).await;
            for result in results {
                result.expect("failed to stop test worker");
            }
        }
    }

    pub fn with_test_runtime(test: impl AsyncFnOnce(&TestRuntime, &Arc<Store>)) {
        // A park notification means all runnable tasks have yielded. Advancing
        // the fake clock is never a substitute for observing the operation.
        let idle: Idle = Arc::default();
        let observer = idle.clone();
        let rt = Builder::new_current_thread()
            .enable_all()
            .on_thread_park(move || {
                if let Some(tx) = observer.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            })
            .build()
            .unwrap();
        rt.block_on(async {
            let runtime = timeout(WAIT, TestRuntime::new(idle))
                .await
                .expect("metadata setup timed out");
            let outcome = AssertUnwindSafe(timeout(WAIT, test(&runtime, &runtime.store)))
                .catch_unwind()
                .await;
            let cleanup = AssertUnwindSafe(timeout(WAIT, runtime.cleanup()))
                .catch_unwind()
                .await;
            ACTIVE.set(Weak::new());
            if !matches!(cleanup, Ok(Ok(()))) {
                eprintln!("CFP worker cleanup failed");
            }
            if !matches!(outcome, Ok(Ok(()))) {
                for event in runtime.trace.events() {
                    eprintln!("{:?} {:?} {}", event.at, event.op, event.id);
                }
            }
            outcome
                .unwrap_or_else(|e| resume_unwind(e))
                .expect("timed out waiting for CFP events");
            cleanup
                .unwrap_or_else(|e| resume_unwind(e))
                .expect("timed out joining CFP tasks");
        });
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for Store {
        async fn validate(&self, _: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
            self.trace.mark(Op::Validate, "");
            self.respond(Op::Validate, "").await
        }
        async fn list(
            &self,
            _: &LeaseStoreContext,
            _: &str,
            _: Option<&str>,
            _: Option<u32>,
        ) -> Result<LeaseStoreListPage, LeaseStoreError> {
            self.trace.mark(Op::List, "");
            let records = self
                .state
                .lock()
                .unwrap()
                .records
                .values()
                .cloned()
                .collect();
            self.respond(Op::List, "").await?;
            Ok(LeaseStoreListPage::new(records, None))
        }
        async fn read(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
        ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
            let record = self.state.lock().unwrap().records.get(key.id).cloned();
            self.trace.record(
                Op::Read,
                key.id,
                record.as_ref().map_or("", |r| &r.concurrency_token),
                Value::Null,
            );
            self.respond(Op::Read, key.id).await?;
            Ok(record)
        }
        async fn create(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
            payload: &[u8],
        ) -> Result<CreateOutcome, LeaseStoreError> {
            self.trace.record(
                Op::Create,
                key.id,
                "",
                serde_json::from_slice(payload).unwrap(),
            );
            self.respond(Op::Create, key.id).await?;
            {
                let mut s = self.state.lock().unwrap();
                if s.records.contains_key(key.id) {
                    return Ok(CreateOutcome::AlreadyExists);
                }
                s.records.insert(
                    key.id.into(),
                    LeaseStoreRecord::new(key.id, "e0", payload.to_vec()),
                );
            }
            self.trace.record(Op::Commit, key.id, "e0", Value::Null);
            self.respond(Op::Commit, key.id).await?;
            Ok(CreateOutcome::Created("e0".into()))
        }
        async fn replace(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
            token: &str,
            payload: &[u8],
        ) -> Result<ReplaceOutcome, LeaseStoreError> {
            self.trace.record(
                Op::Replace,
                key.id,
                token,
                serde_json::from_slice(payload).unwrap(),
            );
            let next = format!("e{}", token[1..].parse::<u32>().unwrap() + 1);
            match self.action(Op::Replace, key.id) {
                Some(Action::RejectAfter(gate)) => {
                    gate.notified().await;
                    self.trace.mark(Op::Rejected, key.id);
                    return Err(
                        LeaseStoreError::permanent("checkpoint rejected").with_write_not_applied()
                    );
                }
                Some(Action::Pass) => {}
                Some(Action::ConflictWith(new)) => {
                    match new {
                        Some(record) => self.seed(record),
                        None => self.remove(key.id),
                    }
                    return Ok(ReplaceOutcome::ConcurrencyMismatch);
                }
                Some(Action::Fail(error)) => return Err(error),
                Some(Action::Hold(gate)) => gate.notified().await,
                Some(Action::HoldClaim(..)) => unreachable!("claim response follows commit"),
                Some(Action::Conflict) => {
                    self.state
                        .lock()
                        .unwrap()
                        .records
                        .get_mut(key.id)
                        .unwrap()
                        .concurrency_token = next;
                    return Ok(ReplaceOutcome::ConcurrencyMismatch);
                }
                Some(Action::LoseResponse) => {
                    return Err(LeaseStoreError::transient("response lost"))
                }
                None => {}
            }
            {
                let mut s = self.state.lock().unwrap();
                let Some(current) = s.records.get_mut(key.id) else {
                    return Ok(ReplaceOutcome::NotFound);
                };
                if current.concurrency_token != token {
                    return Ok(ReplaceOutcome::ConcurrencyMismatch);
                }
                *current = LeaseStoreRecord::new(key.id, &next, payload.to_vec());
            }
            self.trace.record(Op::Commit, key.id, &next, Value::Null);
            self.respond(Op::Commit, key.id).await?;
            Ok(ReplaceOutcome::Replaced(next))
        }
        async fn delete(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
            condition: DeleteCondition<'_>,
        ) -> Result<(), LeaseStoreError> {
            let token = match condition {
                DeleteCondition::IfMatch(t) => t,
                DeleteCondition::Unconditional => "",
            };
            self.trace.record(Op::Delete, key.id, token, Value::Null);
            if !token.is_empty() && self.stored(key.id).concurrency_token != token {
                return Err(LeaseStoreError::permanent("stale delete").with_write_not_applied());
            }
            self.remove(key.id);
            self.trace.mark(Op::Commit, key.id);
            Ok(())
        }
    }

    #[async_trait]
    impl ChangeFeedSource for Feed {
        async fn poll_range(
            &self,
            _: &ContainerReference,
            range: &FeedRange,
            _: ChangeFeedProcessorMode,
            _: &ChangeFeedStartFrom,
            position: Option<&str>,
            _: MaxItemCountHint,
        ) -> crate::error::Result<ChangeFeedPage> {
            let id = canonical_lease_id(range);
            let (tx, rx) = oneshot::channel();
            self.reads.lock().unwrap().insert(id.clone(), tx);
            self.trace
                .record(Op::Poll, &id, position.unwrap_or_default(), Value::Null);
            let (items, token) = match rx.await.unwrap() {
                Page::Orders(token) => (vec![Bytes::from_static(br#"{"id":"order"}"#)], token),
                Page::LsnGap => (
                    vec![
                        Bytes::from_static(br#"{"id":"one","_lsn":10}"#),
                        Bytes::from_static(br#"{"id":"two","_lsn":25}"#),
                    ],
                    "C25".to_owned(),
                ),
                Page::Empty(token) => (vec![], token),
                Page::Split => return Err(synthetic_split_error("test split")),
            };
            let diagnostics =
                DiagnosticsContextBuilder::new(ActivityId::new_uuid(), Arc::default()).complete();
            Ok(ChangeFeedPage::new(
                StatusCode::Ok,
                items,
                Some(token),
                Arc::new(diagnostics),
                None,
            ))
        }
        async fn resolve_overlapping_online_ranges(
            &self,
            _: &ContainerReference,
            parent: &FeedRange,
            force: bool,
        ) -> crate::error::Result<Vec<FeedRange>> {
            self.trace
                .record(Op::Route, &canonical_lease_id(parent), "", json!(force));
            Ok(vec![range("-40"), range("40-80")])
        }
        fn scope_continuation_for_child(
            &self,
            token: Option<&str>,
            child: &FeedRange,
        ) -> Option<String> {
            token.map(|token| format!("{}:{token}", canonical_lease_id(child)))
        }
    }
}
