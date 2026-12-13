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
    options::{ChangeFeedMode, ChangeFeedStartFrom, MaxItemCountHint, Region},
    AccountEndpoint, AccountReference, ContainerClient, CosmosClient, CosmosClientBuilder,
    CosmosError, CosmosRuntimeBuilder, CosmosStatus, RoutingStrategy,
};
use azure_data_cosmos_driver::{
    change_feed::processor::DEFAULT_POLLER_COUNT,
    in_memory_emulator::{
        ConsistencyLevel, ContainerConfig, InMemoryEmulatorHttpClient, VirtualAccountConfig,
        VirtualRegion,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    num::NonZeroU32,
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

async fn setup_multi_partition_harness(partition_count: u32) -> TestHarness {
    let config = VirtualAccountConfig::new(vec![VirtualRegion::new(
        "East US",
        azure_core::http::Url::parse(EMULATOR_URL).unwrap(),
    )])
    .unwrap()
    .with_consistency(ConsistencyLevel::Session);

    let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
    let store = emulator.store();
    store.create_database(DB_NAME);
    store.create_container_with_config(
        DB_NAME,
        SOURCE_CONTAINER,
        serde_json::from_value(serde_json::json!({
            "paths": ["/pk"],
            "kind": "Hash",
            "version": 2
        }))
        .unwrap(),
        ContainerConfig::default().with_partition_count(partition_count),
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

async fn write_orders_across_pks(container: &ContainerClient, start_seq: u64, count: u64) {
    for i in 0..count {
        let seq = start_seq + i;
        let doc = OrderDoc {
            id: format!("order-{seq}"),
            pk: format!("pk-{seq}"),
            seq,
        };
        container
            .create_item(&doc.pk, &doc.id, &doc, None)
            .await
            .expect("create_item succeeds");
    }
}

/// MW-PAR-01: 4 owned leases execute simultaneously (4-party barrier passes)
/// while batches within each individual lease arrive serially and monotonically.
#[tokio::test]
async fn parallel_callbacks_run_simultaneously_across_leases_and_serially_per_lease() {
    let harness = setup_multi_partition_harness(4).await;
    // Write 40 distinct PKs so every one of the 4 physical partitions receives multiple items.
    write_orders_across_pks(&harness.monitored, 1, 40).await;

    let barrier = Arc::new(tokio::sync::Barrier::new(4));
    let barrier_passed = Arc::new(AtomicBool::new(false));
    let seen_first_batch = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let active_per_lease = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let per_lease_seqs = Arc::new(Mutex::new(BTreeMap::<String, Vec<u64>>::new()));
    let total_seen = Arc::new(Mutex::new(BTreeSet::<u64>::new()));

    let barrier_cb = Arc::clone(&barrier);
    let barrier_passed_cb = Arc::clone(&barrier_passed);
    let seen_first_cb = Arc::clone(&seen_first_batch);
    let active_per_lease_cb = Arc::clone(&active_per_lease);
    let per_lease_seqs_cb = Arc::clone(&per_lease_seqs);
    let total_seen_cb = Arc::clone(&total_seen);

    let processor = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.leases.clone()),
        "par-01-wl",
        "worker-par-01",
        ChangeFeedMode::LatestVersion,
        move |ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<OrderDoc>>| {
            let barrier = Arc::clone(&barrier_cb);
            let barrier_passed = Arc::clone(&barrier_passed_cb);
            let seen_first = Arc::clone(&seen_first_cb);
            let active_per_lease = Arc::clone(&active_per_lease_cb);
            let per_lease_seqs = Arc::clone(&per_lease_seqs_cb);
            let total_seen = Arc::clone(&total_seen_cb);
            async move {
                let token = ctx.lease_token().to_owned();
                {
                    let mut guard = active_per_lease.lock().unwrap();
                    let count = guard.entry(token.clone()).or_insert(0);
                    *count += 1;
                    assert_eq!(
                        *count, 1,
                        "lease {token} must never have >1 callback in flight simultaneously"
                    );
                }

                let is_first = seen_first.lock().unwrap().insert(token.clone());
                if is_first {
                    let res = barrier.wait().await;
                    if res.is_leader() {
                        barrier_passed.store(true, Ordering::SeqCst);
                    }
                }

                {
                    let mut seq_guard = per_lease_seqs.lock().unwrap();
                    let entry = seq_guard.entry(token.clone()).or_default();
                    let mut seen_guard = total_seen.lock().unwrap();
                    for item in items {
                        if let Some(doc) = item.current() {
                            if let Some(&prev) = entry.last() {
                                assert!(
                                    doc.seq > prev,
                                    "lease {token} delivered out-of-order seq {} after {prev}",
                                    doc.seq
                                );
                            }
                            entry.push(doc.seq);
                            seen_guard.insert(doc.seq);
                        }
                    }
                }

                let mut guard = active_per_lease.lock().unwrap();
                *guard.get_mut(&token).unwrap() -= 1;
                Ok(())
            }
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_max_item_count(MaxItemCountHint::Limit(NonZeroU32::new(1).unwrap()))
    .with_feed_poll_delay(Duration::from_millis(25))
    .build()
    .unwrap();

    processor.start().await.expect("start succeeds");
    assert!(
        wait_until(Duration::from_secs(15), || {
            barrier_passed.load(Ordering::SeqCst) && total_seen.lock().unwrap().len() == 40
        })
        .await,
        "4-party barrier must release and all 40 items must arrive (barrier={}, seen={})",
        barrier_passed.load(Ordering::SeqCst),
        total_seen.lock().unwrap().len()
    );
    processor.stop().await.expect("clean stop");
    assert!(!processor.is_started());
    assert!(
        active_per_lease.lock().unwrap().values().all(|&c| c == 0),
        "zero callbacks may remain active after stop()"
    );
}

/// MW-PAR-02: 20 hot leases with blocked callbacks stay strictly bounded by K
/// (`in_flight <= K` and zero additional source polls while all K permits are
/// held by `BatchAckHandle`, proving total active + buffered pages <= K).
#[tokio::test]
async fn slow_callbacks_apply_backpressure_and_bound_ram_to_k_pages() {
    let harness = setup_multi_partition_harness(20).await;
    // Write 120 distinct PKs so all 20 physical partitions are hot.
    write_orders_across_pks(&harness.monitored, 1, 120).await;

    let release = Arc::new(tokio::sync::Notify::new());
    let released = Arc::new(AtomicBool::new(false));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak_in_flight = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(BTreeSet::<u64>::new()));

    let release_cb = Arc::clone(&release);
    let released_cb = Arc::clone(&released);
    let in_flight_cb = Arc::clone(&in_flight);
    let peak_cb = Arc::clone(&peak_in_flight);
    let seen_cb = Arc::clone(&seen);

    let processor = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.leases.clone()),
        "par-02-wl",
        "worker-par-02",
        ChangeFeedMode::LatestVersion,
        move |_ctx, items: Vec<ChangeFeedItem<OrderDoc>>| {
            let release = Arc::clone(&release_cb);
            let released = Arc::clone(&released_cb);
            let in_flight = Arc::clone(&in_flight_cb);
            let peak = Arc::clone(&peak_cb);
            let seen = Arc::clone(&seen_cb);
            async move {
                let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(cur, Ordering::SeqCst);
                while !released.load(Ordering::SeqCst) {
                    release.notified().await;
                }
                {
                    let mut guard = seen.lock().unwrap();
                    for item in items {
                        if let Some(doc) = item.current() {
                            guard.insert(doc.seq);
                        }
                    }
                }
                in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            }
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(Duration::from_millis(25))
    .build()
    .unwrap();

    processor.start().await.expect("start succeeds");
    assert!(
        wait_until(Duration::from_secs(10), || {
            in_flight.load(Ordering::SeqCst) == DEFAULT_POLLER_COUNT
        })
        .await,
        "expected concurrent callbacks to saturate at K={DEFAULT_POLLER_COUNT}, got {}",
        in_flight.load(Ordering::SeqCst)
    );

    // Give pollers a brief window to confirm they stay backpressured and issue
    // zero additional source polls while all K BatchAckHandle permits are held.
    let polls_at_saturation = harness.monitored_handler.count();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(in_flight.load(Ordering::SeqCst), DEFAULT_POLLER_COUNT);
    assert_eq!(
        harness.monitored_handler.count(),
        polls_at_saturation,
        "driver pollers must pause once K={DEFAULT_POLLER_COUNT} callbacks hold all K permits (0 buffered pages beyond K)"
    );
    assert!(
        peak_in_flight.load(Ordering::SeqCst) <= DEFAULT_POLLER_COUNT,
        "peak concurrent callbacks {} exceeded K={DEFAULT_POLLER_COUNT}",
        peak_in_flight.load(Ordering::SeqCst)
    );

    // Release blocked callbacks and verify all 120 items drain cleanly.
    released.store(true, Ordering::SeqCst);
    release.notify_waiters();
    assert!(
        wait_until(Duration::from_secs(15), || {
            seen.lock().unwrap().len() == 120
        })
        .await,
        "expected all 120 items to drain, got {}",
        seen.lock().unwrap().len()
    );
    processor.stop().await.expect("clean stop");
    assert_eq!(in_flight.load(Ordering::SeqCst), 0);
    assert!(!processor.is_started());
}

/// MW-PAR-03: Sync panic, async panic, and handler Err on one lease isolate
/// failure to that lease while peer leases keep delivering without permit leaks.
#[tokio::test]
async fn callback_panic_or_error_isolates_faulted_lease_without_stalling_peers() {
    let harness = setup_multi_partition_harness(4).await;
    write_orders_across_pks(&harness.monitored, 1, 32).await;

    let faulted_lease = Arc::new(Mutex::new(Option::<String>::None));
    let fault_attempts = Arc::new(AtomicUsize::new(0));
    let peer_delivered_before_recovery = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(BTreeSet::<u64>::new()));
    let error_events = Arc::new(AtomicUsize::new(0));

    let faulted_cb = Arc::clone(&faulted_lease);
    let attempts_cb = Arc::clone(&fault_attempts);
    let peer_cb = Arc::clone(&peer_delivered_before_recovery);
    let seen_cb = Arc::clone(&seen);
    let error_events_cb = Arc::clone(&error_events);

    let processor = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.leases.clone()),
        "par-03-wl",
        "worker-par-03",
        ChangeFeedMode::LatestVersion,
        move |ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<OrderDoc>>| {
            let token = ctx.lease_token().to_owned();
            let is_faulted = {
                let mut g = faulted_cb.lock().unwrap();
                *g.get_or_insert_with(|| token.clone()) == token
            };
            if is_faulted {
                let attempt = attempts_cb.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    panic!("sync panic on faulted lease");
                }
                let seen = Arc::clone(&seen_cb);
                return Box::pin(async move {
                    if attempt == 1 {
                        panic!("async panic on faulted lease");
                    }
                    if attempt == 2 {
                        return Err(CosmosError::builder()
                            .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                            .with_message("transient handler failure on faulted lease")
                            .build());
                    }
                    let mut g = seen.lock().unwrap();
                    for item in items {
                        if let Some(doc) = item.current() {
                            g.insert(doc.seq);
                        }
                    }
                    Ok(())
                })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>;
            }

            let seen = Arc::clone(&seen_cb);
            let attempts = Arc::clone(&attempts_cb);
            let peer_before = Arc::clone(&peer_cb);
            Box::pin(async move {
                if attempts.load(Ordering::SeqCst) < 4 {
                    peer_before.fetch_add(items.len(), Ordering::SeqCst);
                }
                let mut g = seen.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        g.insert(doc.seq);
                    }
                }
                Ok(())
            }) as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(Duration::from_millis(80))
    .with_error_handler(move |_lease, _err| {
        error_events_cb.fetch_add(1, Ordering::SeqCst);
    })
    .build()
    .unwrap();

    processor.start().await.expect("start succeeds");
    assert!(
        wait_until(Duration::from_secs(15), || {
            seen.lock().unwrap().len() == 32 && fault_attempts.load(Ordering::SeqCst) >= 4
        })
        .await,
        "all 32 items including replayed faulted lease must succeed (seen={}, attempts={})",
        seen.lock().unwrap().len(),
        fault_attempts.load(Ordering::SeqCst)
    );
    assert!(
        peer_delivered_before_recovery.load(Ordering::SeqCst) > 0,
        "peer leases must continue delivering while faulted lease retries"
    );
    processor.stop().await.expect("clean stop");
    assert!(
        error_events.load(Ordering::SeqCst) >= 3,
        "error_handler must receive notifications for sync panic, async panic, and handler Err"
    );
    assert!(!processor.is_started());
}

