// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use azure_core::http::StatusCode;
use azure_data_cosmos::{
    change_feed::{
        ChangeFeedCheckpointPolicy, ChangeFeedProcessor, ChangeFeedProcessorBuilder,
        ChangeFeedProcessorContext, ChangeFeedProcessorMonitor, LeaseStoreOptions,
    },
    models::{ChangeFeedItem, ContainerProperties},
    options::ChangeFeedMode,
    ContainerClient, CosmosError, CosmosStatus,
};
use cosspec::{
    assert_feed_ranges,
    faults::{self, Op},
    spec_test,
    testdata::Item,
    ExclusiveContainer, ExclusiveDatabase, HttpTap, SpecResult,
};
use futures::future;
use std::{
    collections::BTreeSet,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

async fn write_items(container: &ContainerClient, prefix: &str, count: usize) -> SpecResult {
    for i in 0..count {
        let id = format!("{prefix}-{i}");
        let pk = format!("pk-{}", i % 4);
        let item = Item::new(&id, &pk, i as i64);
        container.create_item(&pk, &id, &item, None).await?;
    }
    Ok(())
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

fn requests_targeting_container<'a>(
    tap: &'a HttpTap,
    container_name: &str,
) -> Vec<cosspec::http_tap::HttpRecord> {
    let needle = format!("/colls/{container_name}");
    tap.records()
        .into_iter()
        .filter(|r| r.url.contains(&needle))
        .collect()
}

/// Under default Deferred checkpointing, `stop()` flushes dirty progress and
/// clears `owner = null` in a single atomic conditional replace per lease, and
/// restarting delivers only post-stop writes with zero replay (`E-CORE-01`, `E-WIRE-06`).
#[spec_test]
pub async fn deferred_multi_wave_flushes_atomically_on_stop_without_replay(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    write_items(monitored.client(), "wave1", 4).await?;

    let wave1_seen = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let wave1_cb = Arc::clone(&wave1_seen);
    let processor1 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-deferred-wl",
        "worker-1",
        ChangeFeedMode::LatestVersion,
        move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<Item>>| {
            let wave1_cb = Arc::clone(&wave1_cb);
            async move {
                let mut seen = wave1_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        seen.insert(doc.id.clone());
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from_beginning()
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor1.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || wave1_seen.lock().unwrap().len()
            == 4)
        .await,
        "wave 1 items should all be delivered"
    );

    // Wait briefly for Deferred in-memory Ack to settle, then clear HttpTap
    // and verify stop() executes exactly 1 ReplaceItem per lease (atomic Flush+Release).
    tokio::time::sleep(Duration::from_millis(50)).await;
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

    // Write wave 2 while stopped and restart; wave 1 must NOT be replayed.
    write_items(monitored.client(), "wave2", 3).await?;
    let wave2_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let wave2_cb = Arc::clone(&wave2_seen);
    let processor2 = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-deferred-wl",
        "worker-2",
        ChangeFeedMode::LatestVersion,
        move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<Item>>| {
            let wave2_cb = Arc::clone(&wave2_cb);
            async move {
                let mut seen = wave2_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        seen.push(doc.id.clone());
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from_beginning()
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor2.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || wave2_seen.lock().unwrap().len()
            == 3)
        .await,
        "wave 2 items should all be delivered"
    );
    processor2.stop().await?;

    let seen_ids: BTreeSet<String> = wave2_seen.lock().unwrap().iter().cloned().collect();
    assert_eq!(
        seen_ids,
        BTreeSet::from([
            "wave2-0".to_owned(),
            "wave2-1".to_owned(),
            "wave2-2".to_owned(),
        ]),
        "restarted processor must deliver only post-stop writes with zero wave-1 replay"
    );
    Ok(())
}

/// Under Eager checkpointing, every accepted batch persists immediately and
/// restarting delivers only post-stop items (`E-CORE-01`).
#[spec_test]
pub async fn eager_multi_wave_persists_before_restart(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    write_items(monitored.client(), "eager1", 3).await?;

    let seen1 = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let seen1_cb = Arc::clone(&seen1);
    let p1 = ChangeFeedProcessor::builder(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-eager-wl",
        "worker-1",
        ChangeFeedMode::LatestVersion,
        move |_ctx, items: Vec<ChangeFeedItem<Item>>| {
            let seen1_cb = Arc::clone(&seen1_cb);
            async move {
                let mut g = seen1_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        g.insert(doc.id.clone());
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from_beginning()
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    p1.start().await?;
    assert!(wait_for(Duration::from_secs(15), || seen1.lock().unwrap().len() == 3).await);
    p1.stop().await?;

    write_items(monitored.client(), "eager2", 2).await?;
    let seen2 = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let seen2_cb = Arc::clone(&seen2);
    let p2 = ChangeFeedProcessor::builder(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-eager-wl",
        "worker-2",
        ChangeFeedMode::LatestVersion,
        move |_ctx, items: Vec<ChangeFeedItem<Item>>| {
            let seen2_cb = Arc::clone(&seen2_cb);
            async move {
                let mut g = seen2_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        g.insert(doc.id.clone());
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from_beginning()
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    p2.start().await?;
    assert!(wait_for(Duration::from_secs(15), || seen2.lock().unwrap().len() == 2).await);
    p2.stop().await?;

    assert_eq!(
        *seen2.lock().unwrap(),
        BTreeSet::from(["eager2-0".to_owned(), "eager2-1".to_owned()])
    );
    Ok(())
}

/// When a source container is deleted and recreated with the same name before
/// `start()`, bootstrap refreshes and retains the new container RID and reads
/// all changes from the recreated container (`E-CORE-02`).
#[spec_test]
pub async fn recreated_source_container_before_start_uses_refreshed_rid(
    db: ExclusiveDatabase,
) -> SpecResult {
    let source_name = "cfp-recreate-source";
    let lease_name = "cfp-recreate-leases";

    db.client()
        .create_container(ContainerProperties::new(source_name, "/pk".into()), None)
        .await?;
    db.client()
        .create_container(ContainerProperties::new(lease_name, "/id".into()), None)
        .await?;

    // Obtain a ContainerClient bound to the original container RID, then recreate it.
    let stale_source_client = db.client().container_client(source_name, None).await?;
    let lease_client = db.client().container_client(lease_name, None).await?;

    stale_source_client.delete(None).await?;
    db.client()
        .create_container(ContainerProperties::new(source_name, "/pk".into()), None)
        .await?;

    let fresh_source_client = db.client().container_client(source_name, None).await?;
    write_items(&fresh_source_client, "fresh", 3).await?;

    let seen = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let seen_cb = Arc::clone(&seen);
    let processor = ChangeFeedProcessorBuilder::new(
        stale_source_client,
        LeaseStoreOptions::cosmos_db(lease_client),
        "cfp-recreate-wl",
        "worker-recreate",
        ChangeFeedMode::LatestVersion,
        move |_ctx, items: Vec<ChangeFeedItem<Item>>| {
            let seen_cb = Arc::clone(&seen_cb);
            async move {
                let mut g = seen_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        g.insert(doc.id.clone());
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from_beginning()
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || seen.lock().unwrap().len() == 3).await,
        "processor must deliver items from recreated source container"
    );
    assert!(processor.status().container_rid().is_some());
    processor.stop().await?;
    Ok(())
}

/// Failing or panicking callbacks do not advance the checkpoint; subsequent
/// retries deliver the batch at least once and advance once the handler
/// returns `Ok(())` (`E-CORE-03`).
#[spec_test]
pub async fn handler_error_and_panic_replay_until_success(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    write_items(monitored.client(), "retry-item", 1).await?;

    let attempts = Arc::new(AtomicUsize::new(0));
    let delivered = Arc::new(Mutex::new(Vec::<String>::new()));
    let attempts_cb = Arc::clone(&attempts);
    let delivered_cb = Arc::clone(&delivered);

    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-replay-wl",
        "worker-replay",
        ChangeFeedMode::LatestVersion,
        move |_ctx, items: Vec<ChangeFeedItem<Item>>| {
            let attempts_cb = Arc::clone(&attempts_cb);
            let delivered_cb = Arc::clone(&delivered_cb);
            async move {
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
                        g.push(doc.id.clone());
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from_beginning()
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(15), || !delivered
            .lock()
            .unwrap()
            .is_empty())
        .await
    );
    processor.stop().await?;

    assert_eq!(*delivered.lock().unwrap(), vec!["retry-item-0".to_owned()]);
    assert!(attempts.load(Ordering::SeqCst) >= 3);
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
        |_ctx, _items: Vec<ChangeFeedItem<Item>>| async { Ok(()) },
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
    write_items(monitored.client(), "pre-split", 2).await?;

    let seen = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let seen_cb = Arc::clone(&seen);
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-split-wl",
        "worker-split",
        ChangeFeedMode::LatestVersion,
        move |_ctx, items: Vec<ChangeFeedItem<Item>>| {
            let seen_cb = Arc::clone(&seen_cb);
            async move {
                let mut g = seen_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        g.insert(doc.id.clone());
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from_beginning()
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor.start().await?;
    assert!(wait_for(Duration::from_secs(15), || seen.lock().unwrap().len() == 2).await);

    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);
    write_items(monitored.client(), "post-split", 8).await?;

    assert!(
        wait_for(Duration::from_secs(20), || seen.lock().unwrap().len() == 10).await,
        "all 2 pre-split + 8 post-split items should be delivered, got {}",
        seen.lock().unwrap().len()
    );

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-split-wl",
        ChangeFeedMode::LatestVersion,
    )?;
    assert!(
        wait_for(Duration::from_secs(15), || {
            processor.status().owned_lease_count() == 2
        })
        .await,
        "processor should own both child leases after split"
    );

    processor.stop().await?;
    let states = monitor.leases().await?;
    assert_eq!(
        states.len(),
        2,
        "parent deleted and 2 child leases persisted"
    );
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
    write_items(monitored.client(), "pre-merge", 4).await?;

    let seen = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let seen_cb = Arc::clone(&seen);
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-merge-wl",
        "worker-merge",
        ChangeFeedMode::LatestVersion,
        move |_ctx, items: Vec<ChangeFeedItem<Item>>| {
            let seen_cb = Arc::clone(&seen_cb);
            async move {
                let mut g = seen_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        g.insert(doc.id.clone());
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from_beginning()
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor.start().await?;
    assert!(wait_for(Duration::from_secs(15), || seen.lock().unwrap().len() == 4).await);

    monitored.simple_partition_merge().await?;
    assert_feed_ranges!(monitored, 1);
    write_items(monitored.client(), "post-merge", 6).await?;

    assert!(
        wait_for(Duration::from_secs(20), || seen.lock().unwrap().len() == 10).await,
        "all 4 pre-merge + 6 post-merge items must be delivered, got {}",
        seen.lock().unwrap().len()
    );
    processor.stop().await?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-merge-wl",
        ChangeFeedMode::LatestVersion,
    )?;
    assert_eq!(
        monitor.leases().await?.len(),
        2,
        "logical leases preserve their narrowed bounds across physical merge"
    );
    Ok(())
}

/// Throttling lease replaces with `429` under Deferred mode never wedges the
/// lease; processing continues and `stop()` persists progress cleanly (`E-REC-02`).
#[spec_test]
pub async fn throttled_deferred_checkpoint_recovers_and_flushes_on_stop(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    write_items(monitored.client(), "throttle", 4).await?;

    let throttled_leases = leases
        .client_with_faults([faults::throttle(Op::ReplaceItem).times(6)])
        .await?;

    let seen = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let seen_cb = Arc::clone(&seen);
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(throttled_leases),
        "cfp-throttle-wl",
        "worker-throttle",
        ChangeFeedMode::LatestVersion,
        move |_ctx, items: Vec<ChangeFeedItem<Item>>| {
            let seen_cb = Arc::clone(&seen_cb);
            async move {
                let mut g = seen_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        g.insert(doc.id.clone());
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from_beginning()
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor.start().await?;
    assert!(
        wait_for(Duration::from_secs(20), || seen.lock().unwrap().len() == 4).await,
        "lease must stay active and deliver all items despite 429s"
    );
    processor.stop().await?;
    Ok(())
}

/// `ChangeFeedProcessorMonitor::leases()` sends zero HTTP requests to the
/// monitored container (wire-verified via `HttpTap`), and `estimate_lag()`
/// reports `0` when caught up and `> 0` after new writes (`E-MON-01`, `E-MON-02`,
/// `E-WIRE-01`, `E-WIRE-07`).
#[spec_test]
pub async fn monitor_leases_sends_zero_source_http_and_readable_lease_docs(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-monitor-wl",
        ChangeFeedMode::LatestVersion,
    )?;

    // Uninitialized workload: 0 source container HTTP requests on HttpTap.
    tap.clear();
    assert!(monitor.leases().await?.is_empty());
    assert_eq!(monitor.estimate_lag().await?.total_estimated_lag(), 0);
    assert!(
        requests_targeting_container(&tap, monitored.name()).is_empty(),
        "E-MON-01: uninitialized monitor calls must send 0 HTTP requests to monitored container"
    );

    // Process 3 items and stop.
    write_items(monitored.client(), "mon", 3).await?;
    let seen = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let seen_cb = Arc::clone(&seen);
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-monitor-wl",
        "worker-mon",
        ChangeFeedMode::LatestVersion,
        move |_ctx, items: Vec<ChangeFeedItem<Item>>| {
            let seen_cb = Arc::clone(&seen_cb);
            async move {
                let mut g = seen_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        g.insert(doc.id.clone());
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from_beginning()
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor.start().await?;
    assert!(wait_for(Duration::from_secs(15), || seen.lock().unwrap().len() == 3).await);
    processor.stop().await?;

    // Wire-verify E-MON-01 & E-WIRE-01: leases() sends 0 HTTP requests to monitored
    // container and 1 single-page query to the lease container.
    tap.clear();
    let states = monitor.leases().await?;
    assert!(
        requests_targeting_container(&tap, monitored.name()).is_empty(),
        "E-MON-01: leases() must send 0 HTTP requests to monitored container"
    );
    let lease_queries: Vec<_> = requests_targeting_container(&tap, leases.name())
        .into_iter()
        .filter(|r| r.is("QueryItem"))
        .collect();
    assert_eq!(
        lease_queries.len(),
        1,
        "E-WIRE-01: single-page lease list must execute exactly 1 query request"
    );
    assert!(!states.is_empty());
    assert!(states
        .iter()
        .all(|s| s.has_checkpoint() && s.owner().is_none()));

    // Wire-verify E-WIRE-07: lease documents have readable cfp:<workload_key>:<id> IDs
    // and nested JSON `payload` queryable via SQL.
    let raw_docs: Vec<serde_json::Value> = leases.query_all("SELECT * FROM c").await?;
    assert!(raw_docs.iter().any(|d| {
        d.get("id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id.starts_with("cfp:cfp-monitor-wl_"))
            && d.get("payload").is_some_and(serde_json::Value::is_object)
    }));

    // E-MON-02: caught up -> 0; new writes -> > 0.
    assert_eq!(monitor.estimate_lag().await?.total_estimated_lag(), 0);
    write_items(monitored.client(), "mon-after", 2).await?;
    assert!(monitor.estimate_lag().await?.total_estimated_lag() >= 1);
    Ok(())
}

/// A separate `ChangeFeedProcessorMonitor` encountering `410` after an external
/// split refreshes partition ranges once and retries cleanly without failing (`E-MON-03`).
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn monitor_estimate_lag_handles_external_split(
    #[profile(empty)] monitored: ExclusiveContainer,
    #[profile(leases)] leases: ExclusiveContainer,
) -> SpecResult {
    assert_feed_ranges!(monitored, 1);
    write_items(monitored.client(), "ext-pre", 2).await?;

    let seen = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let seen_cb = Arc::clone(&seen);
    let processor = ChangeFeedProcessorBuilder::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-ext-split-wl",
        "worker-ext",
        ChangeFeedMode::LatestVersion,
        move |_ctx, items: Vec<ChangeFeedItem<Item>>| {
            let seen_cb = Arc::clone(&seen_cb);
            async move {
                let mut g = seen_cb.lock().unwrap();
                for item in items {
                    if let Some(doc) = item.current() {
                        g.insert(doc.id.clone());
                    }
                }
                Ok(())
            }
        },
    )
    .with_start_from_beginning()
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(50))
    .build()?;

    processor.start().await?;
    assert!(wait_for(Duration::from_secs(15), || seen.lock().unwrap().len() == 2).await);
    processor.stop().await?;

    // Trigger an external split while processor is stopped and inspect lag via monitor.
    monitored.simple_partition_split().await?;
    assert_feed_ranges!(monitored, 2);
    write_items(monitored.client(), "ext-post", 2).await?;

    let monitor = ChangeFeedProcessorMonitor::new(
        monitored.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "cfp-ext-split-wl",
        ChangeFeedMode::LatestVersion,
    )?;
    let lag = monitor.estimate_lag().await?;
    assert!(lag.total_estimated_lag() >= 1);
    Ok(())
}
