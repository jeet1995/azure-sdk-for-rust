// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use azure_core::http::{headers::HeaderName, StatusCode};
use azure_data_cosmos::{
    change_feed::{
        ChangeFeedCheckpointPolicy, ChangeFeedProcessor, ChangeFeedProcessorBuilder,
        ChangeFeedProcessorContext, ChangeFeedProcessorMonitor, LeaseStoreOptions,
    },
    fault_injection::FaultInjectionErrorType,
    models::{ChangeFeedItem, ChangeFeedOperationType, ContainerProperties, TimeToLive},
    options::{ChangeFeedMode, ChangeFeedStartFrom, MaxItemCountHint},
    ContainerClient, CosmosError, CosmosStatus,
};
use cosspec::{
    assert_feed_ranges, assert_items_unordered,
    faults::{self, Op},
    spec_test,
    testdata::Item,
    ExclusiveContainer, ExclusiveDatabase, HttpTap, SpecResult,
};
use futures::{future, Future};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::{NonZeroU32, NonZeroUsize},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::Notify;

async fn create_test_item<T: Serialize>(
    container: &ContainerClient,
    pk: &str,
    id: &str,
    item: &T,
) -> SpecResult {
    let document = serde_json::to_string(item)?;
    container.create_item(pk.to_owned(), id, item, None).await?;
    tracing::info!(
        target: "cosspec::change_feed_processor",
        event = "cosspec.ingest",
        op = "create",
        doc_id = id,
        pk,
        document = %document,
        "ingested test document"
    );
    Ok(())
}

async fn replace_test_item<T: Serialize>(
    container: &ContainerClient,
    pk: &str,
    id: &str,
    item: &T,
) -> SpecResult {
    let document = serde_json::to_string(item)?;
    container
        .replace_item(pk.to_owned(), id, item, None)
        .await?;
    tracing::info!(
        target: "cosspec::change_feed_processor",
        event = "cosspec.ingest",
        op = "replace",
        doc_id = id,
        pk,
        document = %document,
        "ingested test document"
    );
    Ok(())
}

async fn delete_test_item(container: &ContainerClient, pk: &str, id: &str) -> SpecResult {
    container.delete_item(pk.to_owned(), id, None).await?;
    tracing::info!(
        target: "cosspec::change_feed_processor",
        event = "cosspec.ingest",
        op = "delete",
        doc_id = id,
        pk,
        document = "",
        "ingested test document"
    );
    Ok(())
}

fn log_received_item<T: Serialize>(
    ctx: &ChangeFeedProcessorContext,
    item: &ChangeFeedItem<T>,
    doc_id: &str,
) {
    let op = match item.operation_type() {
        Some(ChangeFeedOperationType::Create) => "create",
        Some(ChangeFeedOperationType::Replace) => "replace",
        Some(ChangeFeedOperationType::Delete) => "delete",
        Some(_) => "other",
        None => "current",
    };
    let document = item
        .current()
        .or_else(|| item.previous())
        .and_then(|doc| serde_json::to_string(doc).ok())
        .unwrap_or_default();
    tracing::info!(
        target: "cosspec::change_feed_processor",
        event = "cosspec.handler",
        lease_token = %ctx.lease_token(),
        op,
        doc_id,
        document = %document,
        "handler received change feed item"
    );
}

fn log_received_items(ctx: &ChangeFeedProcessorContext, items: &[ChangeFeedItem<Item>]) {
    for item in items {
        let doc_id = item
            .current()
            .map(|doc| doc.id.as_str())
            .or_else(|| item.metadata().and_then(|m| m.id()))
            .or_else(|| item.previous().map(|doc| doc.id.as_str()))
            .unwrap_or("");
        log_received_item(ctx, item, doc_id);
    }
}

type ItemMap = BTreeMap<String, Item>;

async fn write_items(
    container: &ContainerClient,
    prefix: &str,
    count: usize,
) -> SpecResult<ItemMap> {
    let mut ingested = ItemMap::new();
    for i in 0..count {
        let id = format!("{prefix}-{i}");
        let pk = format!("pk-{}", i % 8);
        let item = Item::new(&id, &pk, i as i64);
        create_test_item(container, &pk, &id, &item).await?;
        ingested.insert(id, item);
    }
    Ok(ingested)
}

async fn wait_for(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if predicate() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    predicate()
}

type HandlerFuture = std::pin::Pin<Box<dyn Future<Output = azure_data_cosmos::Result<()>> + Send>>;

/// Collects every `Item` delivered to a CFP batch handler while emitting
/// structured `cosspec.handler` logs, supporting both strict zero-duplicate
/// checks (`all_deliveries`) and at-least-once latest-state checks (`latest_by_id`).
#[derive(Clone, Default)]
struct ReceivedItems {
    deliveries: Arc<Mutex<Vec<Item>>>,
}

impl ReceivedItems {
    fn new() -> Self {
        Self::default()
    }

    fn handler(
        &self,
    ) -> impl Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<Item>>) -> HandlerFuture
           + Send
           + Sync
           + 'static {
        let deliveries = Arc::clone(&self.deliveries);
        move |ctx, items: Vec<ChangeFeedItem<Item>>| {
            let deliveries = Arc::clone(&deliveries);
            Box::pin(async move {
                log_received_items(&ctx, &items);
                let mut guard = deliveries.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        guard.push(doc.clone());
                    }
                }
                Ok(())
            })
        }
    }

    fn all_deliveries(&self) -> Vec<Item> {
        self.deliveries.lock().unwrap().clone()
    }

    fn latest_by_id(&self) -> ItemMap {
        let guard = self.deliveries.lock().unwrap();
        let mut by_id = ItemMap::new();
        for item in guard.iter() {
            by_id.insert(item.id.clone(), item.clone());
        }
        by_id
    }

    async fn wait_for_exact(&self, timeout: Duration, expected: &ItemMap) -> bool {
        let mut expected_sorted: Vec<Item> = expected.values().cloned().collect();
        expected_sorted.sort();
        wait_for(timeout, || {
            let mut actual = self.all_deliveries();
            actual.sort();
            actual == expected_sorted
        })
        .await
    }

    async fn wait_for_exact_and_304(
        &self,
        timeout: Duration,
        expected: &ItemMap,
        tap: &HttpTap,
        monitored_name: &str,
    ) -> bool {
        let mut expected_sorted: Vec<Item> = expected.values().cloned().collect();
        expected_sorted.sort();
        wait_for(timeout, || {
            let mut actual = self.all_deliveries();
            actual.sort();
            actual == expected_sorted && has_change_feed_304_after_last_200(tap, monitored_name)
        })
        .await
    }

    async fn wait_for_latest(&self, timeout: Duration, expected: &ItemMap) -> bool {
        wait_for(timeout, || self.latest_by_id() == *expected).await
    }
}

#[derive(Clone, Default)]
struct OwnedLeaseTracker {
    owned: Arc<Mutex<BTreeSet<String>>>,
    acquired_events: Arc<AtomicUsize>,
    released_events: Arc<AtomicUsize>,
}

impl OwnedLeaseTracker {
    fn on_acquired(&self) -> impl Fn(&str) + Send + Sync + 'static {
        let owned = Arc::clone(&self.owned);
        let acquired = Arc::clone(&self.acquired_events);
        move |lease_token: &str| {
            owned.lock().unwrap().insert(lease_token.to_owned());
            acquired.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn on_released(&self) -> impl Fn(&str) + Send + Sync + 'static {
        let owned = Arc::clone(&self.owned);
        let released = Arc::clone(&self.released_events);
        move |lease_token: &str| {
            owned.lock().unwrap().remove(lease_token);
            released.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn owned_count(&self) -> usize {
        self.owned.lock().unwrap().len()
    }

    fn acquired_events(&self) -> usize {
        self.acquired_events.load(Ordering::SeqCst)
    }

    fn released_events(&self) -> usize {
        self.released_events.load(Ordering::SeqCst)
    }
}

/// Returns `true` when `HttpTap` recorded a `304 Not Modified` change feed poll
/// strictly after the latest `200 OK` change feed poll on `container_name`,
/// proving the previous batch was acknowledged and re-enqueued.
fn has_change_feed_304_after_last_200(tap: &HttpTap, container_name: &str) -> bool {
    let recs = requests_targeting_container(tap, container_name);
    let last_200 = recs
        .iter()
        .rposition(|r| r.is("ChangeFeedItem") && r.status() == Some(200));
    let last_304 = recs
        .iter()
        .rposition(|r| r.is("ChangeFeedItem") && r.status() == Some(304));
    matches!((last_200, last_304), (Some(i200), Some(i304)) if i304 > i200)
}

async fn wait_for_caught_up(
    timeout: Duration,
    monitor: &ChangeFeedProcessorMonitor,
) -> SpecResult<bool> {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if let Ok(lag) = monitor.estimate_lag().await {
            if !lag.partitions().is_empty() && lag.total_estimated_lag() == 0 {
                return Ok(true);
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let lag = monitor.estimate_lag().await?;
    Ok(!lag.partitions().is_empty() && lag.total_estimated_lag() == 0)
}

fn requests_targeting_container(
    tap: &HttpTap,
    container_name: &str,
) -> Vec<cosspec::http_tap::HttpRecord> {
    let needle = format!("/colls/{container_name}");
    tap.records()
        .into_iter()
        .filter(|r| r.url.contains(&needle))
        .collect()
}

fn container_ops(
    tap: &HttpTap,
    container_name: &str,
    operation: &str,
) -> Vec<cosspec::http_tap::HttpRecord> {
    requests_targeting_container(tap, container_name)
        .into_iter()
        .filter(|r| r.is(operation))
        .collect()
}

macro_rules! assert_lease_replaces {
    ($tap:expr, $leases:expr, $expected:expr, $($msg:tt)+) => {{
        let replaces = container_ops(&$tap, $leases.name(), "ReplaceItem");
        assert_eq!(replaces.len(), $expected, $($msg)+);
    }};
}

fn union_items(maps: impl IntoIterator<Item = ItemMap>) -> ItemMap {
    let mut merged = ItemMap::new();
    for map in maps {
        merged.extend(map);
    }
    merged
}

fn assert_two_child_leases_tile_full_keyspace(
    states: &[azure_data_cosmos::change_feed::ChangeFeedLeaseState],
) {
    assert_eq!(
        states.len(),
        2,
        "parent must be deleted leaving exactly 2 child leases, got {:?}",
        states.iter().map(|s| s.lease_token()).collect::<Vec<_>>()
    );
    let mut bounds: Vec<(&str, &str)> = states
        .iter()
        .map(|s| {
            let token = s.lease_token();
            assert_ne!(token, "-FF", "split parent lease '-FF' must be deleted");
            token
                .split_once('-')
                .expect("lease token must have canonical '<min>-<max>' format")
        })
        .collect();
    bounds.sort_by(|a, b| a.0.cmp(b.0));
    assert_eq!(
        bounds[0].0, "",
        "first child lease must start at MIN (''), got {bounds:?}"
    );
    assert!(
        !bounds[0].1.is_empty() && bounds[0].1 != "FF",
        "split boundary must lie strictly between '' and 'FF', got {bounds:?}"
    );
    assert_eq!(
        bounds[0].1, bounds[1].0,
        "surviving child leases must be adjacent with no gap or overlap, got {bounds:?}"
    );
    assert_eq!(
        bounds[1].1, "FF",
        "second child lease must end at MAX ('FF'), got {bounds:?}"
    );
}

fn strip_cosmos_system_fields(doc: &mut serde_json::Value) {
    if let Some(obj) = doc.as_object_mut() {
        for key in ["_rid", "_self", "_etag", "_attachments", "_ts"] {
            obj.remove(key);
        }
    }
}

/// Verifies default Deferred checkpointing flushes atomically on `stop()` with zero replay (`E-CORE-01`, `E-WIRE-06`).
///
/// 1. Wave 1 establishes the initial baseline checkpoint and delivers every exact item once.
/// 2. Subsequent Wave 1b items are delivered into memory with zero lease `ReplaceItem` writes before `stop()`.
/// 3. `stop()` executes exactly 1 atomic Flush+Release `ReplaceItem` per lease, persisting the checkpoint and clearing `owner`.
/// 4. Restarting delivers only post-stop Wave 2 items once with zero Wave 1 / Wave 1b replay.
#[spec_test]
pub async fn deferred_multi_wave_flushes_atomically_on_stop_without_replay(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let ingested_wave1 = write_items(monitored.client(), "wave1", 4).await?;

    let wave1_received = ReceivedItems::new();
    let processor1 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-deferred-wl",
        "worker-1",
        ChangeFeedMode::LatestVersion,
        wave1_received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-deferred-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Wave 1 establishes the baseline checkpoint and delivers every exact item once.
    processor1.start().await?;
    assert!(
        wave1_received
            .wait_for_exact(Duration::from_secs(15), &ingested_wave1)
            .await,
        "wave 1 items did not converge, got {:?}",
        wave1_received.all_deliveries()
    );
    assert_items_unordered!(
        wave1_received.all_deliveries(),
        ingested_wave1.values().cloned()
    );
    assert!(
        wait_for_caught_up(Duration::from_secs(15), &monitor).await?,
        "wave 1 baseline checkpoint must persist before wave 1b"
    );

    // Invariant 2: Wave 1b items are delivered into memory with zero lease ReplaceItem writes before stop().
    tap.clear();
    let ingested_wave1b = write_items(monitored.client(), "wave1b", 3).await?;
    let ingested_wave1_all = union_items([ingested_wave1, ingested_wave1b]);
    assert!(
        wave1_received
            .wait_for_exact_and_304(
                Duration::from_secs(15),
                &ingested_wave1_all,
                &tap,
                monitored.name(),
            )
            .await,
        "wave 1b items did not converge in Deferred memory, got {:?}",
        wave1_received.all_deliveries()
    );
    assert_items_unordered!(
        wave1_received.all_deliveries(),
        ingested_wave1_all.values().cloned()
    );
    assert_lease_replaces!(
        tap,
        leases,
        0,
        "Deferred mode must not persist wave 1b before max_interval/stop()"
    );

    // Invariant 3: stop() performs exactly 1 atomic Flush+Release ReplaceItem per lease and clears owner.
    tap.clear();
    processor1.stop().await?;
    let expected_leases = monitored.feed_range_count().await?;
    assert_lease_replaces!(
        tap,
        leases,
        expected_leases,
        "E-WIRE-06: stop() must perform exactly 1 atomic Flush+Release replace per lease"
    );
    let post_stop_states = monitor.leases().await?;
    assert!(
        post_stop_states
            .iter()
            .all(|s| s.has_checkpoint() && s.owner().is_none()),
        "stop() must flush checkpoint and clear owner on every lease"
    );

    // Invariant 4: Restarting delivers only post-stop Wave 2 items once with zero Wave 1 replay.
    let ingested_wave2 = write_items(monitored.client(), "wave2", 3).await?;
    let wave2_received = ReceivedItems::new();
    let processor2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-deferred-wl",
        "worker-2",
        ChangeFeedMode::LatestVersion,
        wave2_received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    tap.clear();
    processor2.start().await?;
    assert!(
        wave2_received
            .wait_for_exact_and_304(
                Duration::from_secs(15),
                &ingested_wave2,
                &tap,
                monitored.name(),
            )
            .await,
        "wave 2 items did not converge, got {:?}",
        wave2_received.all_deliveries()
    );
    processor2.stop().await?;
    assert_items_unordered!(
        wave2_received.all_deliveries(),
        ingested_wave2.values().cloned()
    );
    Ok(())
}

/// Verifies `Deferred { max_interval: 3s }` automatically flushes checkpoints while running (`E-CORE-01`).
///
/// 1. Baseline wave establishes the initial persisted checkpoint and delivers every exact item once.
/// 2. Timed wave stays in memory before 3s elapses (zero lease `ReplaceItem` writes and positive persisted lag).
/// 3. Once 3s elapses while still running, an automatic `ReplaceItem` flushes the checkpoint to lag `0` before `stop()`.
/// 4. Restarting delivers only post-stop items once with zero replay of earlier waves.
#[spec_test]
pub async fn deferred_max_interval_flushes_automatically_while_running_without_replay(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let ingested_base = write_items(monitored.client(), "def-base", 2).await?;

    let received1 = ReceivedItems::new();
    let processor1 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-deferred-timed-wl",
        "worker-timed-1",
        ChangeFeedMode::LatestVersion,
        received1.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
        max_interval: Duration::from_secs(3),
    })
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-deferred-timed-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Baseline wave establishes initial persisted checkpoint and delivers every exact item once.
    processor1.start().await?;
    assert!(
        received1
            .wait_for_exact(Duration::from_secs(15), &ingested_base)
            .await,
        "baseline wave did not converge, got {:?}",
        received1.all_deliveries()
    );
    assert_items_unordered!(received1.all_deliveries(), ingested_base.values().cloned());
    assert!(
        wait_for_caught_up(Duration::from_secs(15), &monitor).await?,
        "baseline wave must persist before timed wave"
    );

    // Invariant 2: Timed wave stays in memory before 3s (zero ReplaceItem writes and positive lag).
    tap.clear();
    let write_batch = (0..2).map(|i| {
        let client = monitored.client().clone();
        async move {
            let id = format!("def-timed-{i}");
            let pk = format!("pk-{i}");
            let item = Item::new(&id, &pk, i as i64);
            create_test_item(&client, &pk, &id, &item).await?;
            Ok::<(String, Item), Box<dyn std::error::Error + Send + Sync>>((id, item))
        }
    });
    let ingested_timed: ItemMap = future::try_join_all(write_batch)
        .await?
        .into_iter()
        .collect();
    let ingested_with_timed = union_items([ingested_base, ingested_timed]);
    assert!(
        received1
            .wait_for_exact_and_304(
                Duration::from_secs(15),
                &ingested_with_timed,
                &tap,
                monitored.name(),
            )
            .await,
        "timed wave did not converge into Deferred memory, got {:?}",
        received1.all_deliveries()
    );
    assert_items_unordered!(
        received1.all_deliveries(),
        ingested_with_timed.values().cloned()
    );
    assert_lease_replaces!(
        tap,
        leases,
        0,
        "Deferred progress must stay in memory before 3s max_interval elapses"
    );
    assert!(
        monitor.estimate_lag().await?.total_estimated_lag() > 0,
        "persisted lease checkpoint must still lag before 3s max_interval flush"
    );

    // Invariant 3: Once 3s elapses while still running, automatic ReplaceItem flushes checkpoint to lag 0.
    assert!(
        wait_for(Duration::from_secs(15), || {
            container_ops(&tap, leases.name(), "ReplaceItem")
                .into_iter()
                .any(|r| r.status() == Some(200))
        })
        .await,
        "Deferred checkpoint must automatically flush via ReplaceItem once 3s max_interval elapses"
    );
    assert!(
        wait_for_caught_up(Duration::from_secs(10), &monitor).await?,
        "timed Deferred flush must have persisted def-timed progress before stop()"
    );
    processor1.stop().await?;

    // Invariant 4: Restarting delivers only post-stop items once with zero replay.
    let ingested_after = write_items(monitored.client(), "def-after", 2).await?;
    let received2 = ReceivedItems::new();
    let processor2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-deferred-timed-wl",
        "worker-timed-2",
        ChangeFeedMode::LatestVersion,
        received2.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
        max_interval: Duration::from_secs(3),
    })
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    tap.clear();
    processor2.start().await?;
    assert!(
        received2
            .wait_for_exact_and_304(
                Duration::from_secs(15),
                &ingested_after,
                &tap,
                monitored.name(),
            )
            .await,
        "restarted processor did not deliver post-flush items, got {:?}",
        received2.all_deliveries()
    );
    processor2.stop().await?;
    assert_items_unordered!(received2.all_deliveries(), ingested_after.values().cloned());
    Ok(())
}

