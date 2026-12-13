// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! End-to-end public SDK integration tests for `azure_data_cosmos::change_feed`
//! over the in-memory emulator.
//!
//! Covers:
//! - `U-CFG-01`, `U-CFG-02` on `ChangeFeedProcessorBuilder::build()`
//! - `E-WIRE-04` (Cosmos DB lease container `/id` + `defaultTtl` validation and custom `validate()` hook)
//! - `E-WIRE-05` (`DiagnosticsHandler` on both monitored and lease `CosmosClient`s)
//! - `E-MON-01`, `E-MON-02` (`ChangeFeedProcessorMonitor::leases()` with 0 source HTTP calls & `estimate_lag()`)
//! - `E-OBS-01` (2-hop observability: `ChangeFeedProcessorMonitor`, SDK lease lifecycle hooks with panic isolation, handler error/panic replay, and compact single-line `cfp.*` logs)

use async_trait::async_trait;
use azure_core::http::{Context, StatusCode};
use azure_data_cosmos::{
    change_feed::{
        ChangeFeedCheckpointPolicy, ChangeFeedLeaseStore, ChangeFeedProcessor,
        ChangeFeedProcessorBuilder, ChangeFeedProcessorContext, ChangeFeedProcessorMonitor,
        ConditionalOutcome, CreateOutcome, LeaseStoreContext, LeaseStoreError, LeaseStoreListPage,
        LeaseStoreOptions, LeaseStoreRecord,
    },
    diagnostics::{DiagnosticsContext, DiagnosticsHandler},
    models::ChangeFeedItem,
    options::{ChangeFeedMode, ChangeFeedStartFrom, Region},
    AccountEndpoint, AccountReference, ContainerClient, CosmosClient, CosmosClientBuilder,
    CosmosError, CosmosRuntimeBuilder, CosmosStatus, RoutingStrategy,
};
use azure_data_cosmos_driver::in_memory_emulator::{
    ConsistencyLevel, InMemoryEmulatorHttpClient, VirtualAccountConfig, VirtualRegion,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tracing::{field::Visit, Event, Level, Subscriber};
use tracing_subscriber::{layer::Context as LayerContext, prelude::*, Layer};

const EMULATOR_URL: &str = "https://eastus.cfp.emulator.local";
const DB_NAME: &str = "cfp-db";
const SOURCE_CONTAINER: &str = "orders";
const LEASE_CONTAINER: &str = "leases";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OrderDoc {
    id: String,
    pk: String,
    seq: u64,
}

#[derive(Default)]
struct RecordingDiagnosticsHandler {
    operations: Mutex<Vec<String>>,
    count: AtomicUsize,
}

impl RecordingDiagnosticsHandler {
    fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    fn operations(&self) -> Vec<String> {
        self.operations.lock().unwrap().clone()
    }
}

impl DiagnosticsHandler for RecordingDiagnosticsHandler {
    fn handle(&self, _diagnostics: &DiagnosticsContext, cx: &Context<'_>) {
        self.count.fetch_add(1, Ordering::SeqCst);
        let op_name = cx
            .value::<azure_data_cosmos::diagnostics::CosmosOperationContext>()
            .and_then(|op| op.operation_name())
            .unwrap_or("unknown")
            .to_owned();
        self.operations.lock().unwrap().push(op_name);
    }
}

struct TestHarness {
    monitored: ContainerClient,
    leases: ContainerClient,
    monitored_handler: Arc<RecordingDiagnosticsHandler>,
    lease_handler: Arc<RecordingDiagnosticsHandler>,
    emulator: Arc<InMemoryEmulatorHttpClient>,
}

async fn setup_harness() -> TestHarness {
    let config = VirtualAccountConfig::new(vec![VirtualRegion::new(
        "East US",
        azure_core::http::Url::parse(EMULATOR_URL).unwrap(),
    )])
    .unwrap()
    .with_consistency(ConsistencyLevel::Session);

    let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
    let store = emulator.store();
    store.create_database(DB_NAME);
    store.create_container(
        DB_NAME,
        SOURCE_CONTAINER,
        serde_json::from_value(serde_json::json!({
            "paths": ["/pk"],
            "kind": "Hash",
            "version": 2
        }))
        .unwrap(),
    );
    store.create_container(
        DB_NAME,
        LEASE_CONTAINER,
        serde_json::from_value(serde_json::json!({
            "paths": ["/id"],
            "kind": "Hash",
            "version": 2
        }))
        .unwrap(),
    );

    let account = AccountReference::with_authentication_key(
        EMULATOR_URL.parse::<AccountEndpoint>().unwrap(),
        azure_core::credentials::Secret::new("dGVzdGtleQ=="),
    );

    let monitored_handler = Arc::new(RecordingDiagnosticsHandler::default());
    let lease_handler = Arc::new(RecordingDiagnosticsHandler::default());

    let monitored_client: CosmosClient = CosmosClientBuilder::new()
        .with_runtime(
            CosmosRuntimeBuilder::from(emulator.runtime_builder())
                .build()
                .await
                .unwrap(),
        )
        .with_diagnostics_handler(Arc::clone(&monitored_handler) as Arc<dyn DiagnosticsHandler>)
        .build(
            account.clone(),
            RoutingStrategy::ProximityTo(Region::EAST_US),
        )
        .await
        .unwrap();

    let lease_client: CosmosClient = CosmosClientBuilder::new()
        .with_runtime(
            CosmosRuntimeBuilder::from(emulator.runtime_builder())
                .build()
                .await
                .unwrap(),
        )
        .with_diagnostics_handler(Arc::clone(&lease_handler) as Arc<dyn DiagnosticsHandler>)
        .build(account, RoutingStrategy::ProximityTo(Region::EAST_US))
        .await
        .unwrap();

    let monitored = monitored_client
        .database_client(DB_NAME)
        .container_client(SOURCE_CONTAINER, None)
        .await
        .unwrap();
    let leases = lease_client
        .database_client(DB_NAME)
        .container_client(LEASE_CONTAINER, None)
        .await
        .unwrap();

    TestHarness {
        monitored,
        leases,
        monitored_handler,
        lease_handler,
        emulator,
    }
}

async fn write_orders(container: &ContainerClient, start_seq: u64, count: u64) {
    for i in 0..count {
        let seq = start_seq + i;
        let doc = OrderDoc {
            id: format!("order-{seq}"),
            pk: format!("pk-{}", seq % 4),
            seq,
        };
        container
            .create_item(&doc.pk, &doc.id, &doc, None)
            .await
            .expect("create_item succeeds");
    }
}

async fn wait_until<F>(timeout: Duration, mut cond: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    cond()
}

/// U-CFG-01 & U-CFG-02 on the public `ChangeFeedProcessorBuilder::build()` API.
#[tokio::test]
async fn u_cfg_01_02_public_builder_validation_fails_fast_with_400() {
    let harness = setup_harness().await;
    let initial_source_ops = harness.monitored_handler.count();
    let initial_lease_ops = harness.lease_handler.count();

    let noop =
        |_ctx: ChangeFeedProcessorContext, _items: Vec<ChangeFeedItem<OrderDoc>>| async { Ok(()) };

    // Invalid workload_name cases fail locally with 400 BadRequest (0 I/O).
    for bad_workload in [
        "", "  ", " lead", "a/b", "a:b", "a?b", "a#b", "a\\b", "a\nb",
    ] {
        let err = ChangeFeedProcessorBuilder::new(
            harness.monitored.clone(),
            LeaseStoreOptions::cosmos_db(harness.leases.clone()),
            bad_workload,
            "worker-1",
            ChangeFeedMode::LatestVersion,
            noop,
        )
        .build()
        .err()
        .expect("invalid workload_name must fail build()");
        assert_eq!(err.status().status_code(), StatusCode::BadRequest);

        let mon_err = ChangeFeedProcessorMonitor::new(
            harness.monitored.clone(),
            LeaseStoreOptions::cosmos_db(harness.leases.clone()),
            bad_workload,
            ChangeFeedMode::LatestVersion,
        )
        .err()
        .expect("invalid workload_name must fail monitor::new()");
        assert_eq!(mon_err.status().status_code(), StatusCode::BadRequest);
    }

    // Blank worker_name fails with 400.
    let err = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.leases.clone()),
        "orders-wl",
        "   ",
        ChangeFeedMode::LatestVersion,
        noop,
    )
    .build()
    .err()
    .expect("blank worker_name must fail");
    assert_eq!(err.status().status_code(), StatusCode::BadRequest);

    // AVAD rejects Beginning and PointInTime.
    for bad_start in [
        ChangeFeedStartFrom::Beginning,
        ChangeFeedStartFrom::PointInTime(time::OffsetDateTime::UNIX_EPOCH),
    ] {
        let err = ChangeFeedProcessorBuilder::new(
            harness.monitored.clone(),
            LeaseStoreOptions::cosmos_db(harness.leases.clone()),
            "orders-wl",
            "worker-1",
            ChangeFeedMode::AllVersionsAndDeletes,
            noop,
        )
        .with_start_from(bad_start)
        .build()
        .err()
        .expect("AVAD non-Now start must fail");
        assert_eq!(err.status().status_code(), StatusCode::BadRequest);
    }

    // Zero Deferred max_interval, renew < 1s, expiration < 2 * renew all fail with 400.
    let err = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.leases.clone()),
        "orders-wl",
        "worker-1",
        ChangeFeedMode::LatestVersion,
        noop,
    )
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
        max_interval: Duration::ZERO,
    })
    .build()
    .err()
    .expect("zero deferred interval must fail");
    assert_eq!(err.status().status_code(), StatusCode::BadRequest);

    let err = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.leases.clone()),
        "orders-wl",
        "worker-1",
        ChangeFeedMode::LatestVersion,
        noop,
    )
    .with_lease_renew_interval(Duration::from_millis(500))
    .build()
    .err()
    .expect("renew < 1s must fail");
    assert_eq!(err.status().status_code(), StatusCode::BadRequest);

    let err = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.leases.clone()),
        "orders-wl",
        "worker-1",
        ChangeFeedMode::LatestVersion,
        noop,
    )
    .with_lease_renew_interval(Duration::from_secs(30))
    .with_lease_expiration_interval(Duration::from_secs(59))
    .build()
    .err()
    .expect("expiration < 2*renew must fail");
    assert_eq!(err.status().status_code(), StatusCode::BadRequest);

    // Valid custom intervals (30s / 180s) succeed with zero network I/O.
    let processor = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.leases.clone()),
        "orders-wl",
        "worker-1",
        ChangeFeedMode::LatestVersion,
        noop,
    )
    .with_lease_renew_interval(Duration::from_secs(30))
    .with_lease_expiration_interval(Duration::from_secs(180))
    .build()
    .expect("valid custom intervals build cleanly");

    assert!(!processor.is_started());
    assert_eq!(harness.monitored_handler.count(), initial_source_ops);
    assert_eq!(harness.lease_handler.count(), initial_lease_ops);
}

