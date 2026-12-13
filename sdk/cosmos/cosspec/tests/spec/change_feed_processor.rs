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
    assert_feed_ranges,
    faults::{self, Op},
    spec_test,
    testdata::Item,
    ExclusiveContainer, ExclusiveDatabase, HttpTap, SpecResult,
};
use futures::{future, Future};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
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

fn collect_items(
    seen: Arc<Mutex<ItemMap>>,
) -> impl Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<Item>>) -> HandlerFuture
       + Send
       + Sync
       + 'static {
    move |ctx, items: Vec<ChangeFeedItem<Item>>| {
        let seen = Arc::clone(&seen);
        Box::pin(async move {
            log_received_items(&ctx, &items);
            let mut guard = seen.lock().unwrap();
            for item in items {
                if let Some(doc) = item.current() {
                    guard.insert(doc.id.clone(), doc.clone());
                }
            }
            Ok(())
        })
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

/// Under default Deferred checkpointing, progress stays in memory until `stop()`
/// flushes dirty progress and clears `owner = null` in a single atomic
/// conditional replace per lease, and restarting delivers only post-stop writes
/// with zero replay (`E-CORE-01`, `E-WIRE-06`).
#[spec_test]
pub async fn deferred_multi_wave_flushes_atomically_on_stop_without_replay(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let ingested_wave1 = write_items(monitored.client(), "wave1", 4).await?;

    let wave1_seen = Arc::new(Mutex::new(ItemMap::new()));
    let processor1 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-deferred-wl",
        "worker-1",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&wave1_seen)),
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

    processor1.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *wave1_seen.lock().unwrap() == ingested_wave1
        })
        .await,
        "wave 1 items should establish the initial baseline checkpoint, got {:?}",
        *wave1_seen.lock().unwrap()
    );
    assert_eq!(
        *wave1_seen.lock().unwrap(),
        ingested_wave1,
        "every wave 1 item (id, pk, value) must match as ingested"
    );
    assert!(
        wait_for_caught_up(Duration::from_secs(15), &monitor).await?,
        "wave 1 baseline checkpoint must persist before wave 1b"
    );

    // Wave 1 establishes the baseline checkpoint (first batch when processed_at is null).
    // Now clear HttpTap and write wave 1b: under default 300s Deferred mode, wave 1b MUST
    // remain in memory with ZERO ReplaceItem writes before stop().
    tap.clear();
    let ingested_wave1b = write_items(monitored.client(), "wave1b", 3).await?;
    let ingested_wave1_all = union_items([ingested_wave1, ingested_wave1b]);
    assert!(
        wait_for(Duration::from_secs(15), || {
            *wave1_seen.lock().unwrap() == ingested_wave1_all
                && has_change_feed_304_after_last_200(&tap, monitored.name())
        })
        .await,
        "wave 1b items should be delivered and held in Deferred memory, got {:?}",
        *wave1_seen.lock().unwrap()
    );
    assert_eq!(
        *wave1_seen.lock().unwrap(),
        ingested_wave1_all,
        "every wave 1 + wave 1b item (id, pk, value) must match as ingested"
    );
    let pre_stop_replaces: Vec<_> = requests_targeting_container(&tap, leases.name())
        .into_iter()
        .filter(|r| r.is("ReplaceItem"))
        .collect();
    assert!(
        pre_stop_replaces.is_empty(),
        "Deferred mode must not persist wave 1b before max_interval/stop(), saw {} replaces",
        pre_stop_replaces.len()
    );

    // Clear HttpTap and verify stop() executes exactly 1 ReplaceItem per lease
    // (atomic Flush+Release) and persists wave 1b's checkpoint.
    tap.clear();
    processor1.stop().await?;

    let lease_replaces: Vec<_> = requests_targeting_container(&tap, leases.name())
        .into_iter()
        .filter(|r| r.is("ReplaceItem"))
        .collect();
    let expected_leases = monitored.feed_range_count().await?;
    assert_eq!(
        lease_replaces.len(),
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

    // Write wave 2 while stopped and restart; wave 1 must NOT be replayed.
    let ingested_wave2 = write_items(monitored.client(), "wave2", 3).await?;
    let wave2_seen = Arc::new(Mutex::new(ItemMap::new()));
    let processor2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-deferred-wl",
        "worker-2",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&wave2_seen)),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    tap.clear();
    processor2.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *wave2_seen.lock().unwrap() == ingested_wave2
                && has_change_feed_304_after_last_200(&tap, monitored.name())
        })
        .await,
        "wave 2 items should all be delivered, got {:?}",
        *wave2_seen.lock().unwrap()
    );
    processor2.stop().await?;

    assert_eq!(
        *wave2_seen.lock().unwrap(),
        ingested_wave2,
        "restarted processor must deliver only post-stop writes as ingested with zero wave-1 replay"
    );
    Ok(())
}

