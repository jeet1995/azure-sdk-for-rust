// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Wire-level and OCC contract tests for [`CosmosDbLeaseStore`] against the
//! in-memory emulator (`E-WIRE-01..04`, `E-WIRE-07`).

use azure_core::http::Url;
use azure_data_cosmos_driver::{
    change_feed::processor::{
        ChangeFeedLeaseStore, ConditionalOutcome, CosmosDbLeaseStore, CreateOutcome,
        LeaseStoreContext,
    },
    fault_injection::{
        FaultInjectionConditionBuilder, FaultInjectionErrorType, FaultInjectionResultBuilder,
        FaultInjectionRule, FaultInjectionRuleBuilder, FaultOperationType,
    },
    in_memory_emulator::{
        ConsistencyLevel, ContainerConfig, InMemoryEmulatorHttpClient, VirtualAccountConfig,
        VirtualRegion,
    },
    models::{
        AccountReference, ContainerReference, CosmosOperation, CosmosRequestHeaders,
        DatabaseReference, FeedRange, OperationType,
    },
    options::{DriverOptions, OperationOptions, ThrottlingRetryOptions},
    transport_observer::{HttpExchange, HttpOutcome, TransportObserver},
    CosmosDriver,
};
use std::sync::{Arc, Mutex};

const GATEWAY_URL: &str = "https://eastus.emulator.local";
const ACCOUNT_KEY: &str = "ZW11bGF0b3Ita2V5";
const DB_NAME: &str = "cfpdb";
const LEASE_COLL: &str = "leases";

#[derive(Debug, Default)]
struct RecordingObserver {
    started: Mutex<Vec<Option<OperationType>>>,
}

impl RecordingObserver {
    fn clear(&self) {
        self.started.lock().unwrap().clear();
    }

    fn count(&self, op: OperationType) -> usize {
        self.started
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| **seen == Some(op))
            .count()
    }
}

impl TransportObserver for RecordingObserver {
    fn on_start(&self, exchange: &HttpExchange) {
        self.started.lock().unwrap().push(exchange.operation_type());
    }

    fn on_complete(&self, _exchange: &HttpExchange, _outcome: &HttpOutcome) {}
}

struct TestEnv {
    driver: Arc<CosmosDriver>,
    container: ContainerReference,
    observer: Arc<RecordingObserver>,
}

async fn setup_env_with_partitions(
    partition_count: u32,
    rules: Vec<Arc<FaultInjectionRule>>,
    operation_options: Option<OperationOptions>,
) -> TestEnv {
    let config = VirtualAccountConfig::new(vec![VirtualRegion::new(
        "East US",
        Url::parse(GATEWAY_URL).unwrap(),
    )])
    .unwrap()
    .with_consistency(ConsistencyLevel::Session);

    let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
    emulator.store().create_database(DB_NAME);
    let container_cfg = ContainerConfig::new()
        .with_partition_count(partition_count)
        .build()
        .expect("valid container config");
    emulator.store().create_container_with_config(
        DB_NAME,
        LEASE_COLL,
        serde_json::from_value(serde_json::json!({
            "paths": ["/id"],
            "kind": "Hash",
            "version": 2
        }))
        .unwrap(),
        container_cfg,
    );

    let runtime = emulator
        .runtime_builder_with_fault_rules(rules)
        .build()
        .await
        .expect("runtime builds");

    let observer = Arc::new(RecordingObserver::default());
    let account = AccountReference::with_account_key(Url::parse(GATEWAY_URL).unwrap(), ACCOUNT_KEY);
    let mut builder = DriverOptions::builder(account)
        .with_transport_observer(Arc::clone(&observer) as Arc<dyn TransportObserver>);
    if let Some(opts) = operation_options {
        builder = builder.with_operation_options(opts);
    }

    let driver = runtime
        .create_driver(builder.build())
        .await
        .expect("driver builds");
    let container = driver
        .resolve_container(DB_NAME, LEASE_COLL, OperationOptions::default())
        .await
        .expect("lease container resolves");
    observer.clear();

    TestEnv {
        driver,
        container,
        observer,
    }
}