/// E-WIRE-05 & E-MON-01 & E-MON-02: DiagnosticsHandler fires on BOTH monitored
/// and lease CosmosClients; monitor `leases()` executes 0 source requests;
/// `estimate_lag()` transitions from uninitialized (0) -> caught up (0) -> pending (> 0).
#[tokio::test]
async fn e_wire_05_and_e_mon_01_02_monitor_and_dual_client_diagnostics() {
    let harness = setup_harness().await;
    let monitor = ChangeFeedProcessorMonitor::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.leases.clone()),
        "billing-wl",
        ChangeFeedMode::LatestVersion,
    )
    .unwrap();

    // 1) Uninitialized workload: leases() -> [] and estimate_lag() -> 0 with 0 source calls.
    let source_ops_before = harness.monitored_handler.count();
    assert!(monitor.leases().await.unwrap().is_empty());
    let empty_lag = monitor.estimate_lag().await.unwrap();
    assert_eq!(empty_lag.total_estimated_lag(), 0);
    assert!(empty_lag.partitions().is_empty());
    assert_eq!(
        harness.monitored_handler.count(),
        source_ops_before,
        "uninitialized monitor calls must emit 0 source container requests"
    );

    // 2) Write 6 items and process them via Eager ChangeFeedProcessor.
    write_orders(&harness.monitored, 1, 6).await;
    let seen = Arc::new(Mutex::new(BTreeSet::<u64>::new()));
    let seen_cb = Arc::clone(&seen);

    let processor = ChangeFeedProcessor::builder(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.leases.clone()),
        "billing-wl",
        "worker-billing-1",
        ChangeFeedMode::LatestVersion,
        move |ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<OrderDoc>>| {
            let seen_cb = Arc::clone(&seen_cb);
            async move {
                assert!(!ctx.lease_token().is_empty());
                assert!(!ctx.diagnostics().activity_id().to_string().is_empty());
                let mut guard = seen_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        guard.insert(doc.seq);
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(100))
    .build()
    .unwrap();

    let lease_ops_before_start = harness.lease_handler.count();
    let source_ops_before_start = harness.monitored_handler.count();
    processor.start().await.expect("start succeeds");
    assert!(processor.is_started());

    assert!(
        wait_until(Duration::from_secs(10), || seen.lock().unwrap().len() == 6).await,
        "all 6 items should be delivered"
    );

    // E-WIRE-05: Both monitored and lease DiagnosticsHandlers fired!
    assert!(
        harness.monitored_handler.count() > source_ops_before_start,
        "monitored client DiagnosticsHandler must observe source feed polls"
    );
    assert!(
        harness.lease_handler.count() > lease_ops_before_start,
        "lease client DiagnosticsHandler must observe lease store operations"
    );
    let lease_ops = harness.lease_handler.operations();
    assert!(lease_ops.iter().any(|op| op == "read_container"));
    assert!(lease_ops.iter().any(|op| op == "create_item"));
    assert!(lease_ops.iter().any(|op| op == "replace_item"));
    assert!(lease_ops.iter().any(|op| op == "query_items"));

    // Stop processor cleanly before checking 0-source-RU monitor::leases() (so background
    // pollers cannot race monitored_handler.count()).
    processor.stop().await.expect("clean stop");
    assert!(!processor.is_started());

    // E-MON-01: monitor.leases() executes ZERO source-container HTTP requests!
    let source_count_snapshot = harness.monitored_handler.count();
    let states = monitor.leases().await.expect("leases() succeeds");
    assert_eq!(
        harness.monitored_handler.count(),
        source_count_snapshot,
        "E-MON-01: monitor.leases() must execute 0 source-container HTTP requests"
    );
    assert!(!states.is_empty());
    for state in &states {
        assert_eq!(state.owner(), None, "leases released after stop()");
        assert!(state.has_checkpoint());
        assert!(state.processed_at().is_some());
    }

    // E-MON-02: Caught-up container reports total_estimated_lag() == 0.
    let caught_up_lag = monitor
        .estimate_lag()
        .await
        .expect("estimate_lag() succeeds");
    assert_eq!(caught_up_lag.total_estimated_lag(), 0);

    // Write 4 new items while stopped -> estimate_lag() reports pending lag > 0!
    // (Note: the in-memory emulator omits per-item `_lsn`/`metadata.lsn`, so
    // non-empty partitions report sentinel lag >= 1 each; exact u64 GLSN math
    // > u32::MAX is verified in `monitor::tests`.)
    write_orders(&harness.monitored, 7, 4).await;
    let pending_lag = monitor
        .estimate_lag()
        .await
        .expect("estimate_lag() succeeds with pending writes");
    assert!(
        pending_lag.total_estimated_lag() >= 1,
        "expected pending lag >= 1, got {}",
        pending_lag.total_estimated_lag()
    );
    assert!(pending_lag
        .partitions()
        .iter()
        .any(|p| p.estimated_lag() >= 1));
}