/// Under `Deferred { max_interval: 3s }`, writes accepted after the baseline
/// checkpoint stay in memory before `3s`, then automatically flush via
/// `ReplaceItem` on `HttpTap` once `max_interval` elapses while the processor
/// is still running (before `stop()`), and restarting resumes after the
/// flushed checkpoint with zero replay (`E-CORE-01`).
#[spec_test]
pub async fn deferred_max_interval_flushes_automatically_while_running_without_replay(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let ingested_base = write_items(monitored.client(), "def-base", 2).await?;

    let seen1 = Arc::new(Mutex::new(ItemMap::new()));
    let processor1 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-deferred-timed-wl",
        "worker-timed-1",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen1)),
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

    processor1.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen1.lock().unwrap() == ingested_base
        })
        .await,
        "baseline wave must establish initial checkpoint, got {:?}",
        *seen1.lock().unwrap()
    );
    assert_eq!(
        *seen1.lock().unwrap(),
        ingested_base,
        "baseline items must match as ingested"
    );
    assert!(
        wait_for_caught_up(Duration::from_secs(15), &monitor).await?,
        "baseline wave must persist before timed wave"
    );

    // Clear HttpTap and write wave 1b concurrently so delivery completes well
    // inside the 3s Deferred window with zero immediate ReplaceItem writes.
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
        wait_for(Duration::from_secs(15), || {
            *seen1.lock().unwrap() == ingested_with_timed
                && has_change_feed_304_after_last_200(&tap, monitored.name())
        })
        .await,
        "timed wave must be delivered into Deferred memory, got {:?}",
        *seen1.lock().unwrap()
    );
    assert_eq!(
        *seen1.lock().unwrap(),
        ingested_with_timed,
        "baseline + timed items must match as ingested"
    );

    // Before the 3s max_interval elapses, dirty Deferred progress stays in memory
    // (zero ReplaceItem writes and persisted checkpoint still shows positive lag).
    let pre_flush_replaces: Vec<_> = requests_targeting_container(&tap, leases.name())
        .into_iter()
        .filter(|r| r.is("ReplaceItem"))
        .collect();
    assert!(
        pre_flush_replaces.is_empty(),
        "Deferred progress must stay in memory before 3s max_interval elapses, saw {} replaces",
        pre_flush_replaces.len()
    );
    assert!(
        monitor.estimate_lag().await?.total_estimated_lag() > 0,
        "persisted lease checkpoint must still lag before 3s max_interval flush"
    );

    // Wait while still running (before stop()) for max_interval (3s) to trigger
    // an automatic ReplaceItem flush on the lease container.
    assert!(
        wait_for(Duration::from_secs(15), || {
            requests_targeting_container(&tap, leases.name())
                .into_iter()
                .any(|r| r.is("ReplaceItem") && r.status() == Some(200))
        })
        .await,
        "Deferred checkpoint must automatically flush via ReplaceItem once 3s max_interval elapses"
    );

    // Before stop(), the persisted lease checkpoint must already be caught up (lag == 0).
    assert!(
        wait_for_caught_up(Duration::from_secs(10), &monitor).await?,
        "timed Deferred flush must have persisted def-timed progress before stop()"
    );
    processor1.stop().await?;

    // Write post-stop items and restart: zero replay of def-base or def-timed.
    let ingested_after = write_items(monitored.client(), "def-after", 2).await?;
    let seen2 = Arc::new(Mutex::new(ItemMap::new()));
    let processor2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-deferred-timed-wl",
        "worker-timed-2",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen2)),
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
        wait_for(Duration::from_secs(15), || {
            *seen2.lock().unwrap() == ingested_after
                && has_change_feed_304_after_last_200(&tap, monitored.name())
        })
        .await,
        "restarted processor must deliver only post-flush items, got {:?}",
        *seen2.lock().unwrap()
    );
    processor2.stop().await?;
    assert_eq!(
        *seen2.lock().unwrap(),
        ingested_after,
        "restarted processor must deliver only post-flush items as ingested"
    );
    Ok(())
}

/// Under Eager checkpointing, every accepted batch persists to the lease store
/// immediately before `stop()`, and restarting delivers only post-stop items
/// (`E-CORE-01`).
#[spec_test]
pub async fn eager_multi_wave_persists_before_restart(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ingested_eager1 = write_items(monitored.client(), "eager1", 3).await?;

    let seen1 = Arc::new(Mutex::new(ItemMap::new()));
    let p1 = ChangeFeedProcessor::builder(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-eager-wl",
        "worker-1",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen1)),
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

    p1.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen1.lock().unwrap() == ingested_eager1
        })
        .await
    );
    assert!(
        wait_for_caught_up(Duration::from_secs(15), &monitor).await?,
        "Eager mode must persist checkpoint immediately before stop()"
    );
    assert_eq!(
        *seen1.lock().unwrap(),
        ingested_eager1,
        "every eager wave 1 item (id, pk, value) must match as ingested"
    );

    // Eager checkpointing MUST have persisted progress BEFORE stop().
    let running_states = monitor.leases().await?;
    assert!(
        !running_states.is_empty() && running_states.iter().all(|s| s.has_checkpoint()),
        "Eager mode must persist checkpoint immediately before stop()"
    );
    p1.stop().await?;

    let ingested_eager2 = write_items(monitored.client(), "eager2", 2).await?;
    let seen2 = Arc::new(Mutex::new(ItemMap::new()));
    let p2 = ChangeFeedProcessor::builder(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-eager-wl",
        "worker-2",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen2)),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    p2.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen2.lock().unwrap() == ingested_eager2
        })
        .await
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    p2.stop().await?;

    assert_eq!(
        *seen2.lock().unwrap(),
        ingested_eager2,
        "every eager wave 2 item (id, pk, value) must match as ingested with zero wave 1 replay"
    );
    Ok(())
}