/// Verifies Eager checkpointing persists progress immediately before `stop()` (`E-CORE-01`).
///
/// 1. Wave 1 delivers every exact item once and persists checkpoints to the lease store before `stop()`.
/// 2. Restarting delivers only post-stop Wave 2 items once with zero Wave 1 replay.
#[spec_test]
pub async fn eager_multi_wave_persists_before_restart(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ingested_eager1 = write_items(monitored.client(), "eager1", 3).await?;

    let received1 = ReceivedItems::new();
    let p1 = ChangeFeedProcessor::builder(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-eager-wl",
        "worker-1",
        ChangeFeedMode::LatestVersion,
        received1.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-eager-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Wave 1 delivers every exact item once and persists checkpoints before stop().
    p1.start().await?;
    assert!(
        received1
            .wait_for_exact(Duration::from_secs(15), &ingested_eager1)
            .await
    );
    assert!(
        wait_for_caught_up(Duration::from_secs(15), &monitor).await?,
        "Eager mode must persist checkpoint immediately before stop()"
    );
    assert_items_unordered!(
        received1.all_deliveries(),
        ingested_eager1.values().cloned()
    );
    let running_states = monitor.leases().await?;
    assert!(
        !running_states.is_empty() && running_states.iter().all(|s| s.has_checkpoint()),
        "Eager mode must persist checkpoint immediately before stop()"
    );
    p1.stop().await?;

    // Invariant 2: Restarting delivers only post-stop Wave 2 items once with zero Wave 1 replay.
    let ingested_eager2 = write_items(monitored.client(), "eager2", 2).await?;
    let received2 = ReceivedItems::new();
    let p2 = ChangeFeedProcessor::builder(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-eager-wl",
        "worker-2",
        ChangeFeedMode::LatestVersion,
        received2.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    p2.start().await?;
    assert!(
        received2
            .wait_for_exact(Duration::from_secs(15), &ingested_eager2)
            .await
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    p2.stop().await?;
    assert_items_unordered!(
        received2.all_deliveries(),
        ingested_eager2.values().cloned()
    );
    Ok(())
}

/// Verifies pre-start source container recreation refreshes and retains the new RID (`E-CORE-02` Part 1).
///
/// 1. Bootstrap refreshes a stale `ContainerClient` and persists the recreated container's RID in `.info`.
/// 2. Poll 1 delivers every initial item written to the recreated container once.
/// 3. Poll 2 retains the refreshed RID and delivers subsequent writes once.
#[spec_test]
pub async fn recreated_source_container_before_start_uses_refreshed_rid(
    db: ExclusiveDatabase,
) -> SpecResult {
    let source_name = "cfp-recreate-source";
    let lease_name = "cfp-recreate-leases";

    db.client()
        .create_container(ContainerProperties::new(source_name, "/pk".into()), None)
        .await?;
    db.wait_for_container_ready(source_name).await?;
    db.client()
        .create_container(ContainerProperties::new(lease_name, "/id".into()), None)
        .await?;
    db.wait_for_container_ready(lease_name).await?;

    // Obtain a ContainerClient bound to the original container RID, then recreate it.
    let stale_source_client = db.client().container_client(source_name, None).await?;
    let original_props = stale_source_client.read(None).await?.into_model()?;
    let original_rid = original_props
        .system_properties
        .resource_id
        .expect("original container must have a resource_id");
    let lease_client = db.client().container_client(lease_name, None).await?;

    stale_source_client.delete(None).await?;
    db.client()
        .create_container(ContainerProperties::new(source_name, "/pk".into()), None)
        .await?;
    db.wait_for_container_ready(source_name).await?;

    let fresh_source_client = db.client().container_client(source_name, None).await?;
    let fresh_rid = fresh_source_client
        .read(None)
        .await?
        .into_model()?
        .system_properties
        .resource_id
        .expect("recreated container must have a resource_id");
    assert_ne!(
        fresh_rid, original_rid,
        "recreated source container must have a distinct RID"
    );
    let ingested_p1 = write_items(&fresh_source_client, "fresh-p1", 3).await?;

    let received = ReceivedItems::new();
    let processor = ChangeFeedProcessorBuilder::new(
        stale_source_client,
        LeaseStoreOptions::cosmos_db(lease_client.clone()),
        "cfp-recreate-wl",
        "worker-recreate",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    // Invariant 1: Bootstrap refreshes the stale client and persists the recreated container's RID.
    processor.start().await?;
    let mut info_docs = lease_client
        .query_items::<serde_json::Value>(
            "SELECT * FROM c WHERE c.payload.record_type = 'info'",
            azure_data_cosmos::feed::FeedScope::full_container(),
            None,
        )
        .await?;
    let mut persisted_rids = Vec::new();
    while let Some(doc) = futures::TryStreamExt::try_next(&mut info_docs).await? {
        if let Some(rid) = doc
            .pointer("/payload/workload_identity/feed_container_rid")
            .and_then(|v| v.as_str())
        {
            persisted_rids.push(rid.to_owned());
        }
    }
    assert_eq!(
        persisted_rids,
        vec![fresh_rid],
        "bootstrap must refresh and persist the recreated container's RID"
    );

    // Invariant 2: Poll 1 delivers every initial item from the recreated container once.
    assert!(
        received
            .wait_for_exact(Duration::from_secs(15), &ingested_p1)
            .await,
        "Poll 1 must deliver initial items from recreated source container, got {:?}",
        received.all_deliveries()
    );
    assert_items_unordered!(received.all_deliveries(), ingested_p1.values().cloned());

    // Invariant 3: Poll 2 retains the refreshed RID and delivers subsequent writes once.
    let ingested_p2 = write_items(&fresh_source_client, "fresh-p2", 2).await?;
    let ingested_all = union_items([ingested_p1, ingested_p2]);
    assert!(
        received
            .wait_for_exact(Duration::from_secs(15), &ingested_all)
            .await,
        "Poll 2 must retain refreshed RID and deliver subsequent writes, got {:?}",
        received.all_deliveries()
    );
    processor.stop().await?;
    assert_items_unordered!(received.all_deliveries(), ingested_all.values().cloned());
    Ok(())
}

/// Verifies a running processor fails closed when the source container is recreated (`E-CORE-02` Part 2).
///
/// 1. Original container (`gen1`) items are delivered once and checkpointed before recreation.
/// 2. After deleting and recreating the source container with the same name, polls report errors via `error_handler`.
/// 3. Delivered items stay strictly equal to `gen1` (never crossing the RID boundary into `gen2`), and `stop()` exits cleanly.
#[spec_test]
pub async fn recreated_source_container_while_running_fails_closed(
    db: ExclusiveDatabase,
) -> SpecResult {
    let source_name = "cfp-live-recreate-src";
    let lease_name = "cfp-live-recreate-leases";

    db.client()
        .create_container(ContainerProperties::new(source_name, "/pk".into()), None)
        .await?;
    db.wait_for_container_ready(source_name).await?;
    db.client()
        .create_container(ContainerProperties::new(lease_name, "/id".into()), None)
        .await?;
    db.wait_for_container_ready(lease_name).await?;

    let source_client = db.client().container_client(source_name, None).await?;
    let lease_client = db.client().container_client(lease_name, None).await?;
    let ingested_gen1 = write_items(&source_client, "gen1", 2).await?;

    let received = ReceivedItems::new();
    let poll_errors = Arc::new(Mutex::new(Vec::<(Option<String>, StatusCode)>::new()));
    let poll_errors_cb = Arc::clone(&poll_errors);
    let processor = ChangeFeedProcessorBuilder::new(
        source_client.clone(),
        LeaseStoreOptions::cosmos_db(lease_client.clone()),
        "cfp-live-recreate-wl",
        "worker-live-recreate",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_error_handler(move |lease_token, err| {
        poll_errors_cb
            .lock()
            .unwrap()
            .push((lease_token.map(str::to_owned), err.status().status_code()));
    })
    .build()?;

    let monitor = ChangeFeedProcessorMonitor::new(
        source_client.clone(),
        LeaseStoreOptions::cosmos_db(lease_client),
        "cfp-live-recreate-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Original container (gen1) items are delivered once and checkpointed.
    processor.start().await?;
    assert!(
        received
            .wait_for_exact(Duration::from_secs(15), &ingested_gen1)
            .await
    );
    assert_items_unordered!(received.all_deliveries(), ingested_gen1.values().cloned());
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);

    // Delete and recreate the source container with the same name while running.
    source_client.delete(None).await?;
    db.client()
        .create_container(ContainerProperties::new(source_name, "/pk".into()), None)
        .await?;
    db.wait_for_container_ready(source_name).await?;
    let recreated_client = db.client().container_client(source_name, None).await?;
    let _ingested_gen2 = write_items(&recreated_client, "gen2", 3).await?;

    // Invariant 2: Polls surface errors via error_handler after recreation.
    assert!(
        wait_for(Duration::from_secs(15), || {
            !poll_errors.lock().unwrap().is_empty()
        })
        .await,
        "running processor must report poll failures via error_handler after source container recreation"
    );

    // Invariant 3: Delivered items stay strictly equal to gen1 (never crossing into gen2), and stop() exits cleanly.
    assert_items_unordered!(received.all_deliveries(), ingested_gen1.values().cloned());
    processor.stop().await?;
    assert!(!processor.is_started());
    Ok(())
}

/// Verifies failing or panicking handlers replay at-least-once without advancing the checkpoint (`E-CORE-03`).
///
/// 1. Returning an error (attempt 0) and panicking (attempt 1) do not advance the checkpoint; attempt 2 delivers the exact ingested item and persists the checkpoint.
/// 2. Restarting delivers only post-recovery writes once with zero replay of the recovered item.
#[spec_test]
pub async fn handler_error_and_panic_replay_until_success(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ingested_retry = write_items(monitored.client(), "retry-item", 1).await?;

    let attempts = Arc::new(AtomicUsize::new(0));
    let delivered = Arc::new(Mutex::new(ItemMap::new()));
    let attempts_cb = Arc::clone(&attempts);
    let delivered_cb = Arc::clone(&delivered);

    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-replay-wl",
        "worker-replay",
        ChangeFeedMode::LatestVersion,
        move |ctx, items: Vec<ChangeFeedItem<Item>>| {
            let attempts_cb = Arc::clone(&attempts_cb);
            let delivered_cb = Arc::clone(&delivered_cb);
            async move {
                log_received_items(&ctx, &items);
                let n = attempts_cb.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return Err(CosmosError::builder()
                        .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                        .with_message("transient handler failure")
                        .build());
                }
                if n == 1 {
                    panic!("handler panic must be isolated");
                }
                let mut g = delivered_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        g.insert(doc.id.clone(), doc.clone());
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-replay-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Error + panic replay until attempt 2 succeeds, delivering the exact item and advancing checkpoint.
    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *delivered.lock().unwrap() == ingested_retry
        })
        .await
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor.stop().await?;
    assert_eq!(
        *delivered.lock().unwrap(),
        ingested_retry,
        "replayed item (id, pk, value) must match as ingested"
    );
    assert!(attempts.load(Ordering::SeqCst) >= 3);

    // Invariant 2: Restarting delivers only post-recovery writes once with zero replay of retry-item-0.
    let ingested_post = write_items(monitored.client(), "after-recovery", 1).await?;
    let post_received = ReceivedItems::new();
    let processor2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-replay-wl",
        "worker-replay-2",
        ChangeFeedMode::LatestVersion,
        post_received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor2.start().await?;
    assert!(
        post_received
            .wait_for_exact(Duration::from_secs(15), &ingested_post)
            .await
    );
    processor2.stop().await?;
    assert_items_unordered!(
        post_received.all_deliveries(),
        ingested_post.values().cloned()
    );
    Ok(())
}

/// Verifies repeated `start()` and concurrent `stop()` share outcomes and release leases cleanly (`E-CORE-04`).
///
/// 1. Calling `start()` again while running is a no-op returning `Ok(())`.
/// 2. Concurrent `stop()` calls share one completion future, settle to stopped, and clear `owner` on every lease.
#[spec_test]
pub async fn repeated_start_and_concurrent_stop_release_cleanly(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-lifecycle-wl",
        "worker-lc",
        ChangeFeedMode::LatestVersion,
        |ctx, items: Vec<ChangeFeedItem<Item>>| async move {
            log_received_items(&ctx, &items);
            Ok(())
        },
    )
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    // Invariant 1: Repeated start() while running is a no-op returning Ok(()).
    processor.start().await?;
    processor.start().await?;
    assert!(processor.is_started());

    // Invariant 2: Concurrent stop() calls share completion and leave every lease unowned.
    let (r1, r2) = future::join(processor.stop(), processor.stop()).await;
    r1?;
    r2?;
    assert!(!processor.is_started());

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-lifecycle-wl",
        ChangeFeedMode::LatestVersion,
    )?;
    let states = monitor.leases().await?;
    assert!(!states.is_empty());
    assert!(states.iter().all(|s| s.owner().is_none()));
    Ok(())
}

/// Verifies dropped `start()` and `stop()` futures settle cleanly for processor reuse (`E-CORE-04`).
///
/// 1. Dropping an in-flight `start()` future cancels bootstrap cleanly so a subsequent `start()` succeeds and delivers every exact item once.
/// 2. Dropping an in-flight `stop()` future lets background teardown finish, releases every lease, and allows a fresh `start()`/`stop()` cycle.
#[spec_test]
pub async fn dropped_start_and_stop_futures_settle_cleanly_for_reuse(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ingested_drop = write_items(monitored.client(), "drop-fut", 2).await?;

    let arm_start_delay = Arc::new(AtomicBool::new(true));
    let arm_stop_delay = Arc::new(AtomicBool::new(false));
    let delayed_leases = leases
        .client_with_faults([
            faults::delay(Op::CreateItem, Duration::from_millis(200))
                .when_enabled(Arc::clone(&arm_start_delay))
                .times(1),
            faults::delay(Op::ReplaceItem, Duration::from_millis(200))
                .when_enabled(Arc::clone(&arm_stop_delay))
                .times(1),
        ])
        .await?;

    let received = ReceivedItems::new();
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(delayed_leases),
        "cfp-drop-fut-wl",
        "worker-drop",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_acquired_handler(tracker.on_acquired())
    .with_lease_released_handler(tracker.on_released())
    .build()?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-drop-fut-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Dropping start() settles cleanly so retry start() succeeds and delivers every exact item once.
    let _ = tokio::time::timeout(Duration::from_millis(40), processor.start()).await;
    arm_start_delay.store(false, Ordering::SeqCst);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        match processor.start().await {
            Ok(()) => break,
            Err(err)
                if err.status().status_code() == StatusCode::InternalServerError
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) => return Err(err.into()),
        }
    }

    assert!(
        received
            .wait_for_exact(Duration::from_secs(15), &ingested_drop)
            .await
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    assert_items_unordered!(received.all_deliveries(), ingested_drop.values().cloned());

    // Invariant 2: Dropping stop() completes background teardown, releases every lease, and allows restart.
    arm_stop_delay.store(true, Ordering::SeqCst);
    let _ = tokio::time::timeout(Duration::from_millis(40), processor.stop()).await;
    arm_stop_delay.store(false, Ordering::SeqCst);

    assert!(
        wait_for(Duration::from_secs(15), || {
            !processor.is_started() && tracker.owned_count() == 0 && tracker.released_events() >= 1
        })
        .await,
        "dropped stop() future must finish background teardown and release leases"
    );
    assert!(monitor.leases().await?.iter().all(|s| s.owner().is_none()));

    let restart_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        match processor.start().await {
            Ok(()) => break,
            Err(err)
                if err.status().status_code() == StatusCode::InternalServerError
                    && tokio::time::Instant::now() < restart_deadline =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
    assert!(processor.is_started());
    processor.stop().await?;
    Ok(())
}

/// Verifies `412` heartbeat loss drops ownership, waits for expiration, re-acquires, and resumes delivery (`E-REC-01`).
///
/// 1. Wave 1 is delivered once and checkpointed cleanly before the peer steals the lease.
/// 2. After an external ETag mutation causes heartbeat `412`, the worker drops ownership and fires `lease_released_handler`.
/// 3. After `lease_expiration_interval` of unchanged ETag, the worker re-acquires ownership and delivers Wave 2 with every exact item present.
#[spec_test]
pub async fn heartbeat_loss_reacquires_lease_and_delivers_new_writes(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ingested_hb1 = write_items(monitored.client(), "hb1", 2).await?;

    let received = ReceivedItems::new();
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-hb-loss-wl",
        "worker-hb",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_renew_interval(Duration::from_secs(1))
    .with_lease_expiration_interval(Duration::from_secs(3))
    .with_lease_acquired_handler(tracker.on_acquired())
    .with_lease_released_handler(tracker.on_released())
    .build()?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-hb-loss-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Wave 1 is delivered once and checkpointed cleanly.
    processor.start().await?;
    assert!(
        received
            .wait_for_exact(Duration::from_secs(15), &ingested_hb1)
            .await
    );
    assert_items_unordered!(received.all_deliveries(), ingested_hb1.values().cloned());
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);

    // Invariant 2: External ETag mutation triggers 412 heartbeat loss, dropping ownership and firing lease_released_handler.
    let docs: Vec<serde_json::Value> = leases.query_all("SELECT * FROM c").await?;
    let mut lease_doc = docs
        .into_iter()
        .find(|d| d.pointer("/payload/record_type").and_then(|v| v.as_str()) == Some("lease"))
        .expect("lease document must exist");
    let doc_id = lease_doc["id"].as_str().unwrap().to_owned();
    lease_doc["payload"]["owner"] = serde_json::Value::String("peer-worker".to_owned());
    strip_cosmos_system_fields(&mut lease_doc);
    leases
        .client()
        .replace_item(&doc_id, &doc_id, &lease_doc, None)
        .await?;

    assert!(
        wait_for(Duration::from_secs(10), || {
            tracker.released_events() >= 1 && tracker.owned_count() == 0
        })
        .await,
        "worker must drop lease ownership and fire lease_released_handler after 412 heartbeat loss"
    );

    // Invariant 3: After lease_expiration_interval (3s), worker re-acquires and delivers Wave 2.
    let ingested_hb2 = write_items(monitored.client(), "hb2", 2).await?;
    let ingested_hb_all = union_items([ingested_hb1, ingested_hb2]);
    assert!(
        wait_for(Duration::from_secs(15), || {
            tracker.acquired_events() >= 2
                && tracker.owned_count() == 1
                && received.latest_by_id() == ingested_hb_all
        })
        .await,
        "worker must recover from 412 heartbeat loss, re-acquire lease, and deliver wave 2, got {:?}",
        received.latest_by_id()
    );
    assert_eq!(
        received.latest_by_id(),
        ingested_hb_all,
        "wave 1 + wave 2 items must match as ingested after heartbeat loss recovery"
    );
    assert!(
        monitor
            .leases()
            .await?
            .iter()
            .all(|s| s.owner() == Some("worker-hb")),
        "worker must hold lease ownership again after takeover"
    );
    processor.stop().await?;
    Ok(())
}

/// Verifies `429`-throttled Deferred checkpoints never wedge the lease and flush cleanly on `stop()` (`E-REC-02`).
///
/// 1. Deferred periodic checkpoint `ReplaceItem` calls observe real `429` throttles while Wave 1 is delivered.
/// 2. Post-throttle Wave 2 continues flowing without wedging and `stop()` persists Wave 1 + Wave 2 progress.
/// 3. Restarting delivers only post-stop Wave 3 items once with zero replay of earlier waves.
#[spec_test]
pub async fn throttled_deferred_checkpoint_recovers_and_flushes_on_stop(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let arm_throttle = Arc::new(AtomicBool::new(false));
    let throttled_leases = leases
        .client_with_faults([faults::throttle(Op::ReplaceItem)
            .when_enabled(Arc::clone(&arm_throttle))
            .times(3)])
        .await?;

    let received = ReceivedItems::new();
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(throttled_leases),
        "cfp-throttle-wl",
        "worker-throttle",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
        max_interval: Duration::from_millis(150),
    })
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_acquired_handler(tracker.on_acquired())
    .with_lease_released_handler(tracker.on_released())
    .build()?;

    // Start cleanly so initial lease acquisition does NOT consume the 429 budget.
    processor.start().await?;
    assert!(wait_for(Duration::from_secs(15), || tracker.owned_count() == 1).await);

    // Invariant 1: 429 throttles hit Deferred periodic ReplaceItem requests while Wave 1 is delivered.
    tap.clear();
    arm_throttle.store(true, Ordering::SeqCst);
    let ingested_throttle1 = write_items(monitored.client(), "throttle1", 4).await?;
    assert!(
        received
            .wait_for_latest(Duration::from_secs(20), &ingested_throttle1)
            .await,
        "wave 1 must be delivered under Deferred mode, got {:?}",
        received.latest_by_id()
    );
    assert_eq!(received.latest_by_id(), ingested_throttle1);
    assert!(
        wait_for(Duration::from_secs(15), || {
            container_ops(&tap, leases.name(), "ReplaceItem")
                .into_iter()
                .filter(|r| r.status() == Some(429))
                .count()
                >= 1
        })
        .await,
        "E-REC-02: 429s must hit Deferred periodic ReplaceItem requests"
    );

    // Invariant 2: Post-throttle Wave 2 continues flowing cleanly and stop() persists progress.
    let ingested_throttle2 = write_items(monitored.client(), "throttle2", 3).await?;
    let ingested_throttle12 = union_items([ingested_throttle1, ingested_throttle2]);
    assert!(
        wait_for(Duration::from_secs(20), || {
            received.latest_by_id() == ingested_throttle12
                && has_change_feed_304_after_last_200(&tap, monitored.name())
        })
        .await,
        "post-throttle wave 2 must be delivered without wedging, got {:?}",
        received.latest_by_id()
    );
    processor.stop().await?;
    assert_eq!(
        received.latest_by_id(),
        ingested_throttle12,
        "wave 1 + wave 2 items must match as ingested under 429 throttles"
    );

    // Invariant 3: Restarting delivers only Wave 3 items once with zero replay of Waves 1-2.
    let ingested_throttle3 = write_items(monitored.client(), "throttle3", 2).await?;
    let restart_received = ReceivedItems::new();
    let processor2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-throttle-wl",
        "worker-throttle-2",
        ChangeFeedMode::LatestVersion,
        restart_received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;
    tap.clear();
    processor2.start().await?;
    assert!(
        restart_received
            .wait_for_exact_and_304(
                Duration::from_secs(15),
                &ingested_throttle3,
                &tap,
                monitored.name(),
            )
            .await
    );
    processor2.stop().await?;
    assert_items_unordered!(
        restart_received.all_deliveries(),
        ingested_throttle3.values().cloned()
    );
    Ok(())
}