#[derive(Clone, Debug)]
struct CapturedEvent {
    level: Level,
    target: String,
    spans: Vec<String>,
    fields: BTreeMap<String, String>,
}

#[derive(Clone, Default)]
struct CfpLogCapture {
    events: Arc<Mutex<Vec<CapturedEvent>>>,
}

impl CfpLogCapture {
    fn global() -> &'static Self {
        static GLOBAL: std::sync::OnceLock<CfpLogCapture> = std::sync::OnceLock::new();
        GLOBAL.get_or_init(|| {
            let capture = CfpLogCapture::default();
            let subscriber = tracing_subscriber::registry().with(capture.clone());
            let _ = tracing::subscriber::set_global_default(subscriber);
            capture
        })
    }

    fn events(&self) -> Vec<CapturedEvent> {
        self.events.lock().unwrap().clone()
    }
}

#[derive(Default)]
struct FieldCollector {
    fields: BTreeMap<String, String>,
}

impl Visit for FieldCollector {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.fields
            .insert(field.name().to_owned(), format!("{value:?}"));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.fields
            .insert(field.name().to_owned(), value.to_owned());
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.fields
            .insert(field.name().to_owned(), value.to_string());
    }
}

impl<S> Layer<S> for CfpLogCapture
where
    S: Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, ctx: LayerContext<'_, S>) {
        if event.metadata().target() != "azure_data_cosmos::change_feed" {
            return;
        }
        let mut collector = FieldCollector::default();
        event.record(&mut collector);
        let spans = ctx
            .event_scope(event)
            .map(|scope| scope.map(|span| span.name().to_owned()).collect())
            .unwrap_or_default();
        self.events.lock().unwrap().push(CapturedEvent {
            level: *event.metadata().level(),
            target: event.metadata().target().to_owned(),
            spans,
            fields: collector.fields,
        });
    }
}