/// When a source container is deleted and recreated with the same name before
/// `start()`, bootstrap refreshes and retains the new container RID across
/// subsequent polls (`E-CORE-02` Part 1).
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

    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let processor = ChangeFeedProcessorBuilder::new(
        stale_source_client,
        LeaseStoreOptions::cosmos_db(lease_client.clone()),
        "cfp-recreate-wl",
        "worker-recreate",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen)),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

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

    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen.lock().unwrap() == ingested_p1
        })
        .await,
        "Poll 1 must deliver initial items from recreated source container, got {:?}",
        *seen.lock().unwrap()
    );
    assert_eq!(*seen.lock().unwrap(), ingested_p1);

    // Poll 2: subsequent writes to the recreated container must also be delivered.
    let ingested_p2 = write_items(&fresh_source_client, "fresh-p2", 2).await?;
    let ingested_all = union_items([ingested_p1, ingested_p2]);
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen.lock().unwrap() == ingested_all
        })
        .await,
        "Poll 2 must retain refreshed RID and deliver subsequent writes, got {:?}",
        *seen.lock().unwrap()
    );
    processor.stop().await?;
    assert_eq!(
        *seen.lock().unwrap(),
        ingested_all,
        "Poll 1 + Poll 2 items must match as ingested"
    );
    Ok(())
}

/// When a source container is deleted and recreated with the same name while
/// the processor is already running, polls stay pinned to the original RID,
/// surface errors rather than crossing the RID boundary, and `stop()` exits
/// cleanly (`E-CORE-02` Part 2).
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

    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let poll_errors = Arc::new(Mutex::new(Vec::<(Option<String>, StatusCode)>::new()));
    let poll_errors_cb = Arc::clone(&poll_errors);
    let processor = ChangeFeedProcessorBuilder::new(
        source_client.clone(),
        LeaseStoreOptions::cosmos_db(lease_client.clone()),
        "cfp-live-recreate-wl",
        "worker-live-recreate",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen)),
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

    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen.lock().unwrap() == ingested_gen1
        })
        .await
    );
    assert_eq!(*seen.lock().unwrap(), ingested_gen1);
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);

    // Delete and recreate the source container with the same name while running.
    source_client.delete(None).await?;
    db.client()
        .create_container(ContainerProperties::new(source_name, "/pk".into()), None)
        .await?;
    db.wait_for_container_ready(source_name).await?;
    let recreated_client = db.client().container_client(source_name, None).await?;
    let _ingested_gen2 = write_items(&recreated_client, "gen2", 3).await?;

    // Running processor must surface poll failures via error_handler rather than reading gen2 items.
    assert!(
        wait_for(Duration::from_secs(15), || {
            !poll_errors.lock().unwrap().is_empty()
        })
        .await,
        "running processor must report poll failures via error_handler after source container recreation"
    );

    assert_eq!(
        *seen.lock().unwrap(),
        ingested_gen1,
        "running processor must never read items from a recreated container RID"
    );

    processor.stop().await?;
    assert!(!processor.is_started());
    Ok(())
}

/// Failing or panicking callbacks do not advance the checkpoint; subsequent
/// retries deliver the batch at least once and advance the persisted checkpoint
/// once the handler returns `Ok(())` (`E-CORE-03`).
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

    // Verify checkpoint actually advanced past retry-item-0 by restarting and
    // writing a new item: only the new item must be delivered.
    let ingested_post = write_items(monitored.client(), "after-recovery", 1).await?;
    let post_seen = Arc::new(Mutex::new(ItemMap::new()));
    let processor2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-replay-wl",
        "worker-replay-2",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&post_seen)),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor2.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *post_seen.lock().unwrap() == ingested_post
        })
        .await
    );
    processor2.stop().await?;
    assert_eq!(
        *post_seen.lock().unwrap(),
        ingested_post,
        "restarted processor must deliver only post-recovery item as ingested"
    );
    Ok(())
}

/// Repeated `start()` while running is a no-op, concurrent `stop()` calls
/// share one completion outcome, and every lease is cleanly released with
/// `owner == None` (`E-CORE-04`).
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

    processor.start().await?;
    processor.start().await?;
    assert!(processor.is_started());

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