/// Verifies live partition splits create child leases, delete the parent, and deliver post-split writes (`E-REC-03`).
///
/// 1. Pre-split items are delivered cleanly on the single parent lease.
/// 2. After splitting into 2 physical partitions, every pre-split and post-split item is delivered unchanged.
/// 3. The processor transitions ownership to 2 child leases that cleanly tile `["", "FF")` with the parent deleted.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn split_creates_child_leases_and_delivers_post_split_writes(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    assert_feed_ranges!(monitored, 1);
    let ingested_pre = write_items(monitored.client(), "pre-split", 2).await?;

    let received = ReceivedItems::new();
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-split-wl",
        "worker-split",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_acquired_handler(tracker.on_acquired())
    .with_lease_released_handler(tracker.on_released())
    .build()?;

    // Invariant 1: Pre-split items are delivered cleanly on the single parent lease.
    processor.start().await?;
    assert!(
        received
            .wait_for_exact(Duration::from_secs(15), &ingested_pre)
            .await
    );
    assert_items_unordered!(received.all_deliveries(), ingested_pre.values().cloned());

    // Invariant 2: After splitting, every pre-split and post-split item is delivered unchanged.
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);

    let ingested_post = write_items(monitored.client(), "post-split", 8).await?;
    let ingested_all = union_items([ingested_pre, ingested_post]);
    assert!(
        received
            .wait_for_latest(Duration::from_secs(20), &ingested_all)
            .await,
        "all 2 pre-split + 8 post-split items should be delivered, got {:?}",
        received.latest_by_id()
    );
    assert_eq!(
        received.latest_by_id(),
        ingested_all,
        "every pre-split + post-split item (id, pk, value) must match as ingested"
    );

    // Invariant 3: Ownership transitions to 2 child leases tiling ["", "FF") with parent deleted.
    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-split-wl",
        ChangeFeedMode::LatestVersion,
    )?;
    assert!(
        wait_for(Duration::from_secs(15), || tracker.owned_count() == 2).await,
        "processor should own both child leases after split"
    );

    processor.stop().await?;
    assert_eq!(tracker.owned_count(), 0);
    let states = monitor.leases().await?;
    assert_two_child_leases_tile_full_keyspace(&states);
    Ok(())
}

/// Verifies split recovery retries transient `503` and `429` errors on `/pkranges` (`E-REC-03`).
///
/// 1. Pre-split items are delivered once and checkpointed before faults are armed.
/// 2. After splitting with injected `503` and `429` on `MetadataPartitionKeyRanges`, split recovery succeeds, owns both child leases, and delivers every exact item.
/// 3. `HttpTap` confirms both `503` and `429` actually occurred on `MetadataPartitionKeyRanges`.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn split_recovers_from_transient_pkranges_503_and_429(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    assert_feed_ranges!(monitored, 1);
    let ingested_pkr_pre = write_items(monitored.client(), "pkr-pre", 2).await?;

    let arm_pkranges_faults = Arc::new(AtomicBool::new(false));
    let faulted_monitored = monitored
        .client_with_faults([
            faults::error(
                Op::MetadataPartitionKeyRanges,
                FaultInjectionErrorType::ServiceUnavailable,
            )
            .when_enabled(Arc::clone(&arm_pkranges_faults))
            .times(1),
            faults::throttle(Op::MetadataPartitionKeyRanges)
                .when_enabled(Arc::clone(&arm_pkranges_faults))
                .times(1),
        ])
        .await?;

    let received = ReceivedItems::new();
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        faulted_monitored,
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-pkr-fault-wl",
        "worker-pkr",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_acquired_handler(tracker.on_acquired())
    .with_lease_released_handler(tracker.on_released())
    .build()?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-pkr-fault-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Pre-split items are delivered once and checkpointed before arming faults.
    processor.start().await?;
    assert!(
        received
            .wait_for_exact(Duration::from_secs(15), &ingested_pkr_pre)
            .await
    );
    assert_items_unordered!(
        received.all_deliveries(),
        ingested_pkr_pre.values().cloned()
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);

    // Invariant 2: Split recovers past 503/429, owns both children, and delivers every exact item.
    tap.clear();
    arm_pkranges_faults.store(true, Ordering::SeqCst);
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);
    let ingested_pkr_post = write_items(monitored.client(), "pkr-post", 8).await?;
    let ingested_pkr_all = union_items([ingested_pkr_pre, ingested_pkr_post]);
    assert!(
        wait_for(Duration::from_secs(20), || {
            received.latest_by_id() == ingested_pkr_all && tracker.owned_count() == 2
        })
        .await,
        "split must recover after transient pkranges 503/429 and deliver all 10 items, got {:?}",
        received.latest_by_id()
    );
    assert_eq!(
        received.latest_by_id(),
        ingested_pkr_all,
        "every pre-split + post-split item (id, pk, value) must match as ingested"
    );

    // Invariant 3: HttpTap confirms both 503 and 429 occurred on MetadataPartitionKeyRanges.
    let pkr_records: Vec<_> = tap
        .records()
        .into_iter()
        .filter(|r| r.is("MetadataPartitionKeyRanges"))
        .collect();
    assert!(
        pkr_records.iter().any(|r| r.status() == Some(503))
            && pkr_records.iter().any(|r| r.status() == Some(429)),
        "expected both 503 and 429 on MetadataPartitionKeyRanges during split recovery, saw {:?}",
        pkr_records.iter().map(|r| r.status()).collect::<Vec<_>>()
    );

    processor.stop().await?;
    Ok(())
}

/// Verifies `lease_verification_enabled_on_restart = true` recovers an interrupted partial split (`E-REC-04`).
///
/// 1. Pre-split items are delivered once and checkpointed cleanly.
/// 2. With parent `-FF` plus only one child seeded in storage, restarting with re-verification finishes the missing child, acquires both children, and delivers every exact post-split item.
/// 3. After `stop()`, the 2 surviving child leases cleanly tile `["", "FF")` with parent `-FF` deleted.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn reverify_on_restart_recovers_partial_split(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    assert_feed_ranges!(monitored, 1);
    let ingested_part_pre = write_items(monitored.client(), "part-pre", 2).await?;

    let received1 = ReceivedItems::new();
    let p1 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-partial-split-wl",
        "worker-1",
        ChangeFeedMode::LatestVersion,
        received1.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;
    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-partial-split-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Pre-split items are delivered once and checkpointed cleanly.
    p1.start().await?;
    assert!(
        received1
            .wait_for_exact(Duration::from_secs(15), &ingested_part_pre)
            .await
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    p1.stop().await?;
    assert_items_unordered!(
        received1.all_deliveries(),
        ingested_part_pre.values().cloned()
    );

    // Split monitored container and seed ONLY one of the two child leases while
    // keeping the parent `-FF` intact (simulating an interrupted partial split).
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);
    let fresh_monitored = monitored.client_with_faults([]).await?;
    let child_ranges = fresh_monitored.read_feed_ranges(None).await?;
    assert_eq!(child_ranges.len(), 2);

    let docs: Vec<serde_json::Value> = leases.query_all("SELECT * FROM c").await?;
    let parent_doc = docs
        .into_iter()
        .find(|d| d.pointer("/payload/record_type").and_then(|v| v.as_str()) == Some("lease"))
        .expect("parent lease doc must exist");
    let parent_physical_id = parent_doc["id"].as_str().unwrap();
    let prefix = parent_physical_id
        .rsplit_once(':')
        .expect("cfp:<key>:<id> format")
        .0;

    let canonical_epk_hex = |raw: String| -> String {
        let mut s = raw;
        while s.len() >= 2 && s.ends_with("00") {
            s.truncate(s.len() - 2);
        }
        s
    };
    let first_child_range = &child_ranges[0];
    let first_child_range_json = serde_json::to_value(first_child_range)?;
    let child_logical_id = format!(
        "{}-{}",
        canonical_epk_hex(first_child_range.min_inclusive().to_string()),
        canonical_epk_hex(first_child_range.max_exclusive().to_string())
    );
    let child_physical_id = format!("{prefix}:{child_logical_id}");

    let mut partial_child = parent_doc.clone();
    partial_child["id"] = serde_json::Value::String(child_physical_id.clone());
    partial_child["recordId"] = serde_json::Value::String(child_logical_id.clone());
    partial_child["payload"]["id"] = serde_json::Value::String(child_logical_id);
    partial_child["payload"]["feed_range"] = first_child_range_json;
    partial_child["payload"]["owner"] = serde_json::Value::Null;
    partial_child["payload"]["last_heartbeat_at"] = serde_json::Value::Null;
    strip_cosmos_system_fields(&mut partial_child);
    leases
        .client()
        .create_item(&child_physical_id, &child_physical_id, &partial_child, None)
        .await?;

    // Invariant 2: Restart with reverify finishes the missing child, acquires both children, and delivers every exact post-split item.
    let ingested_part_post = write_items(monitored.client(), "part-post", 8).await?;
    let received2 = ReceivedItems::new();
    let tracker2 = OwnedLeaseTracker::default();
    let p2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-partial-split-wl",
        "worker-2",
        ChangeFeedMode::LatestVersion,
        received2.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_lease_verification_enabled_on_restart(true)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_acquired_handler(tracker2.on_acquired())
    .with_lease_released_handler(tracker2.on_released())
    .build()?;

    p2.start().await?;
    assert!(
        wait_for(Duration::from_secs(20), || {
            received2.latest_by_id() == ingested_part_post && tracker2.owned_count() == 2
        })
        .await,
        "restart with reverify must finish partial split and deliver all 8 post-split writes, got {:?}",
        received2.latest_by_id()
    );
    p2.stop().await?;
    assert_eq!(tracker2.owned_count(), 0);
    assert_eq!(
        received2.latest_by_id(),
        ingested_part_post,
        "every post-split item (id, pk, value) must match as ingested"
    );

    // Invariant 3: Surviving 2 child leases cleanly tile ["", "FF") with parent deleted.
    let states = monitor.leases().await?;
    assert_two_child_leases_tile_full_keyspace(&states);
    Ok(())
}

/// Verifies physical partition merges preserve logical leases and deliver post-merge writes (`E-REC-05`).
///
/// 1. Pre-merge items across 2 physical partitions are delivered once cleanly.
/// 2. After merging to 1 physical partition, all pre-merge and post-merge items are delivered unchanged.
/// 3. Both existing logical child leases remain intact tiling `["", "FF")` without widening or losing cursors.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn physical_merge_preserves_logical_leases_and_delivers_writes(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);
    let ingested_pre_merge = write_items(monitored.client(), "pre-merge", 4).await?;

    let received = ReceivedItems::new();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-merge-wl",
        "worker-merge",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    // Invariant 1: Pre-merge items across 2 partitions are delivered once cleanly.
    processor.start().await?;
    assert!(
        received
            .wait_for_exact(Duration::from_secs(15), &ingested_pre_merge)
            .await
    );
    assert_items_unordered!(
        received.all_deliveries(),
        ingested_pre_merge.values().cloned()
    );

    // Invariant 2: After merging to 1 physical partition, all pre-merge + post-merge items are delivered unchanged.
    monitored.simple_partition_merge().await?;
    assert_feed_ranges!(monitored, 1);
    let ingested_post_merge = write_items(monitored.client(), "post-merge", 6).await?;
    let ingested_merge_all = union_items([ingested_pre_merge, ingested_post_merge]);
    assert!(
        received
            .wait_for_latest(Duration::from_secs(20), &ingested_merge_all)
            .await,
        "all 4 pre-merge + 6 post-merge items must be delivered, got {:?}",
        received.latest_by_id()
    );
    processor.stop().await?;
    assert_eq!(
        received.latest_by_id(),
        ingested_merge_all,
        "every pre-merge + post-merge item (id, pk, value) must match as ingested"
    );

    // Invariant 3: Both existing logical child leases remain intact tiling ["", "FF").
    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-merge-wl",
        ChangeFeedMode::LatestVersion,
    )?;
    let states = monitor.leases().await?;
    assert_two_child_leases_tile_full_keyspace(&states);
    Ok(())
}

/// Verifies partial acquisition runs available leases immediately and acquires remaining leases once expired (`E-REC-06`).
///
/// 1. Initial 2-partition bootstrap delivers Wave 1 once and releases both leases cleanly.
/// 2. With 1 of 2 leases held by a stale peer, the worker immediately acquires the available lease (`owned_count >= 1`, `monitor.leases().len() == 2`).
/// 3. Once `lease_expiration_interval` elapses, the worker acquires the 2nd lease and delivers every exact Wave 2 item once.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn partial_acquisition_keeps_acquired_leases_and_acquires_remaining(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);
    let ingested_pa_init = write_items(monitored.client(), "pa-init", 4).await?;

    // Invariant 1: Initial 2-partition bootstrap delivers Wave 1 once and releases both leases cleanly.
    let init_received = ReceivedItems::new();
    let p_init = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-partial-acq-wl",
        "worker-init",
        ChangeFeedMode::LatestVersion,
        init_received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;
    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-partial-acq-wl",
        ChangeFeedMode::LatestVersion,
    )?;
    p_init.start().await?;
    assert!(
        init_received
            .wait_for_exact(Duration::from_secs(15), &ingested_pa_init)
            .await
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    p_init.stop().await?;
    assert_items_unordered!(
        init_received.all_deliveries(),
        ingested_pa_init.values().cloned()
    );

    // Mark 1 of the 2 leases as owned by a stale peer so scan 1 can acquire only
    // 1 of 2 leases immediately while the other waits lease_expiration_interval.
    let docs: Vec<serde_json::Value> = leases.query_all("SELECT * FROM c").await?;
    let mut lease_docs: Vec<serde_json::Value> = docs
        .into_iter()
        .filter(|d| d.pointer("/payload/record_type").and_then(|v| v.as_str()) == Some("lease"))
        .collect();
    assert_eq!(lease_docs.len(), 2);
    let mut held_doc = lease_docs.remove(0);
    let held_id = held_doc["id"].as_str().unwrap().to_owned();
    held_doc["payload"]["owner"] = serde_json::Value::String("stale-peer".to_owned());
    held_doc["payload"]["last_heartbeat_at"] =
        serde_json::Value::String("2026-01-01T00:00:00Z".to_owned());
    strip_cosmos_system_fields(&mut held_doc);
    leases
        .client()
        .replace_item(&held_id, &held_id, &held_doc, None)
        .await?;

    let ingested_pa_wave2 = write_items(monitored.client(), "pa-wave2", 8).await?;
    let received = ReceivedItems::new();
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-partial-acq-wl",
        "worker-acq",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_renew_interval(Duration::from_secs(1))
    .with_lease_expiration_interval(Duration::from_secs(3))
    .with_lease_acquired_handler(tracker.on_acquired())
    .with_lease_released_handler(tracker.on_released())
    .build()?;

    // Invariant 2: Worker immediately acquires the unowned lease while 2 total leases exist.
    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(5), || tracker.owned_count() >= 1).await,
        "partial acquisition must immediately own available lease"
    );
    assert_eq!(monitor.leases().await?.len(), 2);

    // Invariant 3: After lease_expiration_interval elapses, worker acquires the 2nd lease and delivers every exact Wave 2 item once.
    assert!(
        wait_for(Duration::from_secs(15), || {
            tracker.owned_count() == 2 && received.latest_by_id() == ingested_pa_wave2
        })
        .await,
        "processor must acquire remaining lease on later scan and deliver all 8 writes, got {:?}",
        received.all_deliveries()
    );
    processor.stop().await?;
    assert_eq!(tracker.owned_count(), 0);
    assert_items_unordered!(
        received.all_deliveries(),
        ingested_pa_wave2.values().cloned()
    );
    Ok(())
}

/// Verifies lease container validation rejects non-`/id` PKs and positive `default_ttl` (`E-WIRE-04`).
///
/// 1. `ChangeFeedProcessor::start()` returns `400 BadRequest` for both a non-`/id` PK and positive `default_ttl` lease container.
/// 2. `ChangeFeedProcessorMonitor::leases()` and `estimate_lag()` return `400 BadRequest` for both invalid lease containers.
#[spec_test]
pub async fn lease_container_validation_rejects_positive_ttl_and_non_id_pk(
    db: ExclusiveDatabase,
) -> SpecResult {
    db.client()
        .create_container(ContainerProperties::new("cfp-val-src", "/pk".into()), None)
        .await?;
    db.wait_for_container_ready("cfp-val-src").await?;
    db.client()
        .create_container(
            ContainerProperties::new("cfp-bad-pk-leases", "/pk".into()),
            None,
        )
        .await?;
    db.wait_for_container_ready("cfp-bad-pk-leases").await?;
    let mut ttl_props = ContainerProperties::new("cfp-bad-ttl-leases", "/id".into());
    ttl_props.default_ttl = TimeToLive::Seconds(60);
    db.client().create_container(ttl_props, None).await?;
    db.wait_for_container_ready("cfp-bad-ttl-leases").await?;

    let src = db.client().container_client("cfp-val-src", None).await?;
    let bad_pk = db
        .client()
        .container_client("cfp-bad-pk-leases", None)
        .await?;
    let bad_ttl = db
        .client()
        .container_client("cfp-bad-ttl-leases", None)
        .await?;

    for (label, bad_leases) in [("non-/id pk", bad_pk), ("positive ttl", bad_ttl)] {
        // Invariant 1: ChangeFeedProcessor::start() rejects invalid lease containers with 400 BadRequest.
        let processor = ChangeFeedProcessorBuilder::new(
            src.clone(),
            LeaseStoreOptions::cosmos_db(bad_leases.clone()),
            "cfp-val-wl",
            "worker-val",
            ChangeFeedMode::LatestVersion,
            |ctx, items: Vec<ChangeFeedItem<Item>>| async move {
                log_received_items(&ctx, &items);
                Ok(())
            },
        )
        .build()?;
        let start_err = processor
            .start()
            .await
            .expect_err("processor start must reject invalid lease container");
        assert_eq!(
            start_err.status().status_code(),
            StatusCode::BadRequest,
            "processor start must return 400 for {label}"
        );

        // Invariant 2: ChangeFeedProcessorMonitor::leases() and estimate_lag() reject invalid lease containers with 400 BadRequest.
        let monitor = ChangeFeedProcessorMonitor::new(
            src.clone(),
            LeaseStoreOptions::cosmos_db(bad_leases),
            "cfp-val-wl",
            ChangeFeedMode::LatestVersion,
        )?;
        let leases_err = monitor
            .leases()
            .await
            .expect_err("monitor.leases() must reject invalid lease container");
        assert_eq!(
            leases_err.status().status_code(),
            StatusCode::BadRequest,
            "monitor.leases() must return 400 for {label}"
        );
        let lag_err = monitor
            .estimate_lag()
            .await
            .expect_err("monitor.estimate_lag() must reject invalid lease container");
        assert_eq!(
            lag_err.status().status_code(),
            StatusCode::BadRequest,
            "monitor.estimate_lag() must return 400 for {label}"
        );
    }
    Ok(())
}