/// MW-PAR-04: Mid-callback lease steal causes the victim's `ack()` to no-op
/// cleanly without mutating the thief's lease while peer callbacks continue.
#[tokio::test]
async fn mid_callback_lease_steal_noops_ack_without_affecting_peer_callbacks() {
    type MemoryRecordMap = HashMap<(String, String), (Vec<u8>, String)>;

    #[derive(Default)]
    struct StealableMemoryStore {
        records: Mutex<MemoryRecordMap>,
        next_etag: AtomicUsize,
    }

    impl StealableMemoryStore {
        fn force_steal(&self, lease_id: &str, new_owner: &str) -> String {
            let mut guard = self.records.lock().unwrap();
            let entry = guard
                .iter_mut()
                .find(|((_, id), _)| id == lease_id)
                .expect("target lease exists")
                .1;
            let mut doc: serde_json::Value = serde_json::from_slice(&entry.0).unwrap();
            doc["owner"] = serde_json::Value::String(new_owner.to_owned());
            entry.0 = serde_json::to_vec(&doc).unwrap();
            let thief_etag = format!("thief-{}", self.next_etag.fetch_add(1, Ordering::SeqCst));
            entry.1 = thief_etag.clone();
            thief_etag
        }

        fn current_etag_and_owner(&self, lease_id: &str) -> (String, Option<String>) {
            let guard = self.records.lock().unwrap();
            let (payload, etag) = guard
                .iter()
                .find(|((_, id), _)| id == lease_id)
                .expect("target lease exists")
                .1;
            let doc: serde_json::Value = serde_json::from_slice(payload).unwrap();
            (etag.clone(), doc["owner"].as_str().map(ToOwned::to_owned))
        }
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for StealableMemoryStore {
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

    let harness = setup_multi_partition_harness(4).await;
    write_orders_across_pks(&harness.monitored, 1, 32).await;

    let store = Arc::new(StealableMemoryStore::default());
    let stolen_lease = Arc::new(Mutex::new(Option::<String>::None));
    let victim_entered = Arc::new(tokio::sync::Notify::new());
    let victim_release = Arc::new(tokio::sync::Notify::new());
    let peer_leases_seen = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let owned_leases = Arc::new(Mutex::new(BTreeSet::<String>::new()));

    let stolen_cb = Arc::clone(&stolen_lease);
    let entered_cb = Arc::clone(&victim_entered);
    let release_cb = Arc::clone(&victim_release);
    let peers_cb = Arc::clone(&peer_leases_seen);
    let owned_acq = Arc::clone(&owned_leases);
    let owned_rel = Arc::clone(&owned_leases);

    let processor = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::custom(store.clone()),
        "par-04-wl",
        "worker-victim",
        ChangeFeedMode::LatestVersion,
        move |ctx: ChangeFeedProcessorContext, _items: Vec<ChangeFeedItem<OrderDoc>>| {
            let stolen = Arc::clone(&stolen_cb);
            let entered = Arc::clone(&entered_cb);
            let release = Arc::clone(&release_cb);
            let peers = Arc::clone(&peers_cb);
            async move {
                let token = ctx.lease_token().to_owned();
                let is_victim = {
                    let mut g = stolen.lock().unwrap();
                    *g.get_or_insert_with(|| token.clone()) == token
                };
                if is_victim {
                    entered.notify_one();
                    release.notified().await;
                } else {
                    peers.lock().unwrap().insert(token);
                }
                Ok(())
            }
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(25))
    .with_lease_acquired_handler(move |token| {
        owned_acq.lock().unwrap().insert(token.to_owned());
    })
    .with_lease_released_handler(move |token| {
        owned_rel.lock().unwrap().remove(token);
    })
    .build()
    .unwrap();

    processor.start().await.expect("start succeeds");
    tokio::time::timeout(Duration::from_secs(10), victim_entered.notified())
        .await
        .expect("victim callback entered");

    // Peer leases deliver concurrently while victim is blocked.
    assert!(
        wait_until(Duration::from_secs(10), || {
            peer_leases_seen.lock().unwrap().len() == 3
        })
        .await,
        "all 3 peer leases must run concurrently while victim is blocked"
    );

    // Externally steal the victim lease mid-callback.
    let victim_id = stolen_lease.lock().unwrap().clone().unwrap();
    let thief_etag = store.force_steal(&victim_id, "worker-thief");

    // Release victim callback: its Eager ack() hits 412 -> LeaseLost without mutating thief's lease!
    victim_release.notify_one();
    assert!(
        wait_until(Duration::from_secs(10), || {
            !owned_leases.lock().unwrap().contains(&victim_id)
        })
        .await,
        "victim lease must exit cleanly and fire lease_released_handler after mid-callback steal"
    );

    let (etag_after, owner_after) = store.current_etag_and_owner(&victim_id);
    assert_eq!(
        etag_after, thief_etag,
        "victim ack must never overwrite thief ETag"
    );
    assert_eq!(owner_after.as_deref(), Some("worker-thief"));
    assert_eq!(owned_leases.lock().unwrap().len(), 3);

    processor.stop().await.expect("clean stop");
    assert_eq!(owned_leases.lock().unwrap().len(), 0);
}

/// MW-PAR-05: `stop()` cancels and joins all in-flight parallel callbacks before
/// returning, with 0 post-stop executions and 0 checkpoint advance for cancelled batches.
#[tokio::test]
async fn stop_cancels_and_joins_all_in_flight_parallel_callbacks_before_release() {
    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let harness = setup_multi_partition_harness(4).await;
    write_orders_across_pks(&harness.monitored, 1, 24).await;

    let entered_count = Arc::new(AtomicUsize::new(0));
    let dropped_count = Arc::new(AtomicUsize::new(0));
    let stopped_flag = Arc::new(AtomicBool::new(false));
    let post_stop_calls = Arc::new(AtomicUsize::new(0));

    let entered_cb = Arc::clone(&entered_count);
    let dropped_cb = Arc::clone(&dropped_count);
    let stopped_cb = Arc::clone(&stopped_flag);
    let post_stop_cb = Arc::clone(&post_stop_calls);

    let processor = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.leases.clone()),
        "par-05-wl",
        "worker-par-05",
        ChangeFeedMode::LatestVersion,
        move |_ctx, _items: Vec<ChangeFeedItem<OrderDoc>>| {
            let entered = Arc::clone(&entered_cb);
            let dropped = Arc::clone(&dropped_cb);
            let stopped = Arc::clone(&stopped_cb);
            let post_stop = Arc::clone(&post_stop_cb);
            async move {
                if stopped.load(Ordering::SeqCst) {
                    post_stop.fetch_add(1, Ordering::SeqCst);
                }
                let _guard = DropCounter(dropped);
                entered.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
                Ok(())
            }
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(25))
    .build()
    .unwrap();

    processor.start().await.expect("start succeeds");
    assert!(
        wait_until(Duration::from_secs(10), || {
            entered_count.load(Ordering::SeqCst) == 4 && dropped_count.load(Ordering::SeqCst) == 0
        })
        .await,
        "all 4 callbacks must be blocked in flight (entered={}, dropped={})",
        entered_count.load(Ordering::SeqCst),
        dropped_count.load(Ordering::SeqCst)
    );

    processor
        .stop()
        .await
        .expect("stop cancels and joins all 4 callbacks");
    stopped_flag.store(true, Ordering::SeqCst);

    assert_eq!(
        dropped_count.load(Ordering::SeqCst),
        4,
        "all 4 in-flight callbacks must be cancelled and joined before stop() returns"
    );
    assert!(!processor.is_started());
    assert_eq!(post_stop_calls.load(Ordering::SeqCst), 0);

    // Restart with a fresh processor on the same workload: all 24 items must still
    // be delivered because none of the 4 cancelled batches advanced progress.
    let replayed = Arc::new(Mutex::new(BTreeSet::<u64>::new()));
    let replayed_cb = Arc::clone(&replayed);
    let recovery = ChangeFeedProcessorBuilder::new(
        harness.monitored.clone(),
        LeaseStoreOptions::cosmos_db(harness.leases.clone()),
        "par-05-wl",
        "worker-par-05-recovery",
        ChangeFeedMode::LatestVersion,
        move |_ctx, items: Vec<ChangeFeedItem<OrderDoc>>| {
            let replayed = Arc::clone(&replayed_cb);
            async move {
                let mut g = replayed.lock().unwrap();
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
    .with_feed_poll_delay(Duration::from_millis(25))
    .build()
    .unwrap();

    recovery.start().await.expect("recovery start succeeds");
    assert!(
        wait_until(Duration::from_secs(15), || {
            replayed.lock().unwrap().len() == 24
        })
        .await,
        "all 24 cancelled items must replay after stop(), got {}",
        replayed.lock().unwrap().len()
    );
    recovery.stop().await.expect("recovery stop succeeds");
}
