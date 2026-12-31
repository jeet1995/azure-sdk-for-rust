// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{
    insert, keys_for, lease_id, partition_keys, stop_after, wave, wire, Deliveries, Keys, Wave,
    EXPIRATION, POLL, RENEW,
};
use azure_data_cosmos::{
    change_feed::{ChangeFeedCheckpointPolicy, ChangeFeedProcessor, LeaseStoreOptions},
    options::{ChangeFeedMode, ChangeFeedStartFrom, ReadFeedRangesOptions},
};
use cosspec::{spec_test, ExclusiveContainer, HttpTap, SpecResult};
use std::time::Duration;

pub(super) async fn observed_keys(source: &ExclusiveContainer, count: usize) -> SpecResult<Keys> {
    let observer = source.client_with_faults([]).await?;
    let ranges = observer
        .read_feed_ranges(Some(
            ReadFeedRangesOptions::default().with_force_refresh(true),
        ))
        .await?;
    assert_eq!(
        ranges.len(),
        count,
        "physical topology change was not observed"
    );
    keys_for(&observer, &ranges).await
}

async fn wait_for_child_coverage(leases: &ExclusiveContainer, keys: &Keys) -> SpecResult {
    let children = wire::wait_leases(
        leases,
        &format!("retired parents and children {:?}", keys.keys()),
        |r| r.keys().eq(keys.keys()),
    )
    .await?;
    assert!(
        children.keys().eq(keys.keys()),
        "lease ranges {:?}, physical ranges {:?}",
        children.keys(),
        keys.keys()
    );
    let mut cursor = "";
    for (id, record) in &children {
        assert_eq!(record.feed_range["min"], cursor, "gap or overlap at {id}");
        cursor = &record.feed_range["max"];
    }
    assert_eq!(cursor, "FF");
    Ok(())
}

/// A running worker retires the parent and checkpoints both children after a physical split.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn split_while_running(
    #[profile(empty)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let parent = observed_keys(&source, 1).await?;
    let initial = wave(&parent, "parent", 10);
    insert(source.client(), &initial).await?;
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;
    let children = stop_after(&worker, &log, async {
        worker.start().await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await?;
        source.simple_partition_split().await?;
        let keys = observed_keys(&source, 2).await?;
        let changes = wave(&keys, "child", 10);
        insert(&source.client_with_faults([]).await?, &changes).await?;
        wait_for_child_coverage(&leases, &keys).await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &changes).await?;
        Ok(changes)
    })
    .await?;
    log.verify_orders(&[&initial, &children]);
    Ok(())
}

/// A worker resumes after a split while stopped with the default restart checks.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn split_while_stopped(
    #[profile(empty)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let initial = wave(&observed_keys(&source, 1).await?, "parent", 10);
    insert(source.client(), &initial).await?;
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .with_lease_acquire_interval(RENEW)
    .with_lease_renew_interval(RENEW)
    .with_lease_expiration_interval(EXPIRATION)
    .with_lease_verification_enabled_on_restart(false)
    .build()?;
    stop_after(&worker, &log, async {
        worker.start().await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await
    })
    .await?;
    log.verify_orders(&[&initial]);

    source.simple_partition_split().await?;
    let children = observed_keys(&source, 2).await?;
    let offline = wave(&children, "offline", 10);
    insert(&source.client_with_faults([]).await?, &offline).await?;
    tap.clear();
    log.clear();
    stop_after(&worker, &log, async {
        worker.start().await?;
        wait_for_child_coverage(&leases, &children).await?;
        log.wait_for_orders(&offline).await
    })
    .await?;
    log.verify_orders_allowing_replays(&[&offline], &[&initial]);
    Ok(())
}

/// Restart verification also permits recovery from a split while stopped.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn split_while_stopped_with_verification(
    #[profile(empty)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let initial = wave(&observed_keys(&source, 1).await?, "parent", 10);
    insert(source.client(), &initial).await?;
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .with_lease_acquire_interval(RENEW)
    .with_lease_renew_interval(RENEW)
    .with_lease_expiration_interval(EXPIRATION)
    .with_lease_verification_enabled_on_restart(true)
    .build()?;
    stop_after(&worker, &log, async {
        worker.start().await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await
    })
    .await?;
    log.verify_orders(&[&initial]);

    source.simple_partition_split().await?;
    let children = observed_keys(&source, 2).await?;
    let offline = wave(&children, "offline", 10);
    insert(&source.client_with_faults([]).await?, &offline).await?;
    tap.clear();
    log.clear();
    stop_after(&worker, &log, async {
        worker.start().await?;
        wait_for_child_coverage(&leases, &children).await?;
        log.wait_for_orders(&offline).await
    })
    .await?;
    log.verify_orders_allowing_replays(&[&offline], &[&initial]);
    Ok(())
}