/// Verifies `ChangeFeedProcessorMonitor::leases()` issues HTTP traffic ONLY to the lease container (`E-MON-01`).
///
/// 1. Before workload initialization, `leases()` returns `[]`, `estimate_lag()` returns `0`, and zero non-lease HTTP requests are sent.
/// 2. After processing every exact item once and stopping, `leases()` returns checkpointed unowned leases with zero non-lease HTTP requests.
#[spec_test]
pub async fn monitor_leases_sends_zero_source_http_requests(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mon01-wl",
        ChangeFeedMode::LatestVersion,
    )?;
    let lease_needle = format!("/colls/{}", leases.name());

    // Invariant 1: Uninitialized workload returns [] / lag 0 with zero non-lease HTTP requests.
    tap.clear();
    assert!(monitor.leases().await?.is_empty());
    assert_eq!(monitor.estimate_lag().await?.total_estimated_lag(), 0);
    let uninit_non_lease: Vec<_> = tap
        .records()
        .into_iter()
        .filter(|r| !r.url.contains(&lease_needle))
        .collect();
    assert!(
        uninit_non_lease.is_empty(),
        "E-MON-01: uninitialized monitor sent unexpected non-lease requests: {:?}",
        uninit_non_lease
            .iter()
            .map(|r| (&r.operation, &r.url))
            .collect::<Vec<_>>()
    );

    // Invariant 2: After processing exact items once and stopping, initialized leases() sends zero non-lease HTTP requests.
    let ingested_mon01 = write_items(monitored.client(), "mon01", 2).await?;
    let received = ReceivedItems::new();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mon01-wl",
        "worker-mon01",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;
    processor.start().await?;
    assert!(
        received
            .wait_for_exact(Duration::from_secs(15), &ingested_mon01)
            .await
    );
    processor.stop().await?;
    assert_items_unordered!(received.all_deliveries(), ingested_mon01.values().cloned());

    tap.clear();
    let states = monitor.leases().await?;
    assert!(!states.is_empty());
    assert!(states
        .iter()
        .all(|s| s.has_checkpoint() && s.owner().is_none()));
    let non_lease: Vec<_> = tap
        .records()
        .into_iter()
        .filter(|r| !r.url.contains(&lease_needle))
        .collect();
    assert!(
        non_lease.is_empty(),
        "E-MON-01: monitor.leases() sent unexpected non-lease requests: {:?}",
        non_lease
            .iter()
            .map(|r| (&r.operation, &r.url))
            .collect::<Vec<_>>()
    );
    Ok(())
}

/// Verifies single-page lease listing uses one `QueryItem` request and zero `MetadataQueryPlan` requests (`E-WIRE-01`).
///
/// 1. `monitor.leases()` issues zero `MetadataQueryPlan` HTTP requests.
/// 2. `monitor.leases()` issues exactly 1 `QueryItem` HTTP request targeting the lease container.
#[spec_test]
pub async fn lease_store_single_page_list_uses_one_query_without_query_plan(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-wire01-wl",
        "worker-wire01",
        ChangeFeedMode::LatestVersion,
        |ctx, items: Vec<ChangeFeedItem<Item>>| async move {
            log_received_items(&ctx, &items);
            Ok(())
        },
    )
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;
    processor.start().await?;
    processor.stop().await?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-wire01-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    tap.clear();
    let states = monitor.leases().await?;
    assert!(!states.is_empty());

    // Invariant 1: Lease listing issues zero MetadataQueryPlan HTTP requests.
    let query_plans: Vec<_> = tap
        .records()
        .into_iter()
        .filter(|r| r.is("MetadataQueryPlan"))
        .collect();
    assert!(
        query_plans.is_empty(),
        "E-WIRE-01: lease list must issue 0 MetadataQueryPlan requests, saw {}",
        query_plans.len()
    );

    // Invariant 2: Single-page lease listing executes exactly 1 QueryItem request against the lease container.
    let lease_queries = container_ops(&tap, leases.name(), "QueryItem");
    assert_eq!(
        lease_queries.len(),
        1,
        "E-WIRE-01: single-page lease list must execute exactly 1 QueryItem request"
    );
    Ok(())
}

/// Verifies Cosmos DB lease documents persist readable IDs and SQL-queryable JSON payloads (`E-WIRE-07`).
///
/// 1. Bootstrapped lease documents use direct `cfp:<workload_key>:<id>` IDs and nested JSON object `payload` fields.
#[spec_test]
pub async fn lease_documents_use_readable_ids_and_sql_queryable_json_payload(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-wire07-wl",
        "worker-wire07",
        ChangeFeedMode::LatestVersion,
        |ctx, items: Vec<ChangeFeedItem<Item>>| async move {
            log_received_items(&ctx, &items);
            Ok(())
        },
    )
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;
    processor.start().await?;
    processor.stop().await?;

    // Invariant 1: Lease documents store readable cfp:<workload_key>:<id> IDs and nested JSON payload objects.
    let raw_docs: Vec<serde_json::Value> = leases.query_all("SELECT * FROM c").await?;
    assert!(raw_docs.iter().any(|d| {
        d.get("id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id.starts_with("cfp:cfp-wire07-wl_"))
            && d.get("payload").is_some_and(serde_json::Value::is_object)
    }));
    Ok(())
}

/// Verifies `ChangeFeedProcessorMonitor::estimate_lag()` transitions from `0` when caught up to `>= 1` after writes (`E-MON-02`).
///
/// 1. After processing every exact item once and stopping, `estimate_lag()` reports `total_estimated_lag() == 0`.
/// 2. After writing new items while stopped, `estimate_lag()` reports `total_estimated_lag() >= 1`.
#[spec_test]
pub async fn monitor_estimate_lag_reports_zero_when_caught_up_and_positive_after_writes(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ingested_mon02 = write_items(monitored.client(), "mon02", 3).await?;
    let received = ReceivedItems::new();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mon02-wl",
        "worker-mon02",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;
    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mon02-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Caught-up workload delivers every exact item once and reports lag == 0.
    processor.start().await?;
    assert!(
        received
            .wait_for_exact(Duration::from_secs(15), &ingested_mon02)
            .await
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor.stop().await?;
    assert_items_unordered!(received.all_deliveries(), ingested_mon02.values().cloned());
    assert_eq!(monitor.estimate_lag().await?.total_estimated_lag(), 0);

    // Invariant 2: Writing new items while stopped increases estimate_lag() to >= 1.
    let _ingested_after = write_items(monitored.client(), "mon02-after", 2).await?;
    assert!(monitor.estimate_lag().await?.total_estimated_lag() >= 1);
    Ok(())
}

/// Verifies `ChangeFeedProcessorMonitor::estimate_lag()` refreshes `410` after an external split (`E-MON-03`).
///
/// 1. Pre-split items are delivered once and checkpointed cleanly.
/// 2. Right after an external split with no new writes, `estimate_lag()` refreshes `410` and reports `0` (not pinned at `1`).
/// 3. Writing items spanning both split children produces aggregate `total_estimated_lag() >= 2`.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn monitor_estimate_lag_handles_external_split(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    assert_feed_ranges!(monitored, 1);
    let ingested_ext_pre = write_items(monitored.client(), "ext-pre", 2).await?;

    let received = ReceivedItems::new();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-ext-split-wl",
        "worker-ext",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-ext-split-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Pre-split items are delivered once and checkpointed cleanly.
    processor.start().await?;
    assert!(
        received
            .wait_for_exact(Duration::from_secs(15), &ingested_ext_pre)
            .await
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor.stop().await?;
    assert_items_unordered!(
        received.all_deliveries(),
        ingested_ext_pre.values().cloned()
    );

    // Invariant 2: Right after an external split with no new writes, monitor refreshes 410 and reports exact 0 lag.
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);
    assert_eq!(
        monitor.estimate_lag().await?.total_estimated_lag(),
        0,
        "E-MON-03: lag must be 0 right after external split with no new writes"
    );

    // Invariant 3: Writing items spanning both split children reports aggregate lag >= 2.
    let _ingested_ext_post = write_items(monitored.client(), "ext-post", 8).await?;
    let lag = monitor.estimate_lag().await?;
    assert!(
        lag.total_estimated_lag() >= 2,
        "E-MON-03: expected aggregate lag >= 2 across both split partitions, got {}",
        lag.total_estimated_lag()
    );
    Ok(())
}

/// Verifies `ChangeFeedProcessorMonitor` and panic-isolated lifecycle hooks stay responsive during a blocked callback (`E-OBS-01`).
///
/// 1. A panic inside `lease_acquired_handler` is isolated while lease ownership and blocked callback execution continue normally.
/// 2. While the handler is blocked, `monitor.leases()` and `monitor.estimate_lag()` return without blocking (`owner`, heartbeat, positive lag).
/// 3. Releasing the callback persists checkpoints, delivers every exact item once, fires `lease_released_handler`, and stops cleanly.
#[spec_test]
pub async fn status_and_monitor_stay_non_blocking_during_blocked_callback(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ingested_obs = write_items(monitored.client(), "obs", 2).await?;

    let delivered = Arc::new(Mutex::new(Vec::<Item>::new()));
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Notify::new());
    let tracker = OwnedLeaseTracker::default();
    let acquired_panicked = Arc::new(AtomicBool::new(false));
    let delivered_cb = Arc::clone(&delivered);
    let entered_cb = Arc::clone(&entered);
    let release_cb = Arc::clone(&release);
    let tracker_acq = tracker.on_acquired();
    let acquired_panicked_cb = Arc::clone(&acquired_panicked);

    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-obs01-wl",
        "worker-obs",
        ChangeFeedMode::LatestVersion,
        move |ctx, items: Vec<ChangeFeedItem<Item>>| {
            let delivered_cb = Arc::clone(&delivered_cb);
            let entered_cb = Arc::clone(&entered_cb);
            let release_cb = Arc::clone(&release_cb);
            async move {
                log_received_items(&ctx, &items);
                entered_cb.store(true, Ordering::SeqCst);
                release_cb.notified().await;
                let mut guard = delivered_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        guard.push(doc.clone());
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_acquired_handler(move |lease_token| {
        tracker_acq(lease_token);
        if !acquired_panicked_cb.swap(true, Ordering::SeqCst) {
            panic!("simulated panic in lease_acquired_handler must be isolated");
        }
    })
    .with_lease_released_handler(tracker.on_released())
    .build()?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-obs01-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Panic in lease_acquired_handler is isolated while ownership and blocked handler continue.
    processor.start().await?;
    assert!(processor.is_started());
    assert!(
        wait_for(Duration::from_secs(15), || entered.load(Ordering::SeqCst)).await,
        "callback should enter blocked state"
    );
    assert!(
        wait_for(Duration::from_secs(5), || tracker.owned_count() == 1).await,
        "lease_acquired_handler must report ownership even when first invocation panics"
    );
    assert!(acquired_panicked.load(Ordering::SeqCst));

    // Invariant 2: Monitor stays non-blocking while handler is blocked, reporting owner, heartbeat, and positive lag.
    let states = monitor.leases().await?;
    assert!(states
        .iter()
        .any(|s| s.owner() == Some("worker-obs") && s.last_heartbeat_at().is_some()));
    assert!(monitor.estimate_lag().await?.total_estimated_lag() >= 1);

    // Invariant 3: Releasing callback delivers every exact item once, checkpoints, fires lease_released_handler, and stops cleanly.
    release.notify_waiters();
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor.stop().await?;
    assert!(!processor.is_started());
    assert_eq!(tracker.owned_count(), 0);
    assert!(tracker.released_events() >= 1);
    assert_items_unordered!(
        delivered.lock().unwrap().clone(),
        ingested_obs.values().cloned()
    );
    Ok(())
}

/// Verifies `LatestVersion` completeness across multi-PK updates, small `max_item_count` pagination, and restart.
///
/// 1. Wave 1 creates and `replace_item` updates paginate across `max_item_count = 2` and deliver every exact final `Item` (`id`, `pk`, `value`).
/// 2. After stopping and writing Wave 2 (new items + updates to 2 Wave 1 items), restarting delivers only Wave 2's exact final `Item`s with zero replay of untouched Wave 1 items.
#[spec_test]
pub async fn latest_version_delivers_all_creates_and_updates_across_pagination_and_restart(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let page_limit = MaxItemCountHint::Limit(NonZeroU32::new(2).unwrap());

    // Wave 1: 6 creates across 6 distinct PKs, then 3 replace_item updates.
    let mut expected_wave1 = ItemMap::new();
    for i in 0..6 {
        let id = format!("lv-{i}");
        let pk = format!("pk-{i}");
        let item = Item::new(&id, &pk, 1);
        create_test_item(monitored.client(), &pk, &id, &item).await?;
        expected_wave1.insert(id, item);
    }
    for i in [0usize, 2, 4] {
        let id = format!("lv-{i}");
        let pk = format!("pk-{i}");
        let item = Item::new(&id, &pk, 2);
        replace_test_item(monitored.client(), &pk, &id, &item).await?;
        expected_wave1.insert(id, item);
    }

    let wave1_received = ReceivedItems::new();
    let processor1 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-lv-complete-wl",
        "worker-lv-1",
        ChangeFeedMode::LatestVersion,
        wave1_received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_max_item_count(page_limit)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-lv-complete-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Wave 1 paginates and delivers every exact final Item (id, pk, value).
    processor1.start().await?;
    assert!(
        wave1_received
            .wait_for_latest(Duration::from_secs(30), &expected_wave1)
            .await,
        "Wave 1 must deliver every create and update at its final version, got {:?}",
        wave1_received.latest_by_id()
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor1.stop().await?;
    assert_eq!(
        wave1_received.latest_by_id(),
        expected_wave1,
        "every Wave 1 item (id, pk, value) must match its final ingested version"
    );

    // Invariant 2: Restart delivers only Wave 2's new/updated items with zero replay of untouched Wave 1 items.
    let mut expected_wave2 = ItemMap::new();
    for i in [6usize, 7] {
        let id = format!("lv-{i}");
        let pk = format!("pk-{i}");
        let item = Item::new(&id, &pk, 10);
        create_test_item(monitored.client(), &pk, &id, &item).await?;
        expected_wave2.insert(id, item);
    }
    for i in [1usize, 4] {
        let id = format!("lv-{i}");
        let pk = format!("pk-{i}");
        let item = Item::new(&id, &pk, 3);
        replace_test_item(monitored.client(), &pk, &id, &item).await?;
        expected_wave2.insert(id, item);
    }

    let wave2_received = ReceivedItems::new();
    let processor2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-lv-complete-wl",
        "worker-lv-2",
        ChangeFeedMode::LatestVersion,
        wave2_received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_max_item_count(page_limit)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor2.start().await?;
    assert!(
        wave2_received
            .wait_for_latest(Duration::from_secs(30), &expected_wave2)
            .await,
        "Wave 2 must deliver only new/updated items with zero replay of untouched Wave 1 items, got {:?}",
        wave2_received.latest_by_id()
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor2.stop().await?;
    assert_eq!(
        wave2_received.latest_by_id(),
        expected_wave2,
        "every Wave 2 item (id, pk, value) must match as ingested with zero untouched Wave 1 replay"
    );
    Ok(())
}

/// Verifies `LatestVersion` completeness across updates, small `max_item_count` pagination, and a live physical split.
///
/// 1. Pre-split creates and updates reach their exact final `Item`s (`id`, `pk`, `value`) and checkpoint cleanly.
/// 2. After splitting into 2 physical partitions and writing post-split creates and updates, both child leases are owned and every item reaches its exact final version.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn latest_version_delivers_all_creates_and_updates_across_partition_split(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    assert_feed_ranges!(monitored, 1);
    let page_limit = MaxItemCountHint::Limit(NonZeroU32::new(2).unwrap());

    // Pre-split wave: 4 creates + 2 updates.
    let mut expected_pre = ItemMap::new();
    for i in 0..4 {
        let id = format!("lvsp-pre-{i}");
        let pk = format!("pk-pre-{i}");
        let item = Item::new(&id, &pk, 1);
        create_test_item(monitored.client(), &pk, &id, &item).await?;
        expected_pre.insert(id, item);
    }
    for i in [0usize, 2] {
        let id = format!("lvsp-pre-{i}");
        let pk = format!("pk-pre-{i}");
        let item = Item::new(&id, &pk, 2);
        replace_test_item(monitored.client(), &pk, &id, &item).await?;
        expected_pre.insert(id, item);
    }

    let received = ReceivedItems::new();
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-lv-split-complete-wl",
        "worker-lv-split",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_max_item_count(page_limit)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_acquired_handler(tracker.on_acquired())
    .with_lease_released_handler(tracker.on_released())
    .build()?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-lv-split-complete-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Pre-split creates and updates reach their exact final versions and checkpoint cleanly.
    processor.start().await?;
    assert!(
        received
            .wait_for_latest(Duration::from_secs(20), &expected_pre)
            .await,
        "pre-split creates and updates must all be delivered"
    );
    assert_eq!(received.latest_by_id(), expected_pre);
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);

    // Invariant 2: After splitting into 2 partitions, both child leases are owned and every item reaches its final version.
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);

    let mut expected_final = expected_pre;
    for i in 0..8 {
        let id = format!("lvsp-post-{i}");
        let pk = format!("pk-post-{i}");
        let item = Item::new(&id, &pk, 10);
        create_test_item(monitored.client(), &pk, &id, &item).await?;
        expected_final.insert(id, item);
    }
    for i in [0usize, 2, 4, 6] {
        let id = format!("lvsp-post-{i}");
        let pk = format!("pk-post-{i}");
        let item = Item::new(&id, &pk, 20);
        replace_test_item(monitored.client(), &pk, &id, &item).await?;
        expected_final.insert(id, item);
    }
    for i in [1usize, 3] {
        let id = format!("lvsp-pre-{i}");
        let pk = format!("pk-pre-{i}");
        let item = Item::new(&id, &pk, 3);
        replace_test_item(monitored.client(), &pk, &id, &item).await?;
        expected_final.insert(id, item);
    }

    assert!(
        wait_for(Duration::from_secs(30), || {
            tracker.owned_count() == 2 && received.latest_by_id() == expected_final
        })
        .await,
        "all post-split creates and updates must reach final versions across both child leases, got {:?}",
        received.latest_by_id()
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor.stop().await?;
    assert_eq!(tracker.owned_count(), 0);
    assert_eq!(
        received.latest_by_id(),
        expected_final,
        "every pre-split + post-split item (id, pk, value) must match its final ingested version"
    );
    Ok(())
}

/// Document model tolerant of empty or minimal `current` payloads on full-fidelity
/// delete envelopes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct AvadItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pk: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<i64>,
}