/// Dropping an in-flight `start()` future settles cleanly back to `Stopped` for
/// immediate retry, and dropping an in-flight `stop()` future completes
/// background teardown cleanly so the processor can be restarted (`E-CORE-04`).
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

    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(delayed_leases),
        "cfp-drop-fut-wl",
        "worker-drop",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen)),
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

    // Drop in-flight start() future partway through bootstrap.
    let _ = tokio::time::timeout(Duration::from_millis(40), processor.start()).await;
    arm_start_delay.store(false, Ordering::SeqCst);

    // Retry start() until the dropped start() settles back to Stopped and succeeds.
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

    // Verify items are delivered and baseline checkpoint is persisted.
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen.lock().unwrap() == ingested_drop
        })
        .await
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    assert_eq!(
        *seen.lock().unwrap(),
        ingested_drop,
        "every item (id, pk, value) must match as ingested after dropped start() recovery"
    );

    // Arm stop delay, drop in-flight stop() future, and verify background teardown
    // completes cleanly and releases leases so the processor can restart.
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

    // Processor can be cleanly started and stopped again after dropped stop().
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

/// When an external owner takes over a lease (`412` on heartbeat), the running
/// worker drops ownership, waits for `lease_expiration_interval` of unchanged
/// ETag, re-acquires the lease, and delivers subsequent writes (`E-REC-01`).
#[spec_test]
pub async fn heartbeat_loss_reacquires_lease_and_delivers_new_writes(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ingested_hb1 = write_items(monitored.client(), "hb1", 2).await?;

    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-hb-loss-wl",
        "worker-hb",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen)),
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

    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen.lock().unwrap() == ingested_hb1
        })
        .await
    );
    assert_eq!(*seen.lock().unwrap(), ingested_hb1);
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);

    // Simulate a peer worker stealing the lease doc (bumping ETag + owner),
    // causing the running worker's next heartbeat replace to hit 412.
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

    // Wait for the running worker to detect 412 on heartbeat and fire lease_released_handler.
    assert!(
        wait_for(Duration::from_secs(10), || {
            tracker.released_events() >= 1 && tracker.owned_count() == 0
        })
        .await,
        "worker must drop lease ownership and fire lease_released_handler after 412 heartbeat loss"
    );

    // Wait for lease_expiration_interval (3s) of unchanged ETag, takeover, and wave 2.
    let ingested_hb2 = write_items(monitored.client(), "hb2", 2).await?;
    let ingested_hb_all = union_items([ingested_hb1, ingested_hb2]);
    assert!(
        wait_for(Duration::from_secs(15), || {
            tracker.acquired_events() >= 2
                && tracker.owned_count() == 1
                && *seen.lock().unwrap() == ingested_hb_all
        })
        .await,
        "worker must recover from 412 heartbeat loss, re-acquire lease, and deliver wave 2, got {:?}",
        *seen.lock().unwrap()
    );
    assert_eq!(
        *seen.lock().unwrap(),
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

/// Throttling Deferred periodic checkpoint replaces with `429` never wedges the
/// lease; subsequent waves continue processing and `stop()` persists progress
/// cleanly with zero replay on restart (`E-REC-02`).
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

    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(throttled_leases),
        "cfp-throttle-wl",
        "worker-throttle",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen)),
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

    // Now arm 429s on lease replaces, clear HttpTap, and write wave 1 so the
    // Deferred periodic checkpoint flush hits real 429 throttles.
    tap.clear();
    arm_throttle.store(true, Ordering::SeqCst);
    let ingested_throttle1 = write_items(monitored.client(), "throttle1", 4).await?;
    assert!(
        wait_for(Duration::from_secs(20), || {
            *seen.lock().unwrap() == ingested_throttle1
        })
        .await,
        "wave 1 must be delivered under Deferred mode, got {:?}",
        *seen.lock().unwrap()
    );
    assert_eq!(*seen.lock().unwrap(), ingested_throttle1);

    // Verify 429 throttles actually hit Deferred checkpoint ReplaceItem requests.
    assert!(
        wait_for(Duration::from_secs(15), || {
            requests_targeting_container(&tap, leases.name())
                .into_iter()
                .filter(|r| r.is("ReplaceItem") && r.status() == Some(429))
                .count()
                >= 1
        })
        .await,
        "E-REC-02: 429s must hit Deferred periodic ReplaceItem requests"
    );

    // Post-throttle wave 2 must continue flowing cleanly without wedging.
    let ingested_throttle2 = write_items(monitored.client(), "throttle2", 3).await?;
    let ingested_throttle12 = union_items([ingested_throttle1, ingested_throttle2]);
    assert!(
        wait_for(Duration::from_secs(20), || {
            *seen.lock().unwrap() == ingested_throttle12
                && has_change_feed_304_after_last_200(&tap, monitored.name())
        })
        .await,
        "post-throttle wave 2 must be delivered without wedging, got {:?}",
        *seen.lock().unwrap()
    );
    processor.stop().await?;
    assert_eq!(
        *seen.lock().unwrap(),
        ingested_throttle12,
        "wave 1 + wave 2 items must match as ingested under 429 throttles"
    );

    // Restart and write wave 3: verify wave 1 & wave 2 persisted with zero replay.
    let ingested_throttle3 = write_items(monitored.client(), "throttle3", 2).await?;
    let restart_seen = Arc::new(Mutex::new(ItemMap::new()));
    let processor2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-throttle-wl",
        "worker-throttle-2",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&restart_seen)),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;
    tap.clear();
    processor2.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *restart_seen.lock().unwrap() == ingested_throttle3
                && has_change_feed_304_after_last_200(&tap, monitored.name())
        })
        .await
    );
    processor2.stop().await?;
    assert_eq!(
        *restart_seen.lock().unwrap(),
        ingested_throttle3,
        "restarted processor must deliver only wave 3 items as ingested"
    );
    Ok(())
}