/// A split inherits durable progress, not a later Deferred continuation accepted in memory.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn split_inherits_durable_not_pending_progress(
    #[profile(empty)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let parent = observed_keys(&source, 1).await?;
    let initial = wave(&parent, "initial", 10);
    let pending = wave(&parent, "pending", 2);
    insert(source.client(), &initial).await?;
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(POLL)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
        max_interval: Duration::from_secs(300),
    })
    .build()?;
    let (replay, newer) = stop_after(&worker, &log, async {
        worker.start().await?;
        let saved = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await?;
        insert(source.client(), &pending).await?;
        let accepted = wire::wait_for_accepted_orders(&tap, &log, &pending).await?;
        assert!(accepted != saved && wire::positions(&wire::leases(&leases).await?) == saved);
        let split = std::time::Instant::now();
        source.simple_partition_split().await?;
        let keys = observed_keys(&source, 2).await?;
        let newer = wave(&keys, "child", 1);
        let observer = source.client_with_faults([]).await?;
        insert(&observer, &newer).await?;
        wait_for_child_coverage(&leases, &keys).await?;
        let creates = wire::lease_writes(&tap, "CreateItem")?;
        for id in keys.keys() {
            let (_, doc) = creates
                .iter()
                .find(|(r, d)| r.started_at >= split && d["recordId"] == *id)
                .ok_or("missing child creation")?;
            assert!(
                doc["payload"]["continuation_token"] == saved["-FF"],
                "child {id} did not inherit the durable server continuation"
            );
        }
        for (write, doc) in wire::lease_writes(&tap, "ReplaceItem")? {
            if write.started_at >= split && doc["recordId"] == "-FF" {
                assert!(doc["payload"]["continuation_token"] == saved["-FF"]);
            }
        }
        let mut replay = Wave::new();
        for doc in pending.values().flatten() {
            let routed = observer
                .feed_range_from_partition_key(&doc.pk, None)
                .await?;
            replay
                .entry(lease_id(&routed[0]))
                .or_default()
                .push(doc.clone());
        }
        log.wait_for_orders(&replay).await?;
        log.wait_for_orders(&newer).await?;
        Ok((replay, newer))
    })
    .await?;
    log.verify_orders(&[&initial, &pending, &replay, &newer]);
    Ok(())
}

/// A physical merge preserves the two logical leases and independent checkpoints.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn merge_keeps_both_logical_leases(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = observed_keys(&source, 2).await?;
    let initial = wave(&keys, "initial", 2);
    insert(source.client(), &initial).await?;
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;
    let later = stop_after(&worker, &log, async {
        worker.start().await?;
        let saved = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await?;
        let before = wire::leases(&leases).await?;
        source.simple_partition_merge().await?;
        observed_keys(&source, 1).await?;
        let later = wave(&keys, "after", 2);
        insert(&source.client_with_faults([]).await?, &later).await?;
        log.wait_for_orders(&later).await?;
        let after = wire::wait_leases(&leases, "both logical checkpoints to advance", |r| {
            keys.keys().all(|id| {
                r.get(id)
                    .and_then(|l| l.continuation_token.as_ref())
                    .is_some_and(|c| c != &saved[id])
            })
        })
        .await?;
        assert!(before.keys().eq(after.keys()));
        for (id, record) in before {
            assert_eq!(record.feed_range, after[&id].feed_range);
        }
        assert!(!wire::lease_writes(&tap, "CreateItem")?
            .iter()
            .any(|(_, d)| d["recordId"] == "-FF"));
        Ok(later)
    })
    .await?;
    log.verify_orders(&[&initial, &later]);
    Ok(())
}

/// Each round splits every current physical partition and retires all its old leases.
#[spec_test]
#[requires(TopologyControl)]
pub async fn split_every_partition_twice(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let initial = wave(&keys, "initial", 1);
    insert(source.client(), &initial).await?;
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;
    let mut waves = vec![initial];
    stop_after(&worker, &log, async {
        worker.start().await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &waves[0]).await?;
        for (round, count) in [("first", 4), ("second", 8)] {
            source.split().await?;
            let keys = observed_keys(&source, count).await?;
            let items = wave(&keys, round, 1);
            insert(&source.client_with_faults([]).await?, &items).await?;
            wait_for_child_coverage(&leases, &keys).await?;
            wire::wait_for_checkpointed_orders(&leases, &tap, &log, &items).await?;
            waves.push(items);
        }
        Ok(())
    })
    .await?;
    log.verify_orders(&waves.iter().collect::<Vec<_>>());
    Ok(())
}