impl AvadItem {
    fn new(id: &str, pk: &str, value: i64) -> Self {
        Self {
            id: Some(id.to_owned()),
            pk: Some(pk.to_owned()),
            value: Some(value),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AvadEvent {
    id: String,
    pk: String,
    op: ChangeFeedOperationType,
    value: Option<i64>,
}

type AvadGroupedEvents = BTreeMap<String, Vec<(ChangeFeedOperationType, String, Option<i64>)>>;

fn extract_metadata_pk_string(value: &serde_json::Value) -> Option<String> {
    if let Some(arr) = value.as_array() {
        return arr.first().and_then(|v| v.as_str()).map(str::to_owned);
    }
    if let Some(obj) = value.as_object() {
        return obj.get("pk").and_then(|v| v.as_str()).map(str::to_owned);
    }
    value.as_str().map(str::to_owned)
}

fn collect_avad_events(
    events: Arc<Mutex<Vec<AvadEvent>>>,
) -> impl Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<AvadItem>>) -> HandlerFuture
       + Send
       + Sync
       + 'static {
    move |ctx, items: Vec<ChangeFeedItem<AvadItem>>| {
        let events = Arc::clone(&events);
        Box::pin(async move {
            let mut guard = events.lock().unwrap();
            for item in items {
                let op = item
                    .operation_type()
                    .expect("AllVersionsAndDeletes item must include metadata.operationType");
                let id = item
                    .current()
                    .and_then(|d| d.id.clone())
                    .or_else(|| item.metadata().and_then(|m| m.id().map(str::to_owned)))
                    .or_else(|| item.previous().and_then(|d| d.id.clone()))
                    .expect("AllVersionsAndDeletes item must carry item id");
                let pk = item
                    .current()
                    .and_then(|d| d.pk.clone())
                    .or_else(|| {
                        item.metadata()
                            .and_then(|m| m.partition_key())
                            .and_then(extract_metadata_pk_string)
                    })
                    .or_else(|| item.previous().and_then(|d| d.pk.clone()))
                    .expect("AllVersionsAndDeletes item must carry partition key");
                log_received_item(&ctx, &item, &id);
                let value = if op == ChangeFeedOperationType::Delete {
                    None
                } else {
                    item.current().and_then(|d| d.value)
                };
                guard.push(AvadEvent { id, pk, op, value });
            }
            Ok(())
        })
    }
}

fn group_avad_events(events: &[AvadEvent]) -> AvadGroupedEvents {
    let mut grouped = AvadGroupedEvents::new();
    for event in events {
        grouped.entry(event.id.clone()).or_default().push((
            event.op,
            event.pk.clone(),
            event.value,
        ));
    }
    grouped
}

async fn wait_for_avad_baseline(
    tap: &HttpTap,
    monitor: &ChangeFeedProcessorMonitor,
) -> SpecResult<bool> {
    let a_im_header = HeaderName::from_static("a-im");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        let has_full_fidelity_header = tap.records().into_iter().any(|r| {
            r.is("ChangeFeedItem")
                && r.headers.as_ref().is_some_and(|headers| {
                    headers
                        .get_optional_str(&a_im_header)
                        .is_some_and(|v| v.eq_ignore_ascii_case("Full-Fidelity Feed"))
                })
        });
        if has_full_fidelity_header {
            let states = monitor.leases().await?;
            if !states.is_empty() && states.iter().all(|s| s.has_checkpoint()) {
                return Ok(true);
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(false)
}

/// Verifies `AllVersionsAndDeletes` (Eager) delivers every intermediate `Create`, `Replace`, and `Delete` across restart.
///
/// 1. Starting from `Now` emits `A-IM: Full-Fidelity Feed`, persists the baseline checkpoint, and skips pre-start documents.
/// 2. Wave 1 paginates across `max_item_count = 2` and delivers every `Create`, intermediate `Replace` (`v1 -> v2 -> v3`), and `Delete` in exact per-item order.
/// 3. Restarting delivers only post-stop Wave 2 creates, replaces, and deletes in order with zero Wave 1 replay.
#[spec_test]
#[requires(FullFidelityChangeFeed)]
pub async fn all_versions_and_deletes_delivers_every_create_replace_and_delete_across_restart(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let page_limit = MaxItemCountHint::Limit(NonZeroU32::new(2).unwrap());

    // Seed pre-start documents that StartFrom::Now must skip.
    for i in 0..2 {
        let id = format!("pre-{i}");
        let pk = format!("pk-pre-{i}");
        create_test_item(monitored.client(), &pk, &id, &AvadItem::new(&id, &pk, 0)).await?;
    }

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-avad-complete-wl",
        ChangeFeedMode::AllVersionsAndDeletes,
    )?;

    let wave1_events = Arc::new(Mutex::new(Vec::<AvadEvent>::new()));
    let processor1 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-avad-complete-wl",
        "worker-avad-1",
        ChangeFeedMode::AllVersionsAndDeletes,
        collect_avad_events(Arc::clone(&wave1_events)),
    )
    .with_start_from(ChangeFeedStartFrom::Now)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_max_item_count(page_limit)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    // Invariant 1: StartFrom::Now sends A-IM: Full-Fidelity Feed, persists baseline, and skips pre-start documents.
    tap.clear();
    processor1.start().await?;
    assert!(
        wait_for_avad_baseline(&tap, &monitor).await?,
        "AVAD processor must send A-IM: Full-Fidelity Feed and persist initial Now checkpoint"
    );

    // Invariant 2: Wave 1 delivers every Create, intermediate Replace (v1 -> v2 -> v3), and Delete in order.
    for i in 0..3 {
        let id = format!("avad-{i}");
        let pk = format!("pk-{i}");
        create_test_item(monitored.client(), &pk, &id, &AvadItem::new(&id, &pk, 1)).await?;
        replace_test_item(monitored.client(), &pk, &id, &AvadItem::new(&id, &pk, 2)).await?;
        replace_test_item(monitored.client(), &pk, &id, &AvadItem::new(&id, &pk, 3)).await?;
    }
    delete_test_item(monitored.client(), "pk-0", "avad-0").await?;

    assert!(
        wait_for(Duration::from_secs(60), || {
            wave1_events.lock().unwrap().len() >= 10
        })
        .await,
        "Wave 1 must deliver all 10 AVAD events (3 creates + 6 replaces + 1 delete), got {:?}",
        *wave1_events.lock().unwrap()
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor1.stop().await?;

    let expected_wave1 = BTreeMap::from([
        (
            "avad-0".to_owned(),
            vec![
                (ChangeFeedOperationType::Create, "pk-0".to_owned(), Some(1)),
                (ChangeFeedOperationType::Replace, "pk-0".to_owned(), Some(2)),
                (ChangeFeedOperationType::Replace, "pk-0".to_owned(), Some(3)),
                (ChangeFeedOperationType::Delete, "pk-0".to_owned(), None),
            ],
        ),
        (
            "avad-1".to_owned(),
            vec![
                (ChangeFeedOperationType::Create, "pk-1".to_owned(), Some(1)),
                (ChangeFeedOperationType::Replace, "pk-1".to_owned(), Some(2)),
                (ChangeFeedOperationType::Replace, "pk-1".to_owned(), Some(3)),
            ],
        ),
        (
            "avad-2".to_owned(),
            vec![
                (ChangeFeedOperationType::Create, "pk-2".to_owned(), Some(1)),
                (ChangeFeedOperationType::Replace, "pk-2".to_owned(), Some(2)),
                (ChangeFeedOperationType::Replace, "pk-2".to_owned(), Some(3)),
            ],
        ),
    ]);
    assert_eq!(
        group_avad_events(&wave1_events.lock().unwrap()),
        expected_wave1,
        "Wave 1 must deliver every create, intermediate replace, and delete in order with zero pre-start events"
    );

    // Invariant 3: Restarting delivers only post-stop Wave 2 events in order with zero Wave 1 replay.
    replace_test_item(
        monitored.client(),
        "pk-1",
        "avad-1",
        &AvadItem::new("avad-1", "pk-1", 4),
    )
    .await?;
    delete_test_item(monitored.client(), "pk-1", "avad-1").await?;
    create_test_item(
        monitored.client(),
        "pk-3",
        "avad-3",
        &AvadItem::new("avad-3", "pk-3", 1),
    )
    .await?;
    replace_test_item(
        monitored.client(),
        "pk-3",
        "avad-3",
        &AvadItem::new("avad-3", "pk-3", 2),
    )
    .await?;

    let wave2_events = Arc::new(Mutex::new(Vec::<AvadEvent>::new()));
    let processor2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-avad-complete-wl",
        "worker-avad-2",
        ChangeFeedMode::AllVersionsAndDeletes,
        collect_avad_events(Arc::clone(&wave2_events)),
    )
    .with_start_from(ChangeFeedStartFrom::Now)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_max_item_count(page_limit)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor2.start().await?;
    assert!(
        wait_for(Duration::from_secs(60), || {
            wave2_events.lock().unwrap().len() >= 4
        })
        .await,
        "Wave 2 must deliver all 4 AVAD events after restart, got {:?}",
        *wave2_events.lock().unwrap()
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor2.stop().await?;

    let expected_wave2 = BTreeMap::from([
        (
            "avad-1".to_owned(),
            vec![
                (ChangeFeedOperationType::Replace, "pk-1".to_owned(), Some(4)),
                (ChangeFeedOperationType::Delete, "pk-1".to_owned(), None),
            ],
        ),
        (
            "avad-3".to_owned(),
            vec![
                (ChangeFeedOperationType::Create, "pk-3".to_owned(), Some(1)),
                (ChangeFeedOperationType::Replace, "pk-3".to_owned(), Some(2)),
            ],
        ),
    ]);
    assert_eq!(
        group_avad_events(&wave2_events.lock().unwrap()),
        expected_wave2,
        "Wave 2 after restart must deliver every new create, replace, and delete with zero replay"
    );
    Ok(())
}

/// Verifies `AllVersionsAndDeletes` under default Deferred checkpointing flushes atomically on `stop()` without replay.
///
/// 1. Starting from `Now` sends `A-IM: Full-Fidelity Feed`, persists the baseline checkpoint, and skips pre-start documents.
/// 2. Wave 1 intermediate `Create`, `Replace`, and `Delete` events stay in memory with zero lease `ReplaceItem` writes before `stop()`.
/// 3. `stop()` executes exactly 1 atomic Flush+Release `ReplaceItem` per lease while delivering Wave 1 in exact order.
/// 4. Restarting delivers only post-stop Wave 2 events in order with zero Wave 1 replay.
#[spec_test]
#[requires(FullFidelityChangeFeed)]
pub async fn all_versions_and_deletes_deferred_flushes_atomically_on_stop_without_replay(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let page_limit = MaxItemCountHint::Limit(NonZeroU32::new(2).unwrap());

    // Seed pre-start item that StartFrom::Now must skip.
    create_test_item(
        monitored.client(),
        "pk-pre",
        "pre-def-0",
        &AvadItem::new("pre-def-0", "pk-pre", 0),
    )
    .await?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-avad-deferred-wl",
        ChangeFeedMode::AllVersionsAndDeletes,
    )?;

    let wave1_events = Arc::new(Mutex::new(Vec::<AvadEvent>::new()));
    let processor1 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-avad-deferred-wl",
        "worker-avad-def-1",
        ChangeFeedMode::AllVersionsAndDeletes,
        collect_avad_events(Arc::clone(&wave1_events)),
    )
    .with_start_from(ChangeFeedStartFrom::Now)
    .with_max_item_count(page_limit)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    // Invariant 1: StartFrom::Now sends A-IM: Full-Fidelity Feed, persists baseline, and skips pre-start items.
    tap.clear();
    processor1.start().await?;
    assert!(
        wait_for_avad_baseline(&tap, &monitor).await?,
        "AVAD Deferred processor must send A-IM: Full-Fidelity Feed and persist initial Now baseline"
    );

    // Invariant 2: Wave 1 AVAD events stay in Deferred memory with zero lease ReplaceItem writes before stop().
    tap.clear();
    create_test_item(
        monitored.client(),
        "pk-0",
        "avad-d0",
        &AvadItem::new("avad-d0", "pk-0", 1),
    )
    .await?;
    replace_test_item(
        monitored.client(),
        "pk-0",
        "avad-d0",
        &AvadItem::new("avad-d0", "pk-0", 2),
    )
    .await?;
    replace_test_item(
        monitored.client(),
        "pk-0",
        "avad-d0",
        &AvadItem::new("avad-d0", "pk-0", 3),
    )
    .await?;
    delete_test_item(monitored.client(), "pk-0", "avad-d0").await?;
    create_test_item(
        monitored.client(),
        "pk-1",
        "avad-d1",
        &AvadItem::new("avad-d1", "pk-1", 1),
    )
    .await?;
    replace_test_item(
        monitored.client(),
        "pk-1",
        "avad-d1",
        &AvadItem::new("avad-d1", "pk-1", 2),
    )
    .await?;

    assert!(
        wait_for(Duration::from_secs(60), || {
            wave1_events.lock().unwrap().len() >= 6
                && has_change_feed_304_after_last_200(&tap, monitored.name())
        })
        .await,
        "Wave 1 must deliver all 6 AVAD events under Deferred mode, got {:?}",
        *wave1_events.lock().unwrap()
    );
    assert_lease_replaces!(
        tap,
        leases,
        0,
        "Deferred AVAD mode must keep Wave 1 checkpoints in memory before stop()"
    );

    // Invariant 3: stop() performs exactly 1 atomic Flush+Release ReplaceItem per lease and Wave 1 matches exact order.
    tap.clear();
    processor1.stop().await?;
    let expected_leases = monitored.feed_range_count().await?;
    assert_lease_replaces!(
        tap,
        leases,
        expected_leases,
        "AVAD Deferred stop() must execute exactly 1 atomic Flush+Release ReplaceItem per lease"
    );

    let expected_wave1 = BTreeMap::from([
        (
            "avad-d0".to_owned(),
            vec![
                (ChangeFeedOperationType::Create, "pk-0".to_owned(), Some(1)),
                (ChangeFeedOperationType::Replace, "pk-0".to_owned(), Some(2)),
                (ChangeFeedOperationType::Replace, "pk-0".to_owned(), Some(3)),
                (ChangeFeedOperationType::Delete, "pk-0".to_owned(), None),
            ],
        ),
        (
            "avad-d1".to_owned(),
            vec![
                (ChangeFeedOperationType::Create, "pk-1".to_owned(), Some(1)),
                (ChangeFeedOperationType::Replace, "pk-1".to_owned(), Some(2)),
            ],
        ),
    ]);
    assert_eq!(
        group_avad_events(&wave1_events.lock().unwrap()),
        expected_wave1,
        "Deferred AVAD Wave 1 must deliver every create, intermediate replace, and delete with zero pre-start items"
    );

    // Invariant 4: Restarting delivers only post-stop Wave 2 events in order with zero Wave 1 replay.
    replace_test_item(
        monitored.client(),
        "pk-1",
        "avad-d1",
        &AvadItem::new("avad-d1", "pk-1", 3),
    )
    .await?;
    delete_test_item(monitored.client(), "pk-1", "avad-d1").await?;
    create_test_item(
        monitored.client(),
        "pk-2",
        "avad-d2",
        &AvadItem::new("avad-d2", "pk-2", 1),
    )
    .await?;
    replace_test_item(
        monitored.client(),
        "pk-2",
        "avad-d2",
        &AvadItem::new("avad-d2", "pk-2", 2),
    )
    .await?;

    let wave2_events = Arc::new(Mutex::new(Vec::<AvadEvent>::new()));
    let processor2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-avad-deferred-wl",
        "worker-avad-def-2",
        ChangeFeedMode::AllVersionsAndDeletes,
        collect_avad_events(Arc::clone(&wave2_events)),
    )
    .with_start_from(ChangeFeedStartFrom::Now)
    .with_max_item_count(page_limit)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    tap.clear();
    processor2.start().await?;
    assert!(
        wait_for(Duration::from_secs(60), || {
            wave2_events.lock().unwrap().len() >= 4
                && has_change_feed_304_after_last_200(&tap, monitored.name())
        })
        .await,
        "Deferred AVAD Wave 2 must deliver all 4 post-stop events, got {:?}",
        *wave2_events.lock().unwrap()
    );
    processor2.stop().await?;

    let expected_wave2 = BTreeMap::from([
        (
            "avad-d1".to_owned(),
            vec![
                (ChangeFeedOperationType::Replace, "pk-1".to_owned(), Some(3)),
                (ChangeFeedOperationType::Delete, "pk-1".to_owned(), None),
            ],
        ),
        (
            "avad-d2".to_owned(),
            vec![
                (ChangeFeedOperationType::Create, "pk-2".to_owned(), Some(1)),
                (ChangeFeedOperationType::Replace, "pk-2".to_owned(), Some(2)),
            ],
        ),
    ]);
    assert_eq!(
        group_avad_events(&wave2_events.lock().unwrap()),
        expected_wave2,
        "Deferred AVAD restart must deliver only post-stop events with zero replay"
    );
    Ok(())
}

// =============================================================================
// Multi-Worker Scaling, Parallel Callbacks, and Concurrent Workloads (0036/0037)
// =============================================================================

async fn write_items_distinct_pks(
    container: &ContainerClient,
    prefix: &str,
    count: usize,
    value: i64,
) -> SpecResult<ItemMap> {
    let mut ingested = ItemMap::new();
    for i in 0..count {
        let id = format!("{prefix}-{i}");
        let pk = format!("{prefix}-pk-{i}");
        let item = Item::new(&id, &pk, value);
        create_test_item(container, &pk, &id, &item).await?;
        ingested.insert(id, item);
    }
    Ok(ingested)
}

fn is_balanced_within_one(counts: &[usize], total: usize) -> bool {
    if counts.is_empty() {
        return false;
    }
    let sum: usize = counts.iter().sum();
    let min = counts.iter().copied().min().unwrap_or(0);
    let max = counts.iter().copied().max().unwrap_or(0);
    sum == total && (max - min) <= 1
}