async fn setup_env(
    rules: Vec<Arc<FaultInjectionRule>>,
    operation_options: Option<OperationOptions>,
) -> TestEnv {
    setup_env_with_partitions(4, rules, operation_options).await
}

async fn create_container_with_body(
    driver: &CosmosDriver,
    name: &str,
    body: serde_json::Value,
) -> ContainerReference {
    let db = DatabaseReference::from_name(driver.account().clone(), DB_NAME);
    let op = CosmosOperation::create_container(db).with_body(body.to_string().into_bytes());
    driver
        .execute_singleton_operation(op, OperationOptions::default())
        .await
        .expect("create container succeeds");
    driver
        .resolve_container(DB_NAME, name, OperationOptions::default())
        .await
        .expect("created container resolves")
}

// E-WIRE-01: Single-page CosmosDbLeaseStore::list emits exactly 1 query HTTP request
// and returns continuation: None immediately when the query plan drains.
#[tokio::test]
async fn e_wire_01_single_page_list_emits_one_query_and_returns_none_continuation() {
    // 1. Single-partition lease container: 1 Query HTTP request returns all records + continuation: None.
    let env = setup_env_with_partitions(1, vec![], None).await;
    let store = CosmosDbLeaseStore::new(Arc::clone(&env.driver), env.container.clone());
    let ctx = LeaseStoreContext::background();

    for i in 0..3 {
        let payload = format!(r#"{{"record_type":"lease","idx":{i}}}"#);
        let outcome = store
            .create(&ctx, "ns_a", &format!("0{i}-FF"), payload.as_bytes())
            .await
            .expect("create succeeds");
        assert!(matches!(outcome, CreateOutcome::Applied(_)));
    }
    // Seed an unrelated workload to verify workload_key isolation in WHERE clause.
    store
        .create(&ctx, "wk_other", "00-FF", br#"{"record_type":"lease"}"#)
        .await
        .expect("other workload create succeeds");

    env.observer.clear();
    let page = store
        .list(&ctx, "ns_a", None, Some(100))
        .await
        .expect("single-page list succeeds");

    assert_eq!(page.records.len(), 3);
    assert!(
        page.continuation.is_none(),
        "drained single-page list must return continuation: None immediately"
    );
    assert_eq!(
        env.observer.count(OperationType::Query),
        1,
        "single-page list must execute exactly 1 Query HTTP request"
    );
    assert!(
        env.observer.count(OperationType::QueryPlan) <= 1,
        "must not issue a second query-plan round-trip"
    );

    // 2. Multi-page pagination with limit=1 returns every item and terminates without a wasted call.
    let mut collected = Vec::new();
    let mut continuation: Option<String> = None;
    loop {
        let next = store
            .list(&ctx, "ns_a", continuation.as_deref(), Some(1))
            .await
            .expect("paged list succeeds");
        collected.extend(next.records.into_iter().map(|r| r.id));
        continuation = next.continuation;
        if continuation.is_none() {
            break;
        }
    }
    collected.sort();
    assert_eq!(collected, vec!["00-FF", "01-FF", "02-FF"]);

    // 3. Multi-partition lease container (4 physical partitions): draining across all 4
    // partitions issues exactly 4 Query HTTP requests (no wasted 5th drained call).
    let multi_env = setup_env_with_partitions(4, vec![], None).await;
    let multi_store =
        CosmosDbLeaseStore::new(Arc::clone(&multi_env.driver), multi_env.container.clone());
    for i in 0..3 {
        let payload = format!(r#"{{"record_type":"lease","idx":{i}}}"#);
        multi_store
            .create(&ctx, "ns_multi", &format!("0{i}-FF"), payload.as_bytes())
            .await
            .expect("create succeeds");
    }
    multi_env.observer.clear();
    let mut multi_ids = Vec::new();
    let mut cont: Option<String> = None;
    let mut calls = 0usize;
    loop {
        calls += 1;
        let page = multi_store
            .list(&ctx, "ns_multi", cont.as_deref(), Some(100))
            .await
            .expect("multi-partition list succeeds");
        multi_ids.extend(page.records.into_iter().map(|r| r.id));
        cont = page.continuation;
        if cont.is_none() {
            break;
        }
    }
    multi_ids.sort();
    assert_eq!(multi_ids, vec!["00-FF", "01-FF", "02-FF"]);
    assert_eq!(calls, 4);
    assert_eq!(
        multi_env.observer.count(OperationType::Query),
        4,
        "4-partition drain must issue exactly 4 Query requests with no wasted 5th call"
    );

    // 4. limit == Some(0) is rejected with permanent NotApplied 400 BadRequest.
    let zero_err = multi_store
        .list(&ctx, "ns_multi", None, Some(0))
        .await
        .expect_err("limit == Some(0) must be rejected");
    assert!(!zero_err.is_transient());
    assert!(zero_err.is_write_not_applied());
}

// E-WIRE-02: Post-send committed-but-dropped write, 408, and 500 on create/replace/delete
// must NOT retry silently (exact 1 attempt) and must surface transient Unknown error.
#[tokio::test]
async fn e_wire_02_ambiguous_write_failures_do_not_retry_and_surface_unknown() {
    // 1. ResponseTimeoutAfterService on create: emulator commits the record, response is dropped.
    // If the driver silently retried, attempt 2 would get 409 Conflict -> fake AlreadyExists!
    {
        let rule = Arc::new(
            FaultInjectionRuleBuilder::new(
                "create-post-service-timeout",
                FaultInjectionResultBuilder::new()
                    .with_error(FaultInjectionErrorType::ResponseTimeoutAfterService)
                    .build(),
            )
            .with_condition(
                FaultInjectionConditionBuilder::new()
                    .with_operation_type(FaultOperationType::CreateItem)
                    .build(),
            )
            .with_hit_limit(1)
            .build(),
        );

        let env = setup_env(vec![Arc::clone(&rule)], None).await;
        let store = CosmosDbLeaseStore::new(Arc::clone(&env.driver), env.container.clone());
        let ctx = LeaseStoreContext::background();

        let err = store
            .create(&ctx, "ns_drop", "00-FF", br#"{"record_type":"lease"}"#)
            .await
            .expect_err("committed-but-dropped create must return Err, never fake AlreadyExists");
        assert!(err.is_transient());
        assert!(!err.is_write_not_applied());
        assert_eq!(rule.hit_count(), 1);
        assert_eq!(env.observer.count(OperationType::Create), 1);

        // Confirm the write actually committed on the emulator.
        let persisted = store
            .read(&ctx, "ns_drop", "00-FF")
            .await
            .expect("read succeeds");
        assert!(persisted.is_some());
    }

    // 2. ResponseTimeoutAfterService on replace: emulator updates ETag; silent retry would get 412!
    {
        let rule = Arc::new(
            FaultInjectionRuleBuilder::new(
                "replace-post-service-timeout",
                FaultInjectionResultBuilder::new()
                    .with_error(FaultInjectionErrorType::ResponseTimeoutAfterService)
                    .build(),
            )
            .with_condition(
                FaultInjectionConditionBuilder::new()
                    .with_operation_type(FaultOperationType::ReplaceItem)
                    .build(),
            )
            .with_hit_limit(1)
            .build(),
        );

        let env = setup_env(vec![Arc::clone(&rule)], None).await;
        let store = CosmosDbLeaseStore::new(Arc::clone(&env.driver), env.container.clone());
        let ctx = LeaseStoreContext::background();
        let CreateOutcome::Applied(token) = store
            .create(&ctx, "ns_drop", "00-FF", br#"{"v":1}"#)
            .await
            .unwrap()
        else {
            panic!("expected Applied");
        };

        env.observer.clear();
        let err = store
            .replace(&ctx, "ns_drop", "00-FF", &token, br#"{"v":2}"#)
            .await
            .expect_err(
                "committed-but-dropped replace must return Err, never fake ConcurrencyMismatch",
            );
        assert!(err.is_transient());
        assert!(!err.is_write_not_applied());
        assert_eq!(rule.hit_count(), 1);
        assert_eq!(env.observer.count(OperationType::Replace), 1);
    }

    // 3. ResponseTimeoutAfterService on delete: emulator deletes record; silent retry would get 404!
    {
        let rule = Arc::new(
            FaultInjectionRuleBuilder::new(
                "delete-post-service-timeout",
                FaultInjectionResultBuilder::new()
                    .with_error(FaultInjectionErrorType::ResponseTimeoutAfterService)
                    .build(),
            )
            .with_condition(
                FaultInjectionConditionBuilder::new()
                    .with_operation_type(FaultOperationType::DeleteItem)
                    .build(),
            )
            .with_hit_limit(1)
            .build(),
        );

        let env = setup_env(vec![Arc::clone(&rule)], None).await;
        let store = CosmosDbLeaseStore::new(Arc::clone(&env.driver), env.container.clone());
        let ctx = LeaseStoreContext::background();
        let CreateOutcome::Applied(token) = store
            .create(&ctx, "ns_drop", "00-FF", br#"{"v":1}"#)
            .await
            .unwrap()
        else {
            panic!("expected Applied");
        };

        env.observer.clear();
        let err = store
            .delete(&ctx, "ns_drop", "00-FF", &token)
            .await
            .expect_err("committed-but-dropped delete must return Err, never fake NotFound");
        assert!(err.is_transient());
        assert!(!err.is_write_not_applied());
        assert_eq!(rule.hit_count(), 1);
        assert_eq!(env.observer.count(OperationType::Delete), 1);
    }

    // 4. Wire 408 RequestTimeout and 500 InternalServerError also issue exact 1 attempt -> transient Unknown.
    for (label, fault_type) in [
        ("408", FaultInjectionErrorType::Timeout),
        ("500", FaultInjectionErrorType::InternalServerError),
    ] {
        let rule = Arc::new(
            FaultInjectionRuleBuilder::new(
                format!("create-{label}"),
                FaultInjectionResultBuilder::new()
                    .with_error(fault_type)
                    .build(),
            )
            .with_condition(
                FaultInjectionConditionBuilder::new()
                    .with_operation_type(FaultOperationType::CreateItem)
                    .build(),
            )
            .build(),
        );

        let env = setup_env(vec![Arc::clone(&rule)], None).await;
        let store = CosmosDbLeaseStore::new(Arc::clone(&env.driver), env.container.clone());
        let ctx = LeaseStoreContext::background();

        let err = store
            .create(&ctx, "ns_ambig", "00-FF", br#"{"v":1}"#)
            .await
            .expect_err("ambiguous HTTP failure must return Err");
        assert!(err.is_transient(), "{label} must be transient");
        assert!(
            !err.is_write_not_applied(),
            "{label} must have Unknown write outcome"
        );
        assert_eq!(
            env.observer.count(OperationType::Create),
            1,
            "{label} must not retry silently"
        );
    }
}

// E-WIRE-03: 429 and service 503 on lease mutation retry normally and, when exhausted,
// surface transient + write_not_applied.
#[tokio::test]
async fn e_wire_03_429_and_service_503_retry_and_surface_not_applied_when_exhausted() {
    // 429 with bounded driver retries (2 retries = 3 total attempts).
    {
        let rule = Arc::new(
            FaultInjectionRuleBuilder::new(
                "create-429",
                FaultInjectionResultBuilder::new()
                    .with_error(FaultInjectionErrorType::TooManyRequests)
                    .build(),
            )
            .with_condition(
                FaultInjectionConditionBuilder::new()
                    .with_operation_type(FaultOperationType::CreateItem)
                    .build(),
            )
            .build(),
        );

        let mut throttling = ThrottlingRetryOptions::default();
        throttling.max_retry_count = Some(2);
        let mut opts = OperationOptions::default();
        opts.throttling_retry_options = Some(throttling);

        let env = setup_env(vec![Arc::clone(&rule)], Some(opts)).await;
        let store = CosmosDbLeaseStore::new(Arc::clone(&env.driver), env.container.clone());
        let ctx = LeaseStoreContext::background();

        let err = store
            .create(&ctx, "ns_429", "00-FF", br#"{"v":1}"#)
            .await
            .expect_err("exhausted 429 must fail");
        assert!(err.is_transient());
        assert!(err.is_write_not_applied());
        assert!(
            rule.hit_count() > 1,
            "driver must retry 429 on lease mutation, got {} attempt(s)",
            rule.hit_count()
        );
    }

    // Service 503 retries via driver failover policy (if eligible) and preserves NotApplied.
    {
        let rule = Arc::new(
            FaultInjectionRuleBuilder::new(
                "create-503",
                FaultInjectionResultBuilder::new()
                    .with_error(FaultInjectionErrorType::ServiceUnavailable)
                    .build(),
            )
            .with_condition(
                FaultInjectionConditionBuilder::new()
                    .with_operation_type(FaultOperationType::CreateItem)
                    .build(),
            )
            .build(),
        );

        let mut opts = OperationOptions::default();
        opts.max_failover_retry_count = Some(2);
        let env = setup_env(vec![Arc::clone(&rule)], Some(opts)).await;
        let store = CosmosDbLeaseStore::new(Arc::clone(&env.driver), env.container.clone());
        let ctx = LeaseStoreContext::background();

        let err = store
            .create(&ctx, "ns_503", "00-FF", br#"{"v":1}"#)
            .await
            .expect_err("exhausted service 503 must fail");
        assert!(err.is_transient());
        assert!(err.is_write_not_applied());
        assert!(rule.hit_count() >= 1);
    }
}

// E-WIRE-04: Lease container validation rejects positive defaultTtl or non-/id PK
// on both concrete CosmosDbLeaseStore and Arc<dyn ChangeFeedLeaseStore> paths.
#[tokio::test]
async fn e_wire_04_validate_rejects_positive_ttl_and_non_id_pk_on_both_paths() {
    let env = setup_env(vec![], None).await;
    let ctx = LeaseStoreContext::background();

    // Valid containers: absent defaultTtl, null defaultTtl, and -1 defaultTtl with /id PK.
    let valid_default = CosmosDbLeaseStore::new(Arc::clone(&env.driver), env.container.clone());
    valid_default
        .validate(&ctx)
        .await
        .expect("absent defaultTtl passes");

    let ttl_minus_one_ref = create_container_with_body(
        &env.driver,
        "leases_ttl_neg1",
        serde_json::json!({
            "id": "leases_ttl_neg1",
            "partitionKey": { "paths": ["/id"], "kind": "Hash", "version": 2 },
            "defaultTtl": -1
        }),
    )
    .await;
    let ttl_minus_one: Arc<dyn ChangeFeedLeaseStore> = Arc::new(CosmosDbLeaseStore::new(
        Arc::clone(&env.driver),
        ttl_minus_one_ref,
    ));
    ttl_minus_one
        .validate(&ctx)
        .await
        .expect("defaultTtl -1 passes via trait object");

    // Invalid: positive defaultTtl.
    let positive_ttl_ref = create_container_with_body(
        &env.driver,
        "leases_ttl_60",
        serde_json::json!({
            "id": "leases_ttl_60",
            "partitionKey": { "paths": ["/id"], "kind": "Hash", "version": 2 },
            "defaultTtl": 60
        }),
    )
    .await;
    let positive_ttl_store = CosmosDbLeaseStore::new(Arc::clone(&env.driver), positive_ttl_ref);
    let err_direct = positive_ttl_store
        .validate(&ctx)
        .await
        .expect_err("positive defaultTtl must be rejected directly");
    assert!(!err_direct.is_transient());
    assert!(err_direct.is_write_not_applied());

    let positive_ttl_dyn: Arc<dyn ChangeFeedLeaseStore> = Arc::new(positive_ttl_store);
    let err_dyn = positive_ttl_dyn
        .validate(&ctx)
        .await
        .expect_err("positive defaultTtl must be rejected through Arc<dyn ChangeFeedLeaseStore>");
    assert!(!err_dyn.is_transient());
    assert!(err_dyn.is_write_not_applied());

    // Invalid: non-/id partition key.
    let wrong_pk_ref = create_container_with_body(
        &env.driver,
        "leases_wrong_pk",
        serde_json::json!({
            "id": "leases_wrong_pk",
            "partitionKey": { "paths": ["/pk"], "kind": "Hash", "version": 2 }
        }),
    )
    .await;
    let wrong_pk_store = CosmosDbLeaseStore::new(Arc::clone(&env.driver), wrong_pk_ref);
    let err_direct = wrong_pk_store
        .validate(&ctx)
        .await
        .expect_err("non-/id PK must be rejected directly");
    assert!(!err_direct.is_transient());
    assert!(err_direct.is_write_not_applied());

    let wrong_pk_dyn: Arc<dyn ChangeFeedLeaseStore> = Arc::new(wrong_pk_store);
    let err_dyn = wrong_pk_dyn
        .validate(&ctx)
        .await
        .expect_err("non-/id PK must be rejected through Arc<dyn ChangeFeedLeaseStore>");
    assert!(!err_dyn.is_transient());
    assert!(err_dyn.is_write_not_applied());
}

// E-WIRE-07: Readable direct validated IDs (`cfp:<workload_key>:<id>`) + nested JSON payloads
// queryable via SQL, fail-fast invalid ID rejection (zero I/O), and binary payload_b64 fallback.
#[tokio::test]
async fn e_wire_07_readable_json_docs_are_sql_queryable_and_binary_uses_payload_b64() {
    let env = setup_env(vec![], None).await;
    let store = CosmosDbLeaseStore::new(Arc::clone(&env.driver), env.container.clone());
    let ctx = LeaseStoreContext::background();

    let json_payload = serde_json::json!({
        "record_type": "lease",
        "owner": "worker-alpha",
        "last_heartbeat_at": "2026-12-09T20:00:00Z"
    });
    store
        .create(
            &ctx,
            "orders_acct_db_coll",
            "00-80",
            json_payload.to_string().as_bytes(),
        )
        .await
        .expect("JSON create succeeds");

    // Raw SQL query directly against the Cosmos container proves Data Explorer readability.
    let sql_body = serde_json::json!({
        "query": "SELECT c.id, c.recordId, c.payload.owner, c.payload.last_heartbeat_at FROM c WHERE c.id = @id",
        "parameters": [{ "name": "@id", "value": "cfp:orders_acct_db_coll:00-80" }]
    });
    let mut headers = CosmosRequestHeaders::new();
    headers.enable_cross_partition_query = true;
    let query_op = CosmosOperation::query_items(env.container.clone(), Some(FeedRange::full()))
        .with_request_headers(headers)
        .with_body(sql_body.to_string().into_bytes());
    let response = env
        .driver
        .execute_operation(query_op, OperationOptions::default())
        .await
        .expect("raw SQL query succeeds")
        .expect("page returned");
    let envelope: serde_json::Value = response.into_body().into_single().unwrap();
    let rows = envelope["Documents"].as_array().expect("Documents array");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], "cfp:orders_acct_db_coll:00-80");
    assert_eq!(rows[0]["recordId"], "00-80");
    assert_eq!(rows[0]["owner"], "worker-alpha");
    assert_eq!(rows[0]["last_heartbeat_at"], "2026-12-09T20:00:00Z");

    // Invalid ID characters and > 1,023-byte IDs fail fast locally with zero HTTP requests.
    env.observer.clear();
    let oversized_wk = "n".repeat(1020);
    for (wk, id) in [
        ("bad/wk", "00-80"),
        ("bad:wk", "00-80"),
        ("bad?wk", "00-80"),
        (oversized_wk.as_str(), "00-80"),
    ] {
        let err = store
            .create(&ctx, wk, id, br#"{"record_type":"lease"}"#)
            .await
            .expect_err("invalid physical ID must fail fast");
        assert!(!err.is_transient());
        assert!(err.is_write_not_applied());
    }
    assert_eq!(
        env.observer.count(OperationType::Create),
        0,
        "fail-fast ID validation must issue zero HTTP requests"
    );

    // Non-JSON binary, empty, and literal `null` payloads round-trip cleanly via payload_b64.
    let raw_cases: [(&str, &[u8]); 3] = [
        ("bin.1", &[0x00, 0xFF, 0x80, 0x01, 0x7F]),
        ("empty", &[]),
        ("null_literal", b"null"),
    ];
    for (id, expected_bytes) in raw_cases {
        let outcome = store
            .create(&ctx, "ns_bin", id, expected_bytes)
            .await
            .expect("binary create succeeds");
        assert!(matches!(outcome, CreateOutcome::Applied(_)));

        let read_back = store
            .read(&ctx, "ns_bin", id)
            .await
            .expect("binary read succeeds")
            .expect("record exists");
        assert_eq!(read_back.id, id);
        assert_eq!(read_back.payload, expected_bytes);
    }

    let mut listed_records = Vec::new();
    let mut cont: Option<String> = None;
    loop {
        let page = store
            .list(&ctx, "ns_bin", cont.as_deref(), None)
            .await
            .expect("binary list succeeds");
        listed_records.extend(page.records);
        cont = page.continuation;
        if cont.is_none() {
            break;
        }
    }
    assert_eq!(listed_records.len(), 3);
    for (id, expected_bytes) in raw_cases {
        let rec = listed_records
            .iter()
            .find(|r| r.id == id)
            .expect("binary record present in list");
        assert_eq!(rec.payload, expected_bytes);
    }
}

// Full OCC contract coverage: create, AlreadyExists, replace, ConcurrencyMismatch,
// delete, NotFound, read missing -> Ok(None), and special dot-prefixed IDs (.info/.lock).
#[tokio::test]
async fn cosmos_lease_store_occ_contract() {
    let env = setup_env(vec![], None).await;
    let store = CosmosDbLeaseStore::new(Arc::clone(&env.driver), env.container.clone());
    let ctx = LeaseStoreContext::background();

    assert!(store.read(&ctx, "ns", ".info").await.unwrap().is_none());

    let CreateOutcome::Applied(t1) = store
        .create(&ctx, "ns", ".info", br#"{"record_type":"info"}"#)
        .await
        .unwrap()
    else {
        panic!("expected Applied");
    };
    assert!(!t1.trim().is_empty());

    assert_eq!(
        store
            .create(&ctx, "ns", ".info", br#"{"record_type":"info"}"#)
            .await
            .unwrap(),
        CreateOutcome::AlreadyExists
    );

    let ConditionalOutcome::Applied(t2) = store
        .replace(&ctx, "ns", ".info", &t1, br#"{"record_type":"info","v":2}"#)
        .await
        .unwrap()
    else {
        panic!("expected Applied");
    };
    assert_ne!(t1, t2);

    // Stale token on replace and delete returns ConcurrencyMismatch.
    assert_eq!(
        store
            .replace(&ctx, "ns", ".info", &t1, br#"{"record_type":"info","v":3}"#)
            .await
            .unwrap(),
        ConditionalOutcome::ConcurrencyMismatch
    );
    assert_eq!(
        store.delete(&ctx, "ns", ".info", &t1).await.unwrap(),
        ConditionalOutcome::ConcurrencyMismatch
    );

    // Non-existent record returns NotFound (distinct from ConcurrencyMismatch).
    assert_eq!(
        store
            .replace(&ctx, "ns", "missing", &t2, br#"{}"#)
            .await
            .unwrap(),
        ConditionalOutcome::NotFound
    );
    assert_eq!(
        store.delete(&ctx, "ns", "missing", &t2).await.unwrap(),
        ConditionalOutcome::NotFound
    );

    // Matching token deletes cleanly and subsequent read returns Ok(None).
    assert_eq!(
        store.delete(&ctx, "ns", ".info", &t2).await.unwrap(),
        ConditionalOutcome::Applied(())
    );
    assert!(store.read(&ctx, "ns", ".info").await.unwrap().is_none());

    // Blank expected_concurrency_token fails closed before issuing an unguarded write.
    let blank_err = store
        .replace(&ctx, "ns", ".info", "   ", br#"{}"#)
        .await
        .expect_err("blank concurrency token must be rejected");
    assert!(!blank_err.is_transient());
    assert!(blank_err.is_write_not_applied());
}