/// When a monitored partition splits while the processor is running, it creates
/// child leases, deletes the parent, acquires the children, and delivers all
/// post-split writes (`E-REC-03`).
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn split_creates_child_leases_and_delivers_post_split_writes(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    assert_feed_ranges!(monitored, 1);
    let ingested_pre = write_items(monitored.client(), "pre-split", 2).await?;

    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-split-wl",
        "worker-split",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen)),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_acquired_handler(tracker.on_acquired())
    .with_lease_released_handler(tracker.on_released())
    .build()?;

    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen.lock().unwrap() == ingested_pre
        })
        .await
    );
    assert_eq!(*seen.lock().unwrap(), ingested_pre);

    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);

    let ingested_post = write_items(monitored.client(), "post-split", 8).await?;
    let ingested_all = union_items([ingested_pre, ingested_post]);
    assert!(
        wait_for(Duration::from_secs(20), || {
            *seen.lock().unwrap() == ingested_all
        })
        .await,
        "all 2 pre-split + 8 post-split items should be delivered, got {:?}",
        *seen.lock().unwrap()
    );
    assert_eq!(
        *seen.lock().unwrap(),
        ingested_all,
        "every pre-split + post-split item (id, pk, value) must match as ingested"
    );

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

/// Transient `503`/`429` errors on `/pkranges` during live split recovery are
/// retried cleanly without failing the processor or dropping post-split writes
/// (`E-REC-03`).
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

    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        faulted_monitored,
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-pkr-fault-wl",
        "worker-pkr",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen)),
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

    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen.lock().unwrap() == ingested_pkr_pre
        })
        .await
    );
    assert_eq!(*seen.lock().unwrap(), ingested_pkr_pre);
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);

    tap.clear();
    arm_pkranges_faults.store(true, Ordering::SeqCst);
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);
    let ingested_pkr_post = write_items(monitored.client(), "pkr-post", 8).await?;

    let ingested_pkr_all = union_items([ingested_pkr_pre, ingested_pkr_post]);
    assert!(
        wait_for(Duration::from_secs(20), || {
            *seen.lock().unwrap() == ingested_pkr_all && tracker.owned_count() == 2
        })
        .await,
        "split must recover after transient pkranges 503/429 and deliver all 10 items, got {:?}",
        *seen.lock().unwrap()
    );
    assert_eq!(
        *seen.lock().unwrap(),
        ingested_pkr_all,
        "every pre-split + post-split item (id, pk, value) must match as ingested"
    );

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

/// Restarting with `lease_verification_enabled_on_restart = true` over an
/// interrupted partial split (parent + one existing child) succeeds without
/// failing validation, completes the missing sibling, deletes the parent, and
/// delivers writes across both partitions (`E-REC-04`).
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn reverify_on_restart_recovers_partial_split(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    assert_feed_ranges!(monitored, 1);
    let ingested_part_pre = write_items(monitored.client(), "part-pre", 2).await?;

    let seen1 = Arc::new(Mutex::new(ItemMap::new()));
    let p1 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-partial-split-wl",
        "worker-1",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen1)),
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
    p1.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen1.lock().unwrap() == ingested_part_pre
        })
        .await
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    p1.stop().await?;
    assert_eq!(*seen1.lock().unwrap(), ingested_part_pre);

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

    // Write post-split items and restart with lease_verification_enabled_on_restart(true).
    let ingested_part_post = write_items(monitored.client(), "part-post", 8).await?;
    let seen2 = Arc::new(Mutex::new(ItemMap::new()));
    let tracker2 = OwnedLeaseTracker::default();
    let p2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-partial-split-wl",
        "worker-2",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen2)),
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
            *seen2.lock().unwrap() == ingested_part_post && tracker2.owned_count() == 2
        })
        .await,
        "restart with reverify must finish partial split and deliver all 8 post-split writes, got {:?}",
        *seen2.lock().unwrap()
    );
    p2.stop().await?;
    assert_eq!(tracker2.owned_count(), 0);
    assert_eq!(
        *seen2.lock().unwrap(),
        ingested_part_post,
        "every post-split item (id, pk, value) must match as ingested"
    );

    let states = monitor.leases().await?;
    assert_two_child_leases_tile_full_keyspace(&states);
    Ok(())
}