/// Verifies multi-worker `LatestVersion` scale-out (`1 -> 3`) and graceful scale-in (`3 -> 2`) rebalance leases and deliver every final version (`E-MW-01`).
///
/// 1. Worker 1 starts alone on a `>= 4`-partition container, owns all leases, and delivers Wave 1 creates and updates at their exact final versions.
/// 2. Scaling out `1 -> 3` rebalances lease ownership within `±1` across all 3 workers and delivers Wave 2 creates and updates at their exact final versions.
/// 3. Gracefully scaling in `3 -> 2` releases Worker 3's leases immediately, rebalances all leases within `±1` across Workers 1 and 2, and delivers Wave 3 creates.
/// 4. Stopping the remaining workers releases every lease with exact 1:1 acquired/released callback balance and final `latest_by_id()` equality.
#[spec_test]
pub async fn multi_worker_latest_version_rebalances_and_delivers_all_changes_across_scale_out_and_scale_in(
    #[profile(multi_partition)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ranges = monitored.feed_range_count().await?;
    assert!(
        ranges >= 4,
        "multi_partition profile must provision >= 4 partitions, got {ranges}"
    );

    let received = ReceivedItems::new();
    let page_limit = MaxItemCountHint::Limit(NonZeroU32::new(4).unwrap());
    let make_worker = |name: &str, tracker: &OwnedLeaseTracker| {
        ChangeFeedProcessorBuilder::new(
            monitored.client().clone(),
            LeaseStoreOptions::cosmos_db(leases.client().clone()),
            "cfp-mw01-wl",
            name,
            ChangeFeedMode::LatestVersion,
            received.handler(),
        )
        .with_start_from(ChangeFeedStartFrom::Beginning)
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_max_item_count(page_limit)
        .with_feed_poll_delay(Duration::from_millis(50))
        .with_lease_renew_interval(Duration::from_secs(1))
        .with_lease_expiration_interval(Duration::from_secs(6))
        .with_lease_acquire_interval(Duration::from_secs(1))
        .with_lease_acquired_handler(tracker.on_acquired())
        .with_lease_released_handler(tracker.on_released())
        .build()
    };

    let t1 = OwnedLeaseTracker::default();
    let t2 = OwnedLeaseTracker::default();
    let t3 = OwnedLeaseTracker::default();
    let w1 = make_worker("worker-mw01-1", &t1)?;
    let w2 = make_worker("worker-mw01-2", &t2)?;
    let w3 = make_worker("worker-mw01-3", &t3)?;

    // Invariant 1: Worker 1 owns all leases alone and delivers Wave 1 creates and updates at exact final versions.
    w1.start().await?;
    assert!(
        wait_for(Duration::from_secs(20), || t1.owned_count() == ranges).await,
        "w1 must own all {ranges} leases initially, got {}",
        t1.owned_count()
    );

    let mut expected = ItemMap::new();
    for i in 0..16 {
        let id = format!("mw01-w1-{i}");
        let pk = format!("mw01-pk-{i}");
        let item = Item::new(&id, &pk, 1);
        create_test_item(monitored.client(), &pk, &id, &item).await?;
        expected.insert(id, item);
    }
    for i in (0..16).step_by(2) {
        let id = format!("mw01-w1-{i}");
        let pk = format!("mw01-pk-{i}");
        let item = Item::new(&id, &pk, 2);
        replace_test_item(monitored.client(), &pk, &id, &item).await?;
        expected.insert(id, item);
    }
    assert!(
        received
            .wait_for_latest(Duration::from_secs(30), &expected)
            .await,
        "Wave 1 must deliver all 16 final versions, got {:?}",
        received.latest_by_id()
    );
    assert_eq!(
        received.latest_by_id(),
        expected,
        "every Wave 1 item (id, pk, value) must match its final ingested version"
    );

    // Invariant 2: Scaling out 1 -> 3 rebalances within +/-1 across all 3 workers and delivers Wave 2 final versions.
    w2.start().await?;
    w3.start().await?;
    assert!(
        wait_for(Duration::from_secs(45), || {
            let c = [t1.owned_count(), t2.owned_count(), t3.owned_count()];
            is_balanced_within_one(&c, ranges) && c.iter().all(|&n| n >= 1)
        })
        .await,
        "3 workers must rebalance within +/-1 across {ranges} leases, got [{}, {}, {}]",
        t1.owned_count(),
        t2.owned_count(),
        t3.owned_count()
    );

    for i in 0..12 {
        let id = format!("mw01-w2-{i}");
        let pk = format!("mw01-w2-pk-{i}");
        let item = Item::new(&id, &pk, 10);
        create_test_item(monitored.client(), &pk, &id, &item).await?;
        expected.insert(id, item);
    }
    for i in [1usize, 3, 5, 7] {
        let id = format!("mw01-w1-{i}");
        let pk = format!("mw01-pk-{i}");
        let item = Item::new(&id, &pk, 3);
        replace_test_item(monitored.client(), &pk, &id, &item).await?;
        expected.insert(id, item);
    }
    assert!(
        received
            .wait_for_latest(Duration::from_secs(30), &expected)
            .await,
        "Wave 2 must deliver all final versions across 3 workers"
    );
    assert_eq!(
        received.latest_by_id(),
        expected,
        "every Wave 2 item (id, pk, value) must match its final ingested version"
    );

    // Invariant 3: Graceful scale-in 3 -> 2 releases w3 immediately, rebalances w1 & w2 within +/-1, and delivers Wave 3.
    w3.stop().await?;
    assert_eq!(t3.owned_count(), 0);
    assert!(
        wait_for(Duration::from_secs(30), || {
            let c = [t1.owned_count(), t2.owned_count()];
            is_balanced_within_one(&c, ranges)
        })
        .await,
        "w1 & w2 must absorb w3's released leases within +/-1, got [{}, {}]",
        t1.owned_count(),
        t2.owned_count()
    );

    for i in 0..8 {
        let id = format!("mw01-w3-{i}");
        let pk = format!("mw01-w3-pk-{i}");
        let item = Item::new(&id, &pk, 20);
        create_test_item(monitored.client(), &pk, &id, &item).await?;
        expected.insert(id, item);
    }
    assert!(
        received
            .wait_for_latest(Duration::from_secs(30), &expected)
            .await,
        "Wave 3 must deliver all final versions with zero missing changes"
    );
    assert_eq!(
        received.latest_by_id(),
        expected,
        "every Wave 3 item (id, pk, value) must match its final ingested version"
    );

    // Invariant 4: Stopping remaining workers releases all leases with exact 1:1 acquired/released balance.
    w1.stop().await?;
    w2.stop().await?;
    assert_eq!(t1.owned_count(), 0);
    assert_eq!(t2.owned_count(), 0);
    assert_eq!(t1.acquired_events(), t1.released_events());
    assert_eq!(t2.acquired_events(), t2.released_events());
    assert_eq!(t3.acquired_events(), t3.released_events());
    assert_eq!(received.latest_by_id(), expected);
    Ok(())
}

/// Verifies multi-worker `AllVersionsAndDeletes` delivers every `Create`, `Replace`, and `Delete` across scale-out and graceful scale-in (`E-MW-02`).
///
/// 1. Worker 1 establishes the `Now` baseline (`A-IM: Full-Fidelity Feed`) across all `>= 4` partitions and delivers all 12 Wave 1 events in per-document order.
/// 2. Scaling out `1 -> 3` rebalances leases within `±1` across all 3 workers and delivers all 12 Wave 2 Create/Replace/Delete events.
/// 3. Gracefully scaling in `3 -> 2` rebalances leases within `±1` across Workers 1 and 2 and delivers all Wave 3 Create/Replace events.
#[spec_test]
#[requires(FullFidelityChangeFeed)]
pub async fn multi_worker_all_versions_and_deletes_delivers_every_event_across_rebalance(
    #[profile(multi_partition)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let ranges = monitored.feed_range_count().await?;
    assert!(ranges >= 4);

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw02-wl",
        ChangeFeedMode::AllVersionsAndDeletes,
    )?;

    let events = Arc::new(Mutex::new(Vec::<AvadEvent>::new()));
    let make_worker = |name: &str, tracker: &OwnedLeaseTracker| {
        ChangeFeedProcessorBuilder::new(
            monitored.client().clone(),
            LeaseStoreOptions::cosmos_db(leases.client().clone()),
            "cfp-mw02-wl",
            name,
            ChangeFeedMode::AllVersionsAndDeletes,
            collect_avad_events(Arc::clone(&events)),
        )
        .with_start_from(ChangeFeedStartFrom::Now)
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_max_item_count(MaxItemCountHint::Limit(NonZeroU32::new(4).unwrap()))
        .with_feed_poll_delay(Duration::from_millis(50))
        .with_lease_renew_interval(Duration::from_secs(1))
        .with_lease_expiration_interval(Duration::from_secs(6))
        .with_lease_acquire_interval(Duration::from_secs(1))
        .with_lease_acquired_handler(tracker.on_acquired())
        .with_lease_released_handler(tracker.on_released())
        .build()
    };

    let t1 = OwnedLeaseTracker::default();
    let t2 = OwnedLeaseTracker::default();
    let t3 = OwnedLeaseTracker::default();
    let w1 = make_worker("worker-mw02-1", &t1)?;
    let w2 = make_worker("worker-mw02-2", &t2)?;
    let w3 = make_worker("worker-mw02-3", &t3)?;

    // Invariant 1: Worker 1 establishes the AVAD Now baseline and delivers all 12 Wave 1 events in order.
    tap.clear();
    w1.start().await?;
    assert!(
        wait_for_avad_baseline(&tap, &monitor).await?,
        "AVAD multi-worker baseline must emit A-IM: Full-Fidelity Feed and checkpoint all {ranges} leases"
    );

    let mut expected = AvadGroupedEvents::new();
    let write_lifecycle = |prefix: &str, count: usize| {
        let mut ops = Vec::new();
        for i in 0..count {
            let id = format!("{prefix}-{i}");
            let pk = format!("{prefix}-pk-{i}");
            ops.push((id, pk));
        }
        ops
    };

    for (id, pk) in write_lifecycle("mw02-w1", 4) {
        create_test_item(monitored.client(), &pk, &id, &AvadItem::new(&id, &pk, 1)).await?;
        replace_test_item(monitored.client(), &pk, &id, &AvadItem::new(&id, &pk, 2)).await?;
        delete_test_item(monitored.client(), &pk, &id).await?;
        expected.insert(
            id,
            vec![
                (ChangeFeedOperationType::Create, pk.clone(), Some(1)),
                (ChangeFeedOperationType::Replace, pk.clone(), Some(2)),
                (ChangeFeedOperationType::Delete, pk, None),
            ],
        );
    }

    let check_all_present = |expected: &AvadGroupedEvents, actual: &[AvadEvent]| -> bool {
        let grouped = group_avad_events(actual);
        expected.iter().all(|(id, exp_seq)| {
            grouped.get(id).is_some_and(|got| {
                // Allow at-least-once replay of an item across steals while verifying
                // every expected event occurs in monotonic subsequence order.
                let mut idx = 0usize;
                for ev in got {
                    if idx < exp_seq.len() && ev == &exp_seq[idx] {
                        idx += 1;
                    }
                }
                idx == exp_seq.len()
            })
        })
    };

    assert!(
        wait_for(Duration::from_secs(45), || {
            check_all_present(&expected, &events.lock().unwrap())
        })
        .await,
        "AVAD Wave 1 must deliver all 12 events"
    );

    // Invariant 2: Scaling out 1 -> 3 rebalances within +/-1 and delivers all 12 Wave 2 Create/Replace/Delete events.
    w2.start().await?;
    w3.start().await?;
    assert!(
        wait_for(Duration::from_secs(45), || {
            let c = [t1.owned_count(), t2.owned_count(), t3.owned_count()];
            is_balanced_within_one(&c, ranges) && c.iter().all(|&n| n >= 1)
        })
        .await,
        "3 AVAD workers must rebalance within +/-1"
    );

    for (id, pk) in write_lifecycle("mw02-w2", 4) {
        create_test_item(monitored.client(), &pk, &id, &AvadItem::new(&id, &pk, 1)).await?;
        replace_test_item(monitored.client(), &pk, &id, &AvadItem::new(&id, &pk, 2)).await?;
        delete_test_item(monitored.client(), &pk, &id).await?;
        expected.insert(
            id,
            vec![
                (ChangeFeedOperationType::Create, pk.clone(), Some(1)),
                (ChangeFeedOperationType::Replace, pk.clone(), Some(2)),
                (ChangeFeedOperationType::Delete, pk, None),
            ],
        );
    }
    assert!(
        wait_for(Duration::from_secs(45), || {
            check_all_present(&expected, &events.lock().unwrap())
        })
        .await,
        "AVAD Wave 2 must deliver every Create, Replace, and Delete across 3 workers"
    );

    // Invariant 3: Graceful scale-in 3 -> 2 rebalances within +/-1 and delivers all Wave 3 Create/Replace events.
    w3.stop().await?;
    assert!(
        wait_for(Duration::from_secs(30), || {
            let c = [t1.owned_count(), t2.owned_count()];
            is_balanced_within_one(&c, ranges)
        })
        .await
    );
    for (id, pk) in write_lifecycle("mw02-w3", 4) {
        create_test_item(monitored.client(), &pk, &id, &AvadItem::new(&id, &pk, 1)).await?;
        replace_test_item(monitored.client(), &pk, &id, &AvadItem::new(&id, &pk, 2)).await?;
        expected.insert(
            id,
            vec![
                (ChangeFeedOperationType::Create, pk.clone(), Some(1)),
                (ChangeFeedOperationType::Replace, pk.clone(), Some(2)),
            ],
        );
    }
    assert!(
        wait_for(Duration::from_secs(45), || {
            check_all_present(&expected, &events.lock().unwrap())
        })
        .await,
        "AVAD Wave 3 must deliver every event after graceful scale-in"
    );

    w1.stop().await?;
    w2.stop().await?;
    Ok(())
}

/// Verifies a surviving worker takes over orphaned leases after `lease_expiration_interval` without data loss (`E-MW-03`).
///
/// 1. Worker 1 delivers all Wave 1 items once cleanly before its lease-store mutations are cut off and it is dropped.
/// 2. After the abrupt drop, the lease remains orphaned in storage with `owner == Some("worker-mw03-1")`.
/// 3. Worker 2 takes over the expired lease, delivers all post-crash writes unchanged with zero data loss, and releases cleanly on `stop()`.
#[spec_test]
pub async fn multi_worker_crash_takeover_recovers_orphaned_leases_without_data_loss(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let w1_crashed = Arc::new(AtomicBool::new(false));
    let w1_leases = leases
        .client_with_faults([faults::error(
            Op::ReplaceItem,
            FaultInjectionErrorType::ServiceUnavailable,
        )
        .when_enabled(Arc::clone(&w1_crashed))])
        .await?;

    let received = ReceivedItems::new();
    let w1 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(w1_leases),
        "cfp-mw03-wl",
        "worker-mw03-1",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_renew_interval(Duration::from_secs(1))
    .with_lease_expiration_interval(Duration::from_secs(4))
    .with_lease_acquire_interval(Duration::from_secs(1))
    .build()?;

    // Invariant 1: Worker 1 delivers all Wave 1 items once cleanly before abrupt crash simulation.
    let ingested_w1 = write_items(monitored.client(), "mw03-w1", 3).await?;
    w1.start().await?;
    assert!(
        received
            .wait_for_exact_and_304(
                Duration::from_secs(20),
                &ingested_w1,
                &tap,
                monitored.name()
            )
            .await
    );
    assert_items_unordered!(received.all_deliveries(), ingested_w1.values().cloned());

    // Invariant 2: Cutting off lease writes and dropping Worker 1 leaves the lease orphaned in storage.
    w1_crashed.store(true, Ordering::SeqCst);
    drop(w1);

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw03-wl",
        ChangeFeedMode::LatestVersion,
    )?;
    assert!(
        monitor
            .leases()
            .await?
            .iter()
            .all(|s| s.owner() == Some("worker-mw03-1")),
        "crashed worker lease must remain orphaned in storage"
    );

    // Invariant 3: Worker 2 takes over after lease expiration, delivers all post-crash writes unchanged, and stops cleanly.
    let ingested_w2 = write_items(monitored.client(), "mw03-w2", 4).await?;
    let ingested_all = union_items([ingested_w1, ingested_w2]);

    let t2 = OwnedLeaseTracker::default();
    let w2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw03-wl",
        "worker-mw03-2",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_renew_interval(Duration::from_secs(1))
    .with_lease_expiration_interval(Duration::from_secs(4))
    .with_lease_acquire_interval(Duration::from_secs(1))
    .with_lease_acquired_handler(t2.on_acquired())
    .with_lease_released_handler(t2.on_released())
    .build()?;

    w2.start().await?;
    assert!(
        wait_for(Duration::from_secs(25), || {
            t2.owned_count() == 1 && received.latest_by_id() == ingested_all
        })
        .await,
        "w2 must take over orphaned lease after expiration and deliver all post-crash writes"
    );
    assert_eq!(
        received.latest_by_id(),
        ingested_all,
        "every pre-crash and post-crash item (id, pk, value) must match as ingested"
    );
    w2.stop().await?;
    assert_eq!(t2.owned_count(), 0);
    assert_eq!(received.latest_by_id(), ingested_all);
    Ok(())
}

/// Verifies `max_scale_count` caps per-worker lease ownership and leaves excess leases unowned until an uncapped worker joins (`E-MW-04`).
///
/// 1. Workers 1 and 2 (`max_scale_count = 1`) acquire 1 lease each, leaving `ranges - 2` leases unowned in `ChangeFeedProcessorMonitor::leases()`.
/// 2. Joining an uncapped Worker 3 absorbs all remaining unowned leases while Workers 1 and 2 stay capped at `<= 1`, leaving `0` unowned leases.
/// 3. Every ingested item is delivered exactly once across the fleet with zero misses or unexpected replays, and all workers stop cleanly.
#[spec_test]
pub async fn multi_worker_max_scale_count_caps_ownership_and_surfaces_unowned_leases(
    #[profile(multi_partition)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ranges = monitored.feed_range_count().await?;
    assert!(ranges >= 4);

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw04-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    let received = ReceivedItems::new();
    let make_capped = |name: &str, tracker: &OwnedLeaseTracker| {
        ChangeFeedProcessorBuilder::new(
            monitored.client().clone(),
            LeaseStoreOptions::cosmos_db(leases.client().clone()),
            "cfp-mw04-wl",
            name,
            ChangeFeedMode::LatestVersion,
            received.handler(),
        )
        .with_start_from(ChangeFeedStartFrom::Beginning)
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(50))
        .with_lease_acquire_interval(Duration::from_secs(1))
        .with_max_scale_count(NonZeroUsize::new(1).unwrap())
        .with_lease_acquired_handler(tracker.on_acquired())
        .with_lease_released_handler(tracker.on_released())
        .build()
    };

    // Invariant 1: Capped workers acquire 1 lease each and leave ranges - 2 leases unowned in storage.
    let t1 = OwnedLeaseTracker::default();
    let t2 = OwnedLeaseTracker::default();
    let w1 = make_capped("worker-mw04-1", &t1)?;
    let w2 = make_capped("worker-mw04-2", &t2)?;
    w1.start().await?;
    w2.start().await?;

    assert!(
        wait_for(Duration::from_secs(25), || {
            t1.owned_count() == 1 && t2.owned_count() == 1
        })
        .await,
        "capped workers must own 1 lease each, got ({}, {})",
        t1.owned_count(),
        t2.owned_count()
    );
    let states_capped = monitor.leases().await?;
    assert_eq!(states_capped.len(), ranges);
    assert_eq!(
        states_capped.iter().filter(|s| s.owner().is_none()).count(),
        ranges - 2,
        "excess {} leases must remain unowned while fleet is capped",
        ranges - 2
    );

    // Invariant 2: Uncapped Worker 3 absorbs remaining unowned leases while w1 & w2 remain capped at <= 1.
    let ingested = write_items_distinct_pks(monitored.client(), "mw04", 20, 1).await?;

    let t3 = OwnedLeaseTracker::default();
    let w3 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw04-wl",
        "worker-mw04-uncapped",
        ChangeFeedMode::LatestVersion,
        received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_acquire_interval(Duration::from_secs(1))
    .with_lease_acquired_handler(t3.on_acquired())
    .with_lease_released_handler(t3.on_released())
    .build()?;
    w3.start().await?;

    assert!(
        wait_for(Duration::from_secs(30), || {
            received.latest_by_id() == ingested
                && t1.owned_count() <= 1
                && t2.owned_count() <= 1
                && t1.owned_count() + t2.owned_count() + t3.owned_count() == ranges
        })
        .await,
        "uncapped worker must absorb remaining leases and drain all 20 writes"
    );
    let states_after = monitor.leases().await?;
    assert_eq!(
        states_after.iter().filter(|s| s.owner().is_none()).count(),
        0,
        "all leases must be owned once uncapped worker joins"
    );

    // Invariant 3: Every ingested item is delivered exactly once and all workers stop cleanly.
    assert_items_unordered!(received.all_deliveries(), ingested.values().cloned());

    w1.stop().await?;
    w2.stop().await?;
    w3.stop().await?;
    assert_items_unordered!(received.all_deliveries(), ingested.values().cloned());
    Ok(())
}