/// E-OBS-01 & E-CORE-03: 2-hop public observability (`ChangeFeedProcessorMonitor`
/// stays non-blocking during a hung callback, all 3 SDK lease lifecycle hooks
/// fire with panic isolation, handler error & panic replay without losing data,
/// compact single-line `WARN` `cfp.failure`, and `cfp.batch_completed`
/// `callback_duration_ms`).
#[tokio::test]
async fn e_obs_01_lifecycle_hooks_handler_replay_and_structured_logs() {
    let capture = CfpLogCapture::global();
    let harness = setup_harness().await;
    write_orders(&harness.monitored, 1, 1).await;

    let attempt = Arc::new(AtomicUsize::new(0));
    let delivered = Arc::new(AtomicUsize::new(0));
    let callback_entered = Arc::new(tokio::sync::Notify::new());
    let callback_release = Arc::new(tokio::sync::Notify::new());

    let acquired = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let released = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let hook_errors = Arc::new(Mutex::new(
        Vec::<(Option<String>, StatusCode, String)>::new(),
    ));
    let acquire_panicked = Arc::new(AtomicBool::new(false));
    let error_panicked = Arc::new(AtomicBool::new(false));

    let attempt_cb = Arc::clone(&attempt);
    let delivered_cb = Arc::clone(&delivered);
    let entered_cb = Arc::clone(&callback_entered);
    let release_cb = Arc::clone(&callback_release);

    let acquired_cb = Arc::clone(&acquired);
    let acquire_panicked_cb = Arc::clone(&acquire_panicked);
    let released_cb = Arc::clone(&released);
    let hook_errors_cb = Arc::clone(&hook_errors);
    let error_panicked_cb = Arc::clone(&error_panicked);

    let processor = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.leases.clone()),
        "obs-wl",
        "worker-obs-1",
        ChangeFeedMode::LatestVersion,
        move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<OrderDoc>>| {
            let attempt_cb = Arc::clone(&attempt_cb);
            let delivered_cb = Arc::clone(&delivered_cb);
            let entered_cb = Arc::clone(&entered_cb);
            let release_cb = Arc::clone(&release_cb);
            async move {
                let n = attempt_cb.fetch_add(1, Ordering::SeqCst);
                match n {
                    // Attempt 0: return Err -> replay!
                    0 => Err(CosmosError::builder()
                        .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                        .with_message("simulated handler error\nmultiline")
                        .build()),
                    // Attempt 1: panic asynchronously -> caught & replayed!
                    1 => panic!("simulated handler panic"),
                    // Attempt 2: hang inside callback so monitor stays non-blocking!
                    _ => {
                        entered_cb.notify_one();
                        release_cb.notified().await;
                        delivered_cb.fetch_add(items.len(), Ordering::SeqCst);
                        Ok(())
                    }
                }
            }
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_acquired_handler(move |lease_token| {
        acquired_cb.lock().unwrap().insert(lease_token.to_owned());
        // Panic once to prove panic isolation inside lifecycle hooks never stalls
        // remaining lease notifications or processor progress.
        if !acquire_panicked_cb.swap(true, Ordering::SeqCst) {
            panic!("simulated lease_acquired_handler panic");
        }
    })
    .with_lease_released_handler(move |lease_token| {
        released_cb.lock().unwrap().insert(lease_token.to_owned());
    })
    .with_error_handler(move |lease_token, err| {
        hook_errors_cb.lock().unwrap().push((
            lease_token.map(str::to_owned),
            err.status().status_code(),
            err.to_string(),
        ));
        if !error_panicked_cb.swap(true, Ordering::SeqCst) {
            panic!("simulated error_handler panic");
        }
    })
    .build()
    .unwrap();

    let caller_span = tracing::info_span!("cfp_caller_span");
    tracing::Instrument::instrument(
        async {
            processor.start().await.expect("start succeeds");
            assert!(processor.is_started());

            // Wait until attempt 2 blocks inside the callback.
            tokio::time::timeout(Duration::from_secs(10), callback_entered.notified())
                .await
                .expect("callback reached attempt 2 after error + panic replays");

            // Hop 1: non-blocking ChangeFeedProcessorMonitor stays responsive while callback is stuck.
            let monitor = ChangeFeedProcessorMonitor::new(
                harness.monitored.clone(),
                LeaseStoreOptions::cosmos_db(harness.leases.clone()),
                "obs-wl",
                ChangeFeedMode::LatestVersion,
            )
            .unwrap();
            let monitor_leases = monitor.leases().await.expect("monitor leases succeeds");
            assert_eq!(monitor_leases.len(), 4);
            assert!(monitor_leases
                .iter()
                .all(|l| l.owner() == Some("worker-obs-1") && l.last_heartbeat_at().is_some()));

            // Lifecycle hooks already observed acquisition (despite first hook panicking) and both handler errors.
            assert!(
                wait_until(Duration::from_secs(10), || {
                    acquired.lock().unwrap().len() == 4 && hook_errors.lock().unwrap().len() >= 2
                })
                .await,
                "expected 4 acquired leases and >= 2 error hook invocations; acquired={:?}, errors={:?}",
                *acquired.lock().unwrap(),
                *hook_errors.lock().unwrap()
            );
            assert!(acquire_panicked.load(Ordering::SeqCst));
            assert!(error_panicked.load(Ordering::SeqCst));
            {
                let errs = hook_errors.lock().unwrap();
                assert!(
                    errs.iter().any(|(lt, code, msg)| {
                        lt.is_some()
                            && *code == StatusCode::InternalServerError
                            && msg.contains("simulated handler error")
                    }),
                    "expected handler error in error_handler: {errs:?}"
                );
                assert!(
                    errs.iter().any(|(lt, code, msg)| {
                        lt.is_some()
                            && *code == StatusCode::InternalServerError
                            && msg.contains("simulated handler panic")
                    }),
                    "expected handler panic in error_handler: {errs:?}"
                );
            }

            // Release callback -> batch completes and checkpoints cleanly!
            callback_release.notify_one();
            assert!(
                wait_until(Duration::from_secs(10), || {
                    delivered.load(Ordering::SeqCst) >= 1
                })
                .await,
                "replayed batch should complete"
            );

            processor.stop().await.expect("clean stop");
            assert!(!processor.is_started());
        },
        caller_span,
    )
    .await;

    // After stop() returns, every acquired lease must have triggered lease_released_handler.
    assert_eq!(*released.lock().unwrap(), *acquired.lock().unwrap());

    // Verify structured `cfp.*` log contract, target, and caller span propagation!
    let events = capture.events();
    let for_obs = |ev: &CapturedEvent, name: &str| {
        ev.target == "azure_data_cosmos::change_feed"
            && ev.fields.get("event").map(String::as_str) == Some(name)
            && ev.fields.get("workload_name").map(String::as_str) == Some("obs-wl")
    };
    let in_caller_span = |ev: &CapturedEvent| ev.spans.iter().any(|s| s == "cfp_caller_span");
    assert!(
        events
            .iter()
            .any(|e| e.level == Level::INFO && for_obs(e, "cfp.run_started") && in_caller_span(e)),
        "expected INFO cfp.run_started for obs-wl inside cfp_caller_span"
    );
    assert!(
        events.iter().any(|e| {
            e.level == Level::INFO
                && for_obs(e, "cfp.rebalance_cycle")
                && e.fields.contains_key("total_leases")
                && e.fields.contains_key("leases_to_take")
                && in_caller_span(e)
        }),
        "expected INFO cfp.rebalance_cycle for obs-wl inside cfp_caller_span"
    );
    assert!(
        events.iter().any(|e| {
            e.level == Level::INFO && for_obs(e, "cfp.lease_acquired") && in_caller_span(e)
        }),
        "expected INFO cfp.lease_acquired for obs-wl inside cfp_caller_span"
    );
    assert!(events.iter().any(|e| {
        e.target == "azure_data_cosmos::change_feed"
            && e.fields.get("event").map(String::as_str) == Some("cfp.lease_store_op")
            && in_caller_span(e)
    }));
    assert!(
        events.iter().any(|e| {
            e.level == Level::INFO
                && for_obs(e, "cfp.batch_completed")
                && e.fields.contains_key("callback_duration_ms")
                && in_caller_span(e)
        }),
        "expected INFO cfp.batch_completed for obs-wl inside cfp_caller_span"
    );
    assert!(
        events.iter().any(|e| {
            e.level == Level::INFO
                && for_obs(e, "cfp.checkpoint_committed")
                && e.fields.get("reason").map(String::as_str) == Some("eager")
                && in_caller_span(e)
        }),
        "expected INFO cfp.checkpoint_committed (eager) for obs-wl inside cfp_caller_span"
    );
    assert!(
        events
            .iter()
            .any(|e| e.level == Level::INFO && for_obs(e, "cfp.run_stopped") && in_caller_span(e)),
        "expected INFO cfp.run_stopped for obs-wl inside cfp_caller_span"
    );

    // Verify compact single-line WARN cfp.failure (no embedded newlines!).
    let warn_failure = events
        .iter()
        .find(|e| {
            e.level == Level::WARN
                && for_obs(e, "cfp.failure")
                && e.fields.get("phase").map(String::as_str) == Some("handler")
        })
        .expect("handler error must emit WARN cfp.failure");
    let err_text = warn_failure
        .fields
        .get("error")
        .expect("error field present");
    assert!(
        !err_text.contains('\n'),
        "WARN cfp.failure must be single-line, got: {err_text:?}"
    );
    assert!(events.iter().any(|e| {
        e.level == Level::ERROR
            && for_obs(e, "cfp.failure")
            && e.fields.get("phase").map(String::as_str) == Some("handler_panic")
    }));
    assert!(events.iter().any(|e| {
        e.level == Level::ERROR
            && for_obs(e, "cfp.failure")
            && e.fields.get("phase").map(String::as_str) == Some("lease_acquired_handler_panic")
    }));
    assert!(events.iter().any(|e| {
        e.level == Level::ERROR
            && for_obs(e, "cfp.failure")
            && e.fields.get("phase").map(String::as_str) == Some("error_handler_panic")
    }));
}