/// When two physical partitions merge into one, existing logical leases keep
/// their bounds and cursors intact and continue delivering post-merge writes (`E-REC-05`).
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn physical_merge_preserves_logical_leases_and_delivers_writes(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);
    let ingested_pre_merge = write_items(monitored.client(), "pre-merge", 4).await?;

    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-merge-wl",
        "worker-merge",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen)),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen.lock().unwrap() == ingested_pre_merge
        })
        .await
    );
    assert_eq!(*seen.lock().unwrap(), ingested_pre_merge);

    monitored.simple_partition_merge().await?;
    assert_feed_ranges!(monitored, 1);
    let ingested_post_merge = write_items(monitored.client(), "post-merge", 6).await?;

    let ingested_merge_all = union_items([ingested_pre_merge, ingested_post_merge]);
    assert!(
        wait_for(Duration::from_secs(20), || {
            *seen.lock().unwrap() == ingested_merge_all
        })
        .await,
        "all 4 pre-merge + 6 post-merge items must be delivered, got {:?}",
        *seen.lock().unwrap()
    );
    processor.stop().await?;
    assert_eq!(
        *seen.lock().unwrap(),
        ingested_merge_all,
        "every pre-merge + post-merge item (id, pk, value) must match as ingested"
    );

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

/// When only a subset of leases are immediately acquirable on an acquisition
/// scan, the worker keeps the acquired lease running immediately and acquires
/// the remaining lease once its expiration interval elapses (`E-REC-06`).
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn partial_acquisition_keeps_acquired_leases_and_acquires_remaining(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);
    let ingested_pa_init = write_items(monitored.client(), "pa-init", 4).await?;

    // Bootstrap and cleanly release 2 leases.
    let init_seen = Arc::new(Mutex::new(ItemMap::new()));
    let p_init = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-partial-acq-wl",
        "worker-init",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&init_seen)),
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
        wait_for(Duration::from_secs(15), || {
            *init_seen.lock().unwrap() == ingested_pa_init
        })
        .await
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    p_init.stop().await?;
    assert_eq!(*init_seen.lock().unwrap(), ingested_pa_init);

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
    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-partial-acq-wl",
        "worker-acq",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen)),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .with_lease_renew_interval(Duration::from_secs(1))
    .with_lease_expiration_interval(Duration::from_secs(3))
    .with_lease_acquired_handler(tracker.on_acquired())
    .with_lease_released_handler(tracker.on_released())
    .build()?;

    processor.start().await?;
    // Immediately acquires the unowned lease (1 of 2 total) before stale-peer expires.
    assert!(
        wait_for(Duration::from_secs(5), || tracker.owned_count() >= 1).await,
        "partial acquisition must immediately own available lease"
    );
    assert_eq!(monitor.leases().await?.len(), 2);

    // After expiration interval elapses, acquires the second lease and delivers all 8 items.
    assert!(
        wait_for(Duration::from_secs(15), || {
            tracker.owned_count() == 2 && *seen.lock().unwrap() == ingested_pa_wave2
        })
        .await,
        "processor must acquire remaining lease on later scan and deliver all 8 writes, got {:?}",
        *seen.lock().unwrap()
    );
    processor.stop().await?;
    assert_eq!(tracker.owned_count(), 0);
    assert_eq!(
        *seen.lock().unwrap(),
        ingested_pa_wave2,
        "every wave 2 item (id, pk, value) must match as ingested"
    );
    Ok(())
}

/// Both `ChangeFeedProcessor::start()` and `ChangeFeedProcessorMonitor` fail
/// fast with `400 BadRequest` when the Cosmos DB lease container has positive
/// `default_ttl` or a non-`/id` partition key (`E-WIRE-04`).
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

/// `ChangeFeedProcessorMonitor::leases()` sends HTTP requests ONLY to the lease
/// container (zero monitored-container or `/pkranges` traffic) both before and
/// after workload initialization (`E-MON-01`).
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

    // Uninitialized workload: every recorded HTTP request targets the lease container only.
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

    // Initialize and process 2 items, then stop.
    let ingested_mon01 = write_items(monitored.client(), "mon01", 2).await?;
    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mon01-wl",
        "worker-mon01",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen)),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;
    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen.lock().unwrap() == ingested_mon01
        })
        .await
    );
    processor.stop().await?;
    assert_eq!(*seen.lock().unwrap(), ingested_mon01);

    // Initialized leases(): EVERY HTTP request must target the lease container only.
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

/// Single-page lease listing executes exactly 1 `QueryItem` request against the
/// lease container and zero `MetadataQueryPlan` requests (`E-WIRE-01`).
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
    let lease_queries: Vec<_> = requests_targeting_container(&tap, leases.name())
        .into_iter()
        .filter(|r| r.is("QueryItem"))
        .collect();
    assert_eq!(
        lease_queries.len(),
        1,
        "E-WIRE-01: single-page lease list must execute exactly 1 QueryItem request"
    );
    Ok(())
}

/// Cosmos DB lease documents store readable `cfp:<workload_key>:<id>` IDs and
/// SQL-queryable nested JSON `payload` objects (`E-WIRE-07`).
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

    let raw_docs: Vec<serde_json::Value> = leases.query_all("SELECT * FROM c").await?;
    assert!(raw_docs.iter().any(|d| {
        d.get("id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id.starts_with("cfp:cfp-wire07-wl_"))
            && d.get("payload").is_some_and(serde_json::Value::is_object)
    }));
    Ok(())
}