/// Verifies duplicate `worker_name` instances stay fenced via distinct `owner_instance_id`s and report conflicts via `with_error_handler` (`E-MW-05`).
///
/// 1. Two live workers sharing `worker_name` balance all `>= 4` leases within `±1` instead of collapsing to `W = 1`.
/// 2. Both workers detect the duplicate name and invoke `with_error_handler` (`lease_token == None`, `409 Conflict`, `"duplicate_worker_name"`).
/// 3. Every ingested item is delivered unchanged across the fenced twins and both workers stop cleanly.
#[spec_test]
pub async fn multi_worker_duplicate_worker_name_is_fenced_and_reported(
    #[profile(multi_partition)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ranges = monitored.feed_range_count().await?;
    assert!(ranges >= 4);

    let received = ReceivedItems::new();
    let make_twin = |tracker: &OwnedLeaseTracker, dup_detected: Arc<AtomicBool>| {
        ChangeFeedProcessorBuilder::new(
            monitored.client().clone(),
            LeaseStoreOptions::cosmos_db(leases.client().clone()),
            "cfp-mw05-wl",
            "duplicate-static-worker",
            ChangeFeedMode::LatestVersion,
            received.handler(),
        )
        .with_start_from(ChangeFeedStartFrom::Beginning)
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(50))
        .with_lease_renew_interval(Duration::from_secs(1))
        .with_lease_expiration_interval(Duration::from_secs(6))
        .with_lease_acquire_interval(Duration::from_secs(1))
        .with_lease_acquired_handler(tracker.on_acquired())
        .with_lease_released_handler(tracker.on_released())
        .with_error_handler(move |lease_token, err| {
            if lease_token.is_none()
                && err.status().status_code() == StatusCode::Conflict
                && err.to_string().contains("duplicate_worker_name")
            {
                dup_detected.store(true, Ordering::SeqCst);
            }
        })
        .build()
    };

    let ta = OwnedLeaseTracker::default();
    let tb = OwnedLeaseTracker::default();
    let dup_a = Arc::new(AtomicBool::new(false));
    let dup_b = Arc::new(AtomicBool::new(false));
    let twin_a = make_twin(&ta, Arc::clone(&dup_a))?;
    let twin_b = make_twin(&tb, Arc::clone(&dup_b))?;
    twin_a.start().await?;
    twin_b.start().await?;

    let ingested = write_items_distinct_pks(monitored.client(), "mw05", 16, 1).await?;

    // Invariant 1: Twins balance leases within +/-1 via distinct instance IDs without collapsing to W = 1.
    assert!(
        wait_for(Duration::from_secs(35), || {
            is_balanced_within_one(&[ta.owned_count(), tb.owned_count()], ranges)
                && dup_a.load(Ordering::SeqCst)
                && dup_b.load(Ordering::SeqCst)
                && received.latest_by_id() == ingested
        })
        .await,
        "duplicate worker_name twins must fence cleanly and notify error_handler (a=({}, {}), b=({}, {}))",
        ta.owned_count(),
        dup_a.load(Ordering::SeqCst),
        tb.owned_count(),
        dup_b.load(Ordering::SeqCst)
    );
    assert!(is_balanced_within_one(
        &[ta.owned_count(), tb.owned_count()],
        ranges
    ));

    // Invariant 2: Both workers detect the duplicate worker_name and report 409 Conflict via with_error_handler.
    assert!(dup_a.load(Ordering::SeqCst) && dup_b.load(Ordering::SeqCst));

    // Invariant 3: Every ingested item is delivered unchanged and both twins stop cleanly.
    assert_eq!(
        received.latest_by_id(),
        ingested,
        "every mw05 item (id, pk, value) must match as ingested"
    );

    twin_a.stop().await?;
    twin_b.stop().await?;
    assert_eq!(received.latest_by_id(), ingested);
    Ok(())
}

/// Verifies a multi-worker partition split writes the Stage 2 Pre-Split CAS Fence (`splitting: true`) before creating children and balances children `[1, 1]` (`E-MW-06`).
///
/// 1. Pre-split writes are delivered unchanged across the 2-worker fleet before triggering `simple_partition_split()`.
/// 2. After the `1 -> 2` split, both workers distribute the 2 child leases `[1, 1]` and deliver every pre-split and post-split item unchanged.
/// 3. Wire proof via `HttpTap`: the Pre-Split CAS Fence `ReplaceItem` (`payload.splitting == true`) executes strictly before any child `CreateItem` and the parent `DeleteItem`.
/// 4. Stopping both workers releases all leases with exact 1:1 acquired/released balance, leaving 2 adjacent child leases tiling the full keyspace.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn multi_worker_partition_split_fences_parent_and_distributes_children(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    assert_feed_ranges!(monitored, 1);
    let ingested_pre = write_items_distinct_pks(monitored.client(), "mw06-pre", 2, 1).await?;

    let received = ReceivedItems::new();
    let make_worker = |name: &str, tracker: &OwnedLeaseTracker| {
        ChangeFeedProcessorBuilder::new(
            monitored.client().clone(),
            LeaseStoreOptions::cosmos_db(leases.client().clone()),
            "cfp-mw06-wl",
            name,
            ChangeFeedMode::LatestVersion,
            received.handler(),
        )
        .with_start_from(ChangeFeedStartFrom::Beginning)
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(50))
        .with_lease_acquire_interval(Duration::from_secs(1))
        .with_lease_acquired_handler(tracker.on_acquired())
        .with_lease_released_handler(tracker.on_released())
        .build()
    };

    let t1 = OwnedLeaseTracker::default();
    let t2 = OwnedLeaseTracker::default();
    let w1 = make_worker("worker-mw06-1", &t1)?;
    let w2 = make_worker("worker-mw06-2", &t2)?;
    w1.start().await?;
    w2.start().await?;

    // Invariant 1: Pre-split writes are delivered unchanged before splitting.
    assert!(
        received
            .wait_for_latest(Duration::from_secs(20), &ingested_pre)
            .await
    );
    assert_eq!(
        received.latest_by_id(),
        ingested_pre,
        "every pre-split mw06 item (id, pk, value) must match as ingested"
    );

    // Invariant 2: After 1 -> 2 split, both workers balance the 2 child leases [1, 1] and deliver all items unchanged.
    tap.clear();
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);
    let ingested_post = write_items_distinct_pks(monitored.client(), "mw06-post", 10, 2).await?;
    let ingested_all = union_items([ingested_pre, ingested_post]);

    assert!(
        wait_for(Duration::from_secs(30), || {
            received.latest_by_id() == ingested_all
                && t1.owned_count() == 1
                && t2.owned_count() == 1
        })
        .await,
        "2 workers must distribute the 2 split child leases [1, 1] and deliver all 12 items"
    );
    assert_eq!(
        received.latest_by_id(),
        ingested_all,
        "every pre-split and post-split mw06 item (id, pk, value) must match as ingested"
    );

    // Invariant 3: Pre-Split CAS Fence ReplaceItem (payload.splitting == true) precedes child CreateItem and parent DeleteItem.
    // `splitting: false` is skipped on serialization, so `"splitting"` appears only on the Pre-Split CAS Fence payload.
    let fence_seq = container_ops(&tap, leases.name(), "ReplaceItem")
        .into_iter()
        .find(|r| {
            r.request_body.as_ref().is_some_and(|b| {
                serde_json::from_slice::<serde_json::Value>(b)
                    .ok()
                    .and_then(|v| v.pointer("/payload/splitting").and_then(|s| s.as_bool()))
                    .unwrap_or_else(|| b.windows(b"splitting".len()).any(|w| w == b"splitting"))
            })
        })
        .map(|r| r.sequence)
        .expect("E-MW-06: expected Pre-Split CAS Fence ReplaceItem with payload.splitting == true");
    let first_child_create_seq = container_ops(&tap, leases.name(), "CreateItem")
        .into_iter()
        .map(|r| r.sequence)
        .min()
        .expect("E-MW-06: expected child CreateItem requests");
    let parent_delete_seq = container_ops(&tap, leases.name(), "DeleteItem")
        .into_iter()
        .map(|r| r.sequence)
        .max()
        .expect("E-MW-06: expected parent DeleteItem request");
    assert!(
        fence_seq < first_child_create_seq && first_child_create_seq < parent_delete_seq,
        "expected fence ({fence_seq}) < child create ({first_child_create_seq}) < parent delete ({parent_delete_seq})"
    );

    // Invariant 4: Stopping both workers releases all leases with 1:1 callback balance and 2 adjacent child leases tiling full keyspace.
    w1.stop().await?;
    w2.stop().await?;
    assert_eq!(t1.owned_count(), 0);
    assert_eq!(t2.owned_count(), 0);
    assert_eq!(t1.acquired_events(), t1.released_events());
    assert_eq!(t2.acquired_events(), t2.released_events());
    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw06-wl",
        ChangeFeedMode::LatestVersion,
    )?;
    assert_two_child_leases_tile_full_keyspace(&monitor.leases().await?);
    Ok(())
}

/// Verifies `max_scale_count = 1` keeps Worker 1 capped at 1 child lease after a `1 -> 2` split until Worker 2 joins (`E-MW-07`).
///
/// 1. Worker 1 (`max_scale_count = 1`) delivers every pre-split item once cleanly before triggering the split.
/// 2. After `simple_partition_split()`, Worker 1 acquires strictly 1 child lease and leaves child #2 unowned in `ChangeFeedProcessorMonitor::leases()`.
/// 3. Joining Worker 2 (`max_scale_count = 1`) acquires child #2, leaves `0` unowned leases, and delivers every pre-split and post-split item unchanged.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn multi_worker_split_respects_max_scale_count_until_second_worker_joins(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    assert_feed_ranges!(monitored, 1);
    let ingested_pre = write_items_distinct_pks(monitored.client(), "mw07-pre", 2, 1).await?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw07-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    let received = ReceivedItems::new();
    let make_worker = |name: &str, tracker: &OwnedLeaseTracker| {
        ChangeFeedProcessorBuilder::new(
            monitored.client().clone(),
            LeaseStoreOptions::cosmos_db(leases.client().clone()),
            "cfp-mw07-wl",
            name,
            ChangeFeedMode::LatestVersion,
            received.handler(),
        )
        .with_start_from(ChangeFeedStartFrom::Beginning)
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(50))
        .with_lease_acquire_interval(Duration::from_secs(1))
        .with_max_scale_count(NonZeroUsize::new(1).unwrap())
        .with_lease_acquired_handler(tracker.on_acquired())
        .with_lease_released_handler(tracker.on_released())
        .build()
    };

    // Invariant 1: Worker 1 delivers every pre-split item once cleanly before splitting.
    let t1 = OwnedLeaseTracker::default();
    let w1 = make_worker("worker-mw07-1", &t1)?;
    w1.start().await?;
    assert!(
        received
            .wait_for_exact_and_304(
                Duration::from_secs(20),
                &ingested_pre,
                &tap,
                monitored.name()
            )
            .await
    );
    assert_items_unordered!(received.all_deliveries(), ingested_pre.values().cloned());

    // Invariant 2: After 1 -> 2 split, Worker 1 stays capped at 1 child lease and leaves child #2 unowned.
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);
    let ingested_post = write_items_distinct_pks(monitored.client(), "mw07-post", 12, 2).await?;

    let mut split_capped = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    while tokio::time::Instant::now() < deadline {
        let states = monitor.leases().await?;
        let owned = states
            .iter()
            .filter(|s| s.owner() == Some("worker-mw07-1"))
            .count();
        let unowned = states.iter().filter(|s| s.owner().is_none()).count();
        if states.len() == 2 && owned == 1 && unowned == 1 && t1.owned_count() == 1 {
            split_capped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        split_capped,
        "w1 must remain capped at 1 child lease with 1 unowned due to max_scale_count"
    );

    // Invariant 3: Worker 2 joins, acquires child #2, leaves 0 unowned leases, and fleet delivers all items unchanged.
    let t2 = OwnedLeaseTracker::default();
    let w2 = make_worker("worker-mw07-2", &t2)?;
    w2.start().await?;
    let ingested_all = union_items([ingested_pre, ingested_post]);
    assert!(
        wait_for(Duration::from_secs(30), || {
            t1.owned_count() == 1
                && t2.owned_count() == 1
                && received.latest_by_id() == ingested_all
        })
        .await,
        "w2 must acquire child #2 and fleet must deliver all 14 items"
    );
    assert_eq!(
        received.latest_by_id(),
        ingested_all,
        "every pre-split and post-split mw07 item (id, pk, value) must match as ingested"
    );
    let states_balanced = monitor.leases().await?;
    assert_eq!(
        states_balanced
            .iter()
            .filter(|s| s.owner().is_none())
            .count(),
        0
    );

    w1.stop().await?;
    w2.stop().await?;
    assert_eq!(received.latest_by_id(), ingested_all);
    Ok(())
}

/// Verifies two workers preserve independent logical leases across a physical partition merge (`E-MW-08`).
///
/// 1. Two workers balance the 2 split leases `[1, 1]` and deliver every pre-merge item unchanged.
/// 2. After `simple_partition_merge()`, both workers remap `410`, retain their 2 independent logical leases `[1, 1]`, and deliver every pre-merge and post-merge item unchanged.
/// 3. Stopping both workers leaves the 2 adjacent logical child leases tiling the full keyspace in `ChangeFeedProcessorMonitor::leases()`.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn multi_worker_physical_merge_preserves_independent_logical_leases(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);
    let ingested_pre = write_items_distinct_pks(monitored.client(), "mw08-pre", 6, 1).await?;

    let received = ReceivedItems::new();
    let make_worker = |name: &str, tracker: &OwnedLeaseTracker| {
        ChangeFeedProcessorBuilder::new(
            monitored.client().clone(),
            LeaseStoreOptions::cosmos_db(leases.client().clone()),
            "cfp-mw08-wl",
            name,
            ChangeFeedMode::LatestVersion,
            received.handler(),
        )
        .with_start_from(ChangeFeedStartFrom::Beginning)
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(50))
        .with_lease_acquire_interval(Duration::from_secs(1))
        .with_lease_acquired_handler(tracker.on_acquired())
        .with_lease_released_handler(tracker.on_released())
        .build()
    };

    // Invariant 1: Two workers balance the 2 split leases [1, 1] and deliver every pre-merge item unchanged.
    let t1 = OwnedLeaseTracker::default();
    let t2 = OwnedLeaseTracker::default();
    let w1 = make_worker("worker-mw08-1", &t1)?;
    let w2 = make_worker("worker-mw08-2", &t2)?;
    w1.start().await?;
    w2.start().await?;

    assert!(
        wait_for(Duration::from_secs(25), || {
            t1.owned_count() == 1
                && t2.owned_count() == 1
                && received.latest_by_id() == ingested_pre
        })
        .await
    );
    assert_eq!(
        received.latest_by_id(),
        ingested_pre,
        "every pre-merge mw08 item (id, pk, value) must match as ingested"
    );

    // Invariant 2: After 2 -> 1 physical merge, both workers remap 410, keep [1, 1] logical leases, and deliver all post-merge writes.
    monitored.simple_partition_merge().await?;
    assert_feed_ranges!(monitored, 1);
    let ingested_post = write_items_distinct_pks(monitored.client(), "mw08-post", 10, 2).await?;
    let ingested_all = union_items([ingested_pre, ingested_post]);

    assert!(
        wait_for(Duration::from_secs(30), || {
            received.latest_by_id() == ingested_all
                && t1.owned_count() == 1
                && t2.owned_count() == 1
        })
        .await,
        "both workers must preserve independent logical leases across physical merge"
    );
    assert_eq!(
        received.latest_by_id(),
        ingested_all,
        "every pre-merge and post-merge mw08 item (id, pk, value) must match as ingested"
    );

    // Invariant 3: Stopping both workers leaves the 2 adjacent logical child leases tiling the full keyspace.
    w1.stop().await?;
    w2.stop().await?;
    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw08-wl",
        ChangeFeedMode::LatestVersion,
    )?;
    assert_two_child_leases_tile_full_keyspace(&monitor.leases().await?);
    Ok(())
}

/// Verifies a single worker executes callbacks concurrently across `>= 4` partitions while keeping each partition strictly serial and ordered (`E-MW-09`).
///
/// 1. Callbacks execute concurrently across `>= 4` distinct leases (releasing a 4-party async `Barrier`) while per-lease concurrency never exceeds `1`.
/// 2. Items within every individual lease arrive in strictly monotonic write order (`doc.value > prev`).
/// 3. Every ingested item is delivered exactly once with zero duplicates and `stop()` leaves `!is_started()` with zero active callbacks.
#[spec_test]
pub async fn single_worker_executes_distinct_partition_callbacks_in_parallel_and_preserves_per_partition_order(
    #[profile(multi_partition)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ranges = monitored.feed_range_count().await?;
    assert!(ranges >= 4);

    let mut ingested = ItemMap::new();
    for i in 0..40 {
        let id = format!("mw09-{i:02}");
        let pk = format!("mw09-pk-{i}");
        let item = Item::new(&id, &pk, i as i64);
        create_test_item(monitored.client(), &pk, &id, &item).await?;
        ingested.insert(id, item);
    }

    let barrier = Arc::new(tokio::sync::Barrier::new(4));
    let barrier_passed = Arc::new(AtomicBool::new(false));
    let barrier_leases = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let active_per_lease = Arc::new(Mutex::new(BTreeMap::<String, usize>::new()));
    let per_lease_last_val = Arc::new(Mutex::new(BTreeMap::<String, i64>::new()));
    let delivered = Arc::new(Mutex::new(Vec::<Item>::new()));

    let b_cb = Arc::clone(&barrier);
    let bp_cb = Arc::clone(&barrier_passed);
    let bl_cb = Arc::clone(&barrier_leases);
    let apl_cb = Arc::clone(&active_per_lease);
    let plv_cb = Arc::clone(&per_lease_last_val);
    let del_cb = Arc::clone(&delivered);

    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw09-wl",
        "worker-mw09",
        ChangeFeedMode::LatestVersion,
        move |ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<Item>>| {
            let barrier = Arc::clone(&b_cb);
            let barrier_passed = Arc::clone(&bp_cb);
            let barrier_leases = Arc::clone(&bl_cb);
            let active_per_lease = Arc::clone(&apl_cb);
            let per_lease_last_val = Arc::clone(&plv_cb);
            let delivered = Arc::clone(&del_cb);
            async move {
                log_received_items(&ctx, &items);
                let token = ctx.lease_token().to_owned();
                // Invariant 1: Per-lease concurrency never exceeds 1 while 4 distinct leases meet at the barrier.
                {
                    let mut g = active_per_lease.lock().unwrap();
                    let count = g.entry(token.clone()).or_insert(0);
                    *count += 1;
                    assert_eq!(*count, 1, "per-lease concurrency must never exceed 1");
                }

                let join_barrier = {
                    let mut g = barrier_leases.lock().unwrap();
                    if g.len() < 4 && !g.contains(&token) {
                        g.insert(token.clone());
                        true
                    } else {
                        false
                    }
                };
                if join_barrier && barrier.wait().await.is_leader() {
                    barrier_passed.store(true, Ordering::SeqCst);
                }

                // Invariant 2: Batches within every lease arrive in strictly monotonic write order.
                {
                    let mut last_g = per_lease_last_val.lock().unwrap();
                    let mut del_g = delivered.lock().unwrap();
                    for item in items {
                        if let Some(doc) = item.current() {
                            if let Some(&prev) = last_g.get(&token) {
                                assert!(
                                    doc.value > prev,
                                    "lease {token} delivered out-of-order value {} after {prev}",
                                    doc.value
                                );
                            }
                            last_g.insert(token.clone(), doc.value);
                            del_g.push(doc.clone());
                        }
                    }
                }

                let mut g = active_per_lease.lock().unwrap();
                *g.get_mut(&token).unwrap() -= 1;
                Ok(())
            }
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_max_item_count(MaxItemCountHint::Limit(NonZeroU32::new(2).unwrap()))
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    // Invariant 3: All 40 ingested items are delivered exactly once and stop() leaves zero active callbacks.
    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(45), || {
            barrier_passed.load(Ordering::SeqCst)
                && delivered.lock().unwrap().len() == ingested.len()
        })
        .await,
        "4-party parallel barrier must release and all 40 items must arrive"
    );
    assert_items_unordered!(
        delivered.lock().unwrap().clone(),
        ingested.values().cloned()
    );
    processor.stop().await?;
    assert!(!processor.is_started());
    assert!(active_per_lease.lock().unwrap().values().all(|&c| c == 0));
    Ok(())
}