/// Built-in Cosmos DB lease validation rejects non-`/id` PKs and positive `defaultTtl`,
/// and custom `ChangeFeedLeaseStore` implementations run their `validate()` hook and
/// process items end-to-end (`E-WIRE-04`).
#[tokio::test]
async fn cosmos_lease_container_validation_and_custom_lease_store() {
    let harness = setup_harness().await;

    // 1) Built-in Cosmos DB lease store rejects non-`/id` PK (monitored uses `/pk`)
    //    and positive `defaultTtl` (`E-WIRE-04`).
    let bad_pk_proc = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.monitored.clone()),
        "bad-pk-wl",
        "worker-pk",
        ChangeFeedMode::LatestVersion,
        |_ctx, _items: Vec<ChangeFeedItem<OrderDoc>>| async { Ok(()) },
    )
    .build()
    .unwrap();
    let err = bad_pk_proc
        .start()
        .await
        .expect_err("non-/id lease container must be rejected");
    assert!(
        err.to_string().contains("/id") && err.status().status_code() == StatusCode::BadRequest,
        "unexpected error: {err}"
    );

    let ttl_container_name = "leases-with-ttl";
    let ttl_client = create_ttl_lease_container(&harness.emulator, ttl_container_name).await;

    let ttl_proc = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(ttl_client),
        "ttl-wl",
        "worker-ttl",
        ChangeFeedMode::LatestVersion,
        |_ctx, _items: Vec<ChangeFeedItem<OrderDoc>>| async { Ok(()) },
    )
    .build()
    .unwrap();
    let err = ttl_proc
        .start()
        .await
        .expect_err("positive defaultTtl lease container must be rejected");
    assert!(
        err.to_string().contains("defaultTtl")
            && err.status().status_code() == StatusCode::BadRequest,
        "unexpected error: {err}"
    );

    // 2) Pure custom in-memory SDK `ChangeFeedLeaseStore` exercises `validate()`
    //    (both failing fast and succeeding) and processes items end-to-end.
    type MemoryRecordMap = HashMap<(String, String), (Vec<u8>, String)>;

    #[derive(Default)]
    struct CustomMemoryLeaseStore {
        records: Mutex<MemoryRecordMap>,
        next_etag: AtomicUsize,
        validate_calls: AtomicUsize,
        reject_validate: AtomicBool,
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for CustomMemoryLeaseStore {
        async fn validate(&self, _ctx: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
            self.validate_calls.fetch_add(1, Ordering::SeqCst);
            if self.reject_validate.load(Ordering::SeqCst) {
                return Err(LeaseStoreError::permanent(std::io::Error::other(
                    "custom store validation rejected container",
                ))
                .with_write_not_applied());
            }
            Ok(())
        }

        async fn read(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            id: &str,
        ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
            let guard = self.records.lock().unwrap();
            Ok(guard
                .get(&(workload_key.to_owned(), id.to_owned()))
                .map(|(p, e)| LeaseStoreRecord::new(id, e.clone(), p.clone())))
        }

        async fn list(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            _continuation: Option<&str>,
            _limit: Option<u32>,
        ) -> Result<LeaseStoreListPage, LeaseStoreError> {
            let guard = self.records.lock().unwrap();
            let recs = guard
                .iter()
                .filter(|((wk, _), _)| wk == workload_key)
                .map(|((_, id), (p, e))| LeaseStoreRecord::new(id, e.clone(), p.clone()))
                .collect();
            Ok(LeaseStoreListPage::new(recs, None))
        }

        async fn create(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            id: &str,
            payload: &[u8],
        ) -> Result<CreateOutcome, LeaseStoreError> {
            let mut guard = self.records.lock().unwrap();
            let key = (workload_key.to_owned(), id.to_owned());
            if guard.contains_key(&key) {
                return Ok(CreateOutcome::AlreadyExists);
            }
            let etag = format!("mem-{}", self.next_etag.fetch_add(1, Ordering::SeqCst));
            guard.insert(key, (payload.to_vec(), etag.clone()));
            Ok(CreateOutcome::Applied(etag))
        }

        async fn replace(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            id: &str,
            expected_concurrency_token: &str,
            payload: &[u8],
        ) -> Result<ConditionalOutcome<String>, LeaseStoreError> {
            let mut guard = self.records.lock().unwrap();
            let key = (workload_key.to_owned(), id.to_owned());
            let Some((stored_p, stored_e)) = guard.get_mut(&key) else {
                return Ok(ConditionalOutcome::NotFound);
            };
            if stored_e != expected_concurrency_token {
                return Ok(ConditionalOutcome::ConcurrencyMismatch);
            }
            let new_etag = format!("mem-{}", self.next_etag.fetch_add(1, Ordering::SeqCst));
            *stored_p = payload.to_vec();
            *stored_e = new_etag.clone();
            Ok(ConditionalOutcome::Applied(new_etag))
        }

        async fn delete(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            id: &str,
            expected_concurrency_token: &str,
        ) -> Result<ConditionalOutcome<()>, LeaseStoreError> {
            let mut guard = self.records.lock().unwrap();
            let key = (workload_key.to_owned(), id.to_owned());
            let Some((_, stored_e)) = guard.get(&key) else {
                return Ok(ConditionalOutcome::NotFound);
            };
            if stored_e != expected_concurrency_token {
                return Ok(ConditionalOutcome::ConcurrencyMismatch);
            }
            guard.remove(&key);
            Ok(ConditionalOutcome::Applied(()))
        }
    }

    write_orders(&harness.monitored, 100, 3).await;
    let custom_store = Arc::new(CustomMemoryLeaseStore::default());
    custom_store.reject_validate.store(true, Ordering::SeqCst);
    let seen = Arc::new(Mutex::new(BTreeSet::<u64>::new()));
    let seen_cb = Arc::clone(&seen);

    let processor = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::custom(custom_store.clone()),
        "custom-wl",
        "worker-custom",
        ChangeFeedMode::LatestVersion,
        move |_ctx, items: Vec<ChangeFeedItem<OrderDoc>>| {
            let seen_cb = Arc::clone(&seen_cb);
            async move {
                let mut g = seen_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        g.insert(doc.seq);
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()
    .unwrap();

    let validate_err = processor
        .start()
        .await
        .expect_err("custom validate() failure must reject start()");
    assert!(
        validate_err
            .to_string()
            .contains("custom store validation rejected container"),
        "unexpected custom validate error: {validate_err}"
    );
    assert_eq!(custom_store.validate_calls.load(Ordering::SeqCst), 1);

    // Monitor also invokes custom store validate().
    let monitor = ChangeFeedProcessorMonitor::new(
        harness.monitored.clone(),
        LeaseStoreOptions::custom(custom_store.clone()),
        "custom-wl",
        ChangeFeedMode::LatestVersion,
    )
    .unwrap();
    let monitor_err = monitor
        .leases()
        .await
        .expect_err("custom validate() failure must reject monitor.leases()");
    assert!(
        monitor_err
            .to_string()
            .contains("custom store validation rejected container"),
        "unexpected custom monitor validate error: {monitor_err}"
    );
    assert_eq!(custom_store.validate_calls.load(Ordering::SeqCst), 2);

    // Allow validation to pass and verify full end-to-end processing + monitoring.
    custom_store.reject_validate.store(false, Ordering::SeqCst);
    processor
        .start()
        .await
        .expect("custom store start succeeds once validate() passes");
    assert!(custom_store.validate_calls.load(Ordering::SeqCst) >= 3);
    assert!(
        wait_until(Duration::from_secs(10), || seen.lock().unwrap().len() >= 3).await,
        "custom lease store must deliver all written items"
    );
    let custom_leases = monitor
        .leases()
        .await
        .expect("custom store monitor.leases() succeeds");
    assert_eq!(custom_leases.len(), 4);
    assert_eq!(
        seen.lock().unwrap().iter().copied().collect::<Vec<_>>(),
        vec![100, 101, 102]
    );
    processor.stop().await.expect("custom store stop succeeds");
}

async fn create_ttl_lease_container(
    emulator: &Arc<InMemoryEmulatorHttpClient>,
    container_name: &str,
) -> ContainerClient {
    let account = AccountReference::with_authentication_key(
        EMULATOR_URL.parse::<AccountEndpoint>().unwrap(),
        azure_core::credentials::Secret::new("dGVzdGtleQ=="),
    );
    let client: CosmosClient = CosmosClientBuilder::new()
        .with_runtime(
            CosmosRuntimeBuilder::from(emulator.runtime_builder())
                .build()
                .await
                .unwrap(),
        )
        .build(account, RoutingStrategy::ProximityTo(Region::EAST_US))
        .await
        .unwrap();
    let db = client.database_client(DB_NAME);
    let props = azure_data_cosmos::models::ContainerProperties::new(
        container_name.to_owned(),
        "/id".into(),
    )
    .with_default_ttl(300u32);
    db.create_container(props, None)
        .await
        .expect("create positive-TTL container succeeds");
    db.container_client(container_name, None).await.unwrap()
}