/// `ChangeFeedProcessorMonitor::estimate_lag()` reports `0` when caught up and
/// a positive estimate after new items are written (`E-MON-02`).
#[spec_test]
pub async fn monitor_estimate_lag_reports_zero_when_caught_up_and_positive_after_writes(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ingested_mon02 = write_items(monitored.client(), "mon02", 3).await?;
    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-mon02-wl",
        "worker-mon02",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen)),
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
    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen.lock().unwrap() == ingested_mon02
        })
        .await
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor.stop().await?;
    assert_eq!(*seen.lock().unwrap(), ingested_mon02);

    assert_eq!(monitor.estimate_lag().await?.total_estimated_lag(), 0);
    let _ingested_after = write_items(monitored.client(), "mon02-after", 2).await?;
    assert!(monitor.estimate_lag().await?.total_estimated_lag() >= 1);
    Ok(())
}

/// A separate `ChangeFeedProcessorMonitor` encountering `410` after an external
/// split refreshes partition ranges once, reports `0` lag while both children
/// are caught up, and reports aggregate lag `>= 2` once items span both split
/// partitions (`E-MON-03`).
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn monitor_estimate_lag_handles_external_split(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    assert_feed_ranges!(monitored, 1);
    let ingested_ext_pre = write_items(monitored.client(), "ext-pre", 2).await?;

    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-ext-split-wl",
        "worker-ext",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen)),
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

    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            *seen.lock().unwrap() == ingested_ext_pre
        })
        .await
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor.stop().await?;
    assert_eq!(*seen.lock().unwrap(), ingested_ext_pre);

    // Trigger an external split while stopped; monitor must refresh 410 and
    // report exact 0 lag before any post-split writes occur.
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);

    assert_eq!(
        monitor.estimate_lag().await?.total_estimated_lag(),
        0,
        "E-MON-03: lag must be 0 right after external split with no new writes"
    );

    // Write >= 8 items across diverse PKs spanning both child partitions and
    // verify aggregate lag >= 2.
    let _ingested_ext_post = write_items(monitored.client(), "ext-post", 8).await?;
    let lag = monitor.estimate_lag().await?;
    assert!(
        lag.total_estimated_lag() >= 2,
        "E-MON-03: expected aggregate lag >= 2 across both split partitions, got {}",
        lag.total_estimated_lag()
    );
    Ok(())
}

/// While a user callback is blocked, `ChangeFeedProcessorMonitor` remains
/// non-blocking and reports lease ownership and lag while lifecycle hooks
/// (`with_lease_acquired_handler` and `with_lease_released_handler`) fire
/// cleanly with panic isolation (`E-OBS-01`).
#[spec_test]
pub async fn status_and_monitor_stay_non_blocking_during_blocked_callback(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let ingested_obs = write_items(monitored.client(), "obs", 2).await?;

    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Notify::new());
    let tracker = OwnedLeaseTracker::default();
    let acquired_panicked = Arc::new(AtomicBool::new(false));
    let seen_cb = Arc::clone(&seen);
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
            let seen_cb = Arc::clone(&seen_cb);
            let entered_cb = Arc::clone(&entered_cb);
            let release_cb = Arc::clone(&release_cb);
            async move {
                log_received_items(&ctx, &items);
                entered_cb.store(true, Ordering::SeqCst);
                release_cb.notified().await;
                let mut guard = seen_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        guard.insert(doc.id.clone(), doc.clone());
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

    // Public monitor must concurrently inspect owned leases & lag without blocking.
    let states = monitor.leases().await?;
    assert!(states
        .iter()
        .any(|s| s.owner() == Some("worker-obs") && s.last_heartbeat_at().is_some()));
    assert!(monitor.estimate_lag().await?.total_estimated_lag() >= 1);

    // Release callback gate and verify caught-up checkpoint, lease_released_handler, and clean stop.
    release.notify_waiters();
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor.stop().await?;
    assert!(!processor.is_started());
    assert_eq!(tracker.owned_count(), 0);
    assert!(tracker.released_events() >= 1);
    assert_eq!(
        *seen.lock().unwrap(),
        ingested_obs,
        "every delivered item (id, pk, value) must match as ingested"
    );
    Ok(())
}