/// Verifies parallel callbacks isolate sync/async panics per lease and cancel/join cleanly on `stop()` without advancing cancelled progress (`E-MW-10`).
///
/// 1. Synchronous and asynchronous panics on one faulted lease replay only that lease while peer leases keep delivering until every Phase A item arrives unchanged.
/// 2. When `>= 4` parallel callbacks are blocked in flight, `stop()` cancels and joins every callback (`dropped == entered`) before returning with `!is_started()`.
/// 3. Restarting the cancelled workload with a healthy handler replays and delivers every ingested item once with zero duplicates.
#[spec_test]
pub async fn parallel_callbacks_isolate_panic_and_drain_cleanly_on_stop(
    #[profile(multi_partition)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ranges = monitored.feed_range_count().await?;
    assert!(ranges >= 4);

    // Invariant 1: Sync and async panics on one partition replay only that partition while peers keep delivering.
    let ingested_a = write_items_distinct_pks(monitored.client(), "mw10-a", 24, 1).await?;
    let faulted_lease = Arc::new(Mutex::new(Option::<String>::None));
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen_a = Arc::new(Mutex::new(ItemMap::new()));

    let fl_cb = Arc::clone(&faulted_lease);
    let att_cb = Arc::clone(&attempts);
    let sa_cb = Arc::clone(&seen_a);

    let p_a = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw10-a-wl",
        "worker-mw10-a",
        ChangeFeedMode::LatestVersion,
        move |ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<Item>>| {
            log_received_items(&ctx, &items);
            let token = ctx.lease_token().to_owned();
            let is_faulted = {
                let mut g = fl_cb.lock().unwrap();
                *g.get_or_insert_with(|| token.clone()) == token
            };
            if is_faulted {
                let n = att_cb.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    panic!("isolated sync panic on mw10");
                }
                let seen = Arc::clone(&sa_cb);
                return Box::pin(async move {
                    if n == 1 {
                        panic!("isolated async panic on mw10");
                    }
                    let mut g = seen.lock().unwrap();
                    for item in items {
                        if let Some(doc) = item.current() {
                            g.insert(doc.id.clone(), doc.clone());
                        }
                    }
                    Ok(())
                }) as HandlerFuture;
            }
            let seen = Arc::clone(&sa_cb);
            Box::pin(async move {
                let mut g = seen.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        g.insert(doc.id.clone(), doc.clone());
                    }
                }
                Ok(())
            }) as HandlerFuture
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    p_a.start().await?;
    assert!(
        wait_for(Duration::from_secs(30), || {
            *seen_a.lock().unwrap() == ingested_a && attempts.load(Ordering::SeqCst) >= 3
        })
        .await
    );
    assert_eq!(
        *seen_a.lock().unwrap(),
        ingested_a,
        "every mw10 Phase A item (id, pk, value) must match as ingested"
    );
    p_a.stop().await?;

    // Invariant 2: stop() cancels and joins every blocked parallel callback (dropped == entered) before returning.
    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let entered = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    let ent_cb = Arc::clone(&entered);
    let drp_cb = Arc::clone(&dropped);

    let p_b = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw10-b-wl",
        "worker-mw10-b",
        ChangeFeedMode::LatestVersion,
        move |ctx, items: Vec<ChangeFeedItem<Item>>| {
            let ent = Arc::clone(&ent_cb);
            let drp = Arc::clone(&drp_cb);
            async move {
                log_received_items(&ctx, &items);
                let _guard = DropCounter(drp);
                ent.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
                Ok(())
            }
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    p_b.start().await?;
    assert!(
        wait_for(Duration::from_secs(20), || {
            entered.load(Ordering::SeqCst) >= 4 && dropped.load(Ordering::SeqCst) == 0
        })
        .await,
        "at least 4 parallel callbacks must be blocked in flight"
    );
    p_b.stop().await?;
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        entered.load(Ordering::SeqCst),
        "every in-flight callback must be cancelled and joined before stop() returns"
    );
    assert!(!p_b.is_started());

    // Invariant 3: Restarting workload B with a healthy handler replays and delivers every item exactly once.
    let recovered = ReceivedItems::new();
    let p_rec = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw10-b-wl",
        "worker-mw10-b-rec",
        ChangeFeedMode::LatestVersion,
        recovered.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;
    p_rec.start().await?;
    assert!(
        recovered
            .wait_for_exact(Duration::from_secs(30), &ingested_a)
            .await,
        "cancelled parallel batches must replay cleanly after stop()"
    );
    assert_items_unordered!(recovered.all_deliveries(), ingested_a.values().cloned());
    p_rec.stop().await?;
    Ok(())
}

/// Verifies co-located `LatestVersion` and `AllVersionsAndDeletes` workloads share 1 client and 1 lease container with full isolation (`E-MW-11`).
///
/// 1. Both workloads start simultaneously on the same client, monitored container, and `/id` lease container, with AVAD establishing its `Now` baseline.
/// 2. Wave 1 delivers `cw-1` unchanged to the `LatestVersion` workload and all 4 Create/Replace/Delete/Create events to the `AllVersionsAndDeletes` workload.
/// 3. Stopping the `LatestVersion` workload leaves the `AllVersionsAndDeletes` workload started and delivering Wave 2 (`cw-2`) while the stopped LV workload receives no post-stop writes.
/// 4. Wire proof via `HttpTap`: every `QueryItem` against the shared lease container scopes results by `workloadKey`.
#[spec_test]
#[requires(FullFidelityChangeFeed)]
pub async fn concurrent_workloads_share_client_and_lease_container_with_full_isolation(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let lv_received = ReceivedItems::new();
    let avad_events = Arc::new(Mutex::new(Vec::<AvadEvent>::new()));

    let p_lv = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw11-lv",
        "worker-shared",
        ChangeFeedMode::LatestVersion,
        lv_received.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    let p_avad = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw11-avad",
        "worker-shared",
        ChangeFeedMode::AllVersionsAndDeletes,
        collect_avad_events(Arc::clone(&avad_events)),
    )
    .with_start_from(ChangeFeedStartFrom::Now)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    let mon_avad = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw11-avad",
        ChangeFeedMode::AllVersionsAndDeletes,
    )?;

    // Invariant 1: Both workloads start concurrently and AVAD establishes its Now baseline.
    tap.clear();
    p_lv.start().await?;
    p_avad.start().await?;
    assert!(wait_for_avad_baseline(&tap, &mon_avad).await?);

    // Invariant 2: Wave 1 delivers cw-1 unchanged to LV and all 4 lifecycle events to AVAD.
    create_test_item(
        monitored.client(),
        "pk-0",
        "cw-0",
        &AvadItem::new("cw-0", "pk-0", 1),
    )
    .await?;
    replace_test_item(
        monitored.client(),
        "pk-0",
        "cw-0",
        &AvadItem::new("cw-0", "pk-0", 2),
    )
    .await?;
    delete_test_item(monitored.client(), "pk-0", "cw-0").await?;
    create_test_item(
        monitored.client(),
        "pk-1",
        "cw-1",
        &AvadItem::new("cw-1", "pk-1", 10),
    )
    .await?;
    let expected_cw1 = Item::new("cw-1", "pk-1", 10);

    assert!(
        wait_for(Duration::from_secs(30), || {
            lv_received.latest_by_id().get("cw-1") == Some(&expected_cw1)
                && avad_events.lock().unwrap().len() >= 4
        })
        .await
    );
    assert_eq!(
        lv_received.latest_by_id().get("cw-1"),
        Some(&expected_cw1),
        "LV workload must deliver cw-1 (id, pk, value) unchanged"
    );

    // Invariant 3: Stopping LV leaves AVAD started and delivering Wave 2 without leaking cw-2 to LV.
    p_lv.stop().await?;
    assert!(p_avad.is_started());
    create_test_item(
        monitored.client(),
        "pk-2",
        "cw-2",
        &AvadItem::new("cw-2", "pk-2", 99),
    )
    .await?;
    assert!(
        wait_for(Duration::from_secs(30), || {
            avad_events.lock().unwrap().iter().any(|e| e.id == "cw-2")
        })
        .await,
        "stopping LV workload must never interrupt co-located AVAD workload"
    );
    assert!(
        !lv_received.latest_by_id().contains_key("cw-2"),
        "stopped LV workload must not receive post-stop cw-2 writes"
    );
    p_avad.stop().await?;

    // Invariant 4: Every QueryItem against the shared lease container filters by workloadKey.
    let lease_queries = container_ops(&tap, leases.name(), "QueryItem");
    assert!(!lease_queries.is_empty());
    assert!(lease_queries.iter().all(|r| {
        r.request_body
            .as_ref()
            .and_then(|b| std::str::from_utf8(b).ok())
            .is_some_and(|body| body.contains("workloadKey"))
    }));
    Ok(())
}

/// Verifies a transient `429` burst on Workload A's lease writes does not cascade to co-located Workload B (`E-MW-12`).
///
/// 1. Both workloads acquire their leases on the shared `/id` lease container.
/// 2. Workload A hits `429` on its Deferred lease `ReplaceItem` flushes, recovers, and delivers every ingested item unchanged.
/// 3. Workload B delivers every ingested item once cleanly with zero duplicates and never loses or releases its lease.
#[spec_test]
pub async fn shared_lease_container_429_burst_does_not_cascade_across_workloads(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let arm_429 = Arc::new(AtomicBool::new(false));
    let throttled_leases = leases
        .client_with_faults([faults::throttle(Op::ReplaceItem)
            .when_enabled(Arc::clone(&arm_429))
            .times(3)])
        .await?;

    let received_a = ReceivedItems::new();
    let received_b = ReceivedItems::new();
    let ta = OwnedLeaseTracker::default();
    let tb = OwnedLeaseTracker::default();

    let wl_a = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(throttled_leases),
        "cfp-mw12-a",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        received_a.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
        max_interval: Duration::from_millis(150),
    })
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_acquired_handler(ta.on_acquired())
    .with_lease_released_handler(ta.on_released())
    .build()?;

    let wl_b = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw12-b",
        "worker-b",
        ChangeFeedMode::LatestVersion,
        received_b.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_acquired_handler(tb.on_acquired())
    .with_lease_released_handler(tb.on_released())
    .build()?;

    // Invariant 1: Both workloads acquire their leases on the shared lease container.
    wl_a.start().await?;
    wl_b.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            ta.owned_count() == 1 && tb.owned_count() == 1
        })
        .await
    );

    // Invariant 2: Workload A hits 429 on lease ReplaceItem, recovers, and delivers every ingested item unchanged.
    tap.clear();
    arm_429.store(true, Ordering::SeqCst);
    let ingested = write_items(monitored.client(), "mw12", 5).await?;

    assert!(
        wait_for(Duration::from_secs(25), || {
            received_a.latest_by_id() == ingested
                && received_b.latest_by_id() == ingested
                && container_ops(&tap, leases.name(), "ReplaceItem")
                    .into_iter()
                    .any(|r| r.status() == Some(429))
        })
        .await,
        "both workloads must deliver all 5 items and Workload A must hit 429 on its Deferred flush"
    );
    assert_eq!(
        received_a.latest_by_id(),
        ingested,
        "every mw12 item delivered to Workload A (id, pk, value) must match as ingested"
    );

    // Invariant 3: Workload B delivers every ingested item once cleanly and retains its lease with zero release events.
    assert_items_unordered!(received_b.all_deliveries(), ingested.values().cloned());
    assert_eq!(
        tb.owned_count(),
        1,
        "Workload B must preserve lease ownership untouched"
    );
    assert_eq!(
        tb.released_events(),
        0,
        "Workload B must never lose or release its lease during Workload A's 429 burst"
    );

    wl_a.stop().await?;
    wl_b.stop().await?;
    Ok(())
}

/// Verifies deleting and recreating Source A isolates only Workload A while co-located Workload B on Source B continues untouched (`E-MW-13`).
///
/// 1. Workloads A and B sharing one `/id` lease container each deliver their Wave 1 items once cleanly.
/// 2. Deleting and recreating Source A does not disturb Workload B, which continues delivering Source B Wave 2 items once cleanly.
/// 3. A fresh processor on recreated Source A resolves a distinct container RID and delivers post-recreate items once cleanly.
#[spec_test]
pub async fn recreated_source_container_only_affects_its_workload_on_shared_lease_container(
    db: ExclusiveDatabase,
) -> SpecResult {
    db.client()
        .create_container(ContainerProperties::new("mw13-src-a", "/pk".into()), None)
        .await?;
    db.wait_for_container_ready("mw13-src-a").await?;
    db.client()
        .create_container(ContainerProperties::new("mw13-src-b", "/pk".into()), None)
        .await?;
    db.wait_for_container_ready("mw13-src-b").await?;
    db.client()
        .create_container(ContainerProperties::new("mw13-leases", "/id".into()), None)
        .await?;
    db.wait_for_container_ready("mw13-leases").await?;

    let src_a = db.client().container_client("mw13-src-a", None).await?;
    let src_b = db.client().container_client("mw13-src-b", None).await?;
    let leases = db.client().container_client("mw13-leases", None).await?;

    let old_rid_a = src_a
        .read(None)
        .await?
        .into_model()?
        .system_properties
        .resource_id;

    let received_a = ReceivedItems::new();
    let received_b = ReceivedItems::new();

    let p_a = ChangeFeedProcessorBuilder::new(
        src_a.clone(),
        LeaseStoreOptions::cosmos_db(leases.clone()),
        "cfp-mw13-a",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        received_a.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    let p_b = ChangeFeedProcessorBuilder::new(
        src_b.clone(),
        LeaseStoreOptions::cosmos_db(leases.clone()),
        "cfp-mw13-b",
        "worker-b",
        ChangeFeedMode::LatestVersion,
        received_b.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    // Invariant 1: Workloads A and B each deliver their Wave 1 items once cleanly on the shared lease container.
    let ingested_a1 = write_items(&src_a, "a1", 2).await?;
    let ingested_b1 = write_items(&src_b, "b1", 2).await?;
    p_a.start().await?;
    p_b.start().await?;
    assert!(
        received_a
            .wait_for_exact(Duration::from_secs(20), &ingested_a1)
            .await
            && received_b
                .wait_for_exact(Duration::from_secs(20), &ingested_b1)
                .await
    );
    assert_items_unordered!(received_a.all_deliveries(), ingested_a1.values().cloned());
    assert_items_unordered!(received_b.all_deliveries(), ingested_b1.values().cloned());
    p_a.stop().await?;

    // Delete and recreate Source A (yielding a brand new container RID).
    // On live MultiWrite accounts, delete propagation can briefly return 409
    // before the same container name can be recreated.
    src_a.delete(None).await?;
    let mut created = false;
    for _ in 0..15 {
        match db
            .client()
            .create_container(ContainerProperties::new("mw13-src-a", "/pk".into()), None)
            .await
        {
            Ok(_) => {
                created = true;
                break;
            }
            Err(err)
                if matches!(
                    err.status().status_code(),
                    StatusCode::Conflict | StatusCode::TooManyRequests
                ) =>
            {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
    assert!(created, "recreating mw13-src-a must succeed after delete");
    db.wait_for_container_ready("mw13-src-a").await?;

    // Invariant 2: Workload B continues delivering Source B Wave 2 writes once cleanly after Source A recreate.
    let ingested_b2 = write_items(&src_b, "b2", 3).await?;
    let ingested_b_all = union_items([ingested_b1, ingested_b2]);
    assert!(
        received_b
            .wait_for_exact(Duration::from_secs(20), &ingested_b_all)
            .await,
        "Workload B must keep delivering Source B writes untouched after Source A recreate"
    );
    assert_items_unordered!(
        received_b.all_deliveries(),
        ingested_b_all.values().cloned()
    );

    // Invariant 3: Recreated Source A resolves a distinct container RID and delivers post-recreate writes once cleanly.
    let src_a_new = db.client().container_client("mw13-src-a", None).await?;
    let new_rid_a = src_a_new
        .read(None)
        .await?
        .into_model()?
        .system_properties
        .resource_id;
    assert_ne!(
        new_rid_a, old_rid_a,
        "recreated Source A must resolve to a distinct container RID"
    );
    let ingested_a2 = write_items(&src_a_new, "a2", 2).await?;
    let received_a2 = ReceivedItems::new();
    let p_a2 = ChangeFeedProcessorBuilder::new(
        src_a_new,
        LeaseStoreOptions::cosmos_db(leases),
        "cfp-mw13-a",
        "worker-a-recreated",
        ChangeFeedMode::LatestVersion,
        received_a2.handler(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;
    p_a2.start().await?;
    assert!(
        received_a2
            .wait_for_exact(Duration::from_secs(20), &ingested_a2)
            .await
    );
    assert_items_unordered!(received_a2.all_deliveries(), ingested_a2.values().cloned());

    p_a2.stop().await?;
    p_b.stop().await?;
    Ok(())
}

/// Verifies `ChangeFeedProcessorMonitor::leases()` and `estimate_lag()` reflect multi-worker ownership and catch-up with zero source HTTP requests for `leases()` (`E-MW-14`).
///
/// 1. Two workers rebalance all `>= 4` leases within `±1` and deliver every ingested item unchanged.
/// 2. `ChangeFeedProcessorMonitor::leases()` reports both active worker owners and `estimate_lag()` converges to `0`.
/// 3. After stopping both workers, `monitor.leases()` reports all leases unowned while sending strictly `0` HTTP requests to the monitored container.
#[spec_test]
pub async fn monitor_leases_and_lag_reflect_multi_worker_ownership_during_rebalance(
    #[profile(multi_partition)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let ranges = monitored.feed_range_count().await?;
    assert!(ranges >= 4);

    let ingested = write_items_distinct_pks(monitored.client(), "mw14", 16, 1).await?;
    let received = ReceivedItems::new();
    let make_worker = |name: &str, tracker: &OwnedLeaseTracker| {
        ChangeFeedProcessorBuilder::new(
            monitored.client().clone(),
            LeaseStoreOptions::cosmos_db(leases.client().clone()),
            "cfp-mw14-wl",
            name,
            ChangeFeedMode::LatestVersion,
            received.handler(),
        )
        .with_start_from(ChangeFeedStartFrom::Beginning)
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(50))
        .with_lease_acquire_interval(Duration::from_secs(1))
        .with_lease_acquired_handler(tracker.on_acquired())
        .with_lease_released_handler(tracker.on_released())
        .build()
    };

    let t1 = OwnedLeaseTracker::default();
    let t2 = OwnedLeaseTracker::default();
    let w1 = make_worker("worker-mw14-1", &t1)?;
    let w2 = make_worker("worker-mw14-2", &t2)?;
    w1.start().await?;
    w2.start().await?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mw14-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Invariant 1: Two workers rebalance all leases within +/-1 and deliver every ingested item unchanged.
    assert!(
        wait_for(Duration::from_secs(35), || {
            let c = [t1.owned_count(), t2.owned_count()];
            is_balanced_within_one(&c, ranges) && received.latest_by_id() == ingested
        })
        .await
    );
    assert_eq!(
        received.latest_by_id(),
        ingested,
        "every mw14 item (id, pk, value) must match as ingested"
    );

    // Invariant 2: Monitor reports both active worker owners and 0 total estimated lag once caught up.
    let mut caught_up = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        let states = monitor.leases().await?;
        let owners: BTreeSet<&str> = states.iter().filter_map(|s| s.owner()).collect();
        let lag = monitor.estimate_lag().await?;
        if states.len() == ranges
            && owners == BTreeSet::from(["worker-mw14-1", "worker-mw14-2"])
            && lag.total_estimated_lag() == 0
        {
            caught_up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        caught_up,
        "caught-up multi-worker fleet must show both active owners and 0 estimated lag"
    );

    w1.stop().await?;
    w2.stop().await?;

    // Invariant 3: After stop, monitor.leases() reports all leases unowned while sending 0 HTTP requests to monitored container.
    tap.clear();
    let released_states = monitor.leases().await?;
    assert_eq!(released_states.len(), ranges);
    assert!(released_states.iter().all(|s| s.owner().is_none()));
    assert!(
        requests_targeting_container(&tap, monitored.name()).is_empty(),
        "E-MW-14: monitor.leases() must send 0 HTTP requests to the monitored container"
    );
    Ok(())
}