/// Under `LatestVersion` mode, multi-PK creates and `replace_item` updates
/// paginate cleanly across small `max_item_count` pages and deliver every
/// item's final version with zero missing changes and zero replay of untouched
/// Wave 1 items after a stop/restart.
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

    let wave1_seen = Arc::new(Mutex::new(ItemMap::new()));
    let processor1 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-lv-complete-wl",
        "worker-lv-1",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&wave1_seen)),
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

    processor1.start().await?;
    assert!(
        wait_for(Duration::from_secs(30), || {
            *wave1_seen.lock().unwrap() == expected_wave1
        })
        .await,
        "Wave 1 must deliver every create and update at its final version, got {:?}",
        *wave1_seen.lock().unwrap()
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor1.stop().await?;
    assert_eq!(
        *wave1_seen.lock().unwrap(),
        expected_wave1,
        "every Wave 1 item (id, pk, value) must match its final ingested version"
    );

    // Wave 2 (while stopped): 2 new items + replace_item updates to 2 Wave 1 items.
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

    let wave2_seen = Arc::new(Mutex::new(ItemMap::new()));
    let processor2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-lv-complete-wl",
        "worker-lv-2",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&wave2_seen)),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_max_item_count(page_limit)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor2.start().await?;
    assert!(
        wait_for(Duration::from_secs(30), || {
            *wave2_seen.lock().unwrap() == expected_wave2
        })
        .await,
        "Wave 2 must deliver only new/updated items with zero replay of untouched Wave 1 items, got {:?}",
        *wave2_seen.lock().unwrap()
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor2.stop().await?;

    assert_eq!(
        *wave2_seen.lock().unwrap(),
        expected_wave2,
        "every Wave 2 item (id, pk, value) must match as ingested with zero untouched Wave 1 replay"
    );
    Ok(())
}

/// Under `LatestVersion` mode, creates and `replace_item` updates across a
/// mid-stream physical partition split with small `max_item_count` pagination
/// deliver every final version with zero missing changes across both children.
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

    let seen = Arc::new(Mutex::new(ItemMap::new()));
    let tracker = OwnedLeaseTracker::default();
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-lv-split-complete-wl",
        "worker-lv-split",
        ChangeFeedMode::LatestVersion,
        collect_items(Arc::clone(&seen)),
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

    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(20), || {
            *seen.lock().unwrap() == expected_pre
        })
        .await,
        "pre-split creates and updates must all be delivered"
    );
    assert_eq!(*seen.lock().unwrap(), expected_pre);
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);

    // Split into 2 physical partitions and write post-split creates + updates.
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
            tracker.owned_count() == 2 && *seen.lock().unwrap() == expected_final
        })
        .await,
        "all post-split creates and updates must reach final versions across both child leases, got {:?}",
        *seen.lock().unwrap()
    );
    assert!(wait_for_caught_up(Duration::from_secs(15), &monitor).await?);
    processor.stop().await?;
    assert_eq!(tracker.owned_count(), 0);
    assert_eq!(
        *seen.lock().unwrap(),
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

/// Under `AllVersionsAndDeletes` mode starting from `Now`, the processor emits
/// `A-IM: Full-Fidelity Feed`, skips pre-start documents, and delivers every
/// intermediate `Create`, `Replace` (`v1 -> v2 -> v3`), and `Delete` event in
/// monotonic per-item order across small `max_item_count` pagination and a
/// stop/restart with zero missing changes and zero replays.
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

    tap.clear();
    processor1.start().await?;

    // Wait until the initial StartFrom::Now poll establishes a persisted baseline
    // checkpoint so subsequent writes cannot race with `If-None-Match: *`.
    assert!(
        wait_for_avad_baseline(&tap, &monitor).await?,
        "AVAD processor must send A-IM: Full-Fidelity Feed and persist initial Now checkpoint"
    );

    // Wave 1: multi-PK creates + intermediate replaces (v1 -> v2 -> v3) + delete.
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

    // Wave 2 (while stopped): replace + delete existing item, create + replace new item.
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

/// Under `AllVersionsAndDeletes` mode with default `Deferred` checkpointing,
/// intermediate `Create`, `Replace`, and `Delete` events stay in memory until
/// `stop()`, flush atomically in exactly 1 `ReplaceItem` per lease on `stop()`,
/// and do not replay on restart.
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

    tap.clear();
    processor1.start().await?;
    assert!(
        wait_for_avad_baseline(&tap, &monitor).await?,
        "AVAD Deferred processor must send A-IM: Full-Fidelity Feed and persist initial Now baseline"
    );

    // Clear HttpTap after baseline checkpoint and write Wave 1 (create -> replace -> replace -> delete,
    // plus create -> replace on a second PK). Under default 300s Deferred mode, all 6 events
    // must remain in memory with zero ReplaceItem writes before stop().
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

    let pre_stop_replaces: Vec<_> = requests_targeting_container(&tap, leases.name())
        .into_iter()
        .filter(|r| r.is("ReplaceItem"))
        .collect();
    assert!(
        pre_stop_replaces.is_empty(),
        "Deferred AVAD mode must keep Wave 1 checkpoints in memory before stop(), saw {} replaces",
        pre_stop_replaces.len()
    );

    // Clear HttpTap and verify stop() flushes + releases atomically in 1 ReplaceItem per lease.
    tap.clear();
    processor1.stop().await?;
    let stop_replaces: Vec<_> = requests_targeting_container(&tap, leases.name())
        .into_iter()
        .filter(|r| r.is("ReplaceItem"))
        .collect();
    let expected_leases = monitored.feed_range_count().await?;
    assert_eq!(
        stop_replaces.len(),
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

    // Wave 2 while stopped: replace + delete avad-d1, create + replace avad-d2.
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
