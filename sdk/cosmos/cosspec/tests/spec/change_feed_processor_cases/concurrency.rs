// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{
    insert, one_range, page_size, partition_keys, stop_after, until, wave, wire, Deliveries,
    EXPIRATION, POLL, RENEW, WAIT,
};
use azure_data_cosmos::{
    change_feed::{ChangeFeedCheckpointPolicy, ChangeFeedProcessor, LeaseStoreOptions},
    options::{ChangeFeedMode, ChangeFeedStartFrom},
};
use cosspec::{spec_test, ExclusiveContainer, HttpTap, SpecResult};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Instant,
};

/// While one callback spans a renewal, competing pages wait and its checkpoint stays put.
#[spec_test]
pub async fn serializes_callbacks_across_ranges(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let initial = wave(&keys, "initial", 1);
    insert(source.client(), &initial).await?;
    let items = wave(&keys, "ready", 25);
    let log = Deliveries::default();
    let gate = log.gate.clone();
    let peak = Arc::new(AtomicUsize::new(0));
    let high = peak.clone();
    let active = Arc::new(AtomicUsize::new(0));
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.record(move |_, changes| {
            let ready = changes
                .iter()
                .filter_map(|c| c.current())
                .any(|order| order.id.starts_with("ready-"));
            let active = active.clone();
            high.fetch_max(active.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            let gate = gate.clone();
            async move {
                if ready {
                    gate.wait().await;
                }
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            }
        }),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_max_item_count(page_size(10))
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .with_lease_renew_interval(RENEW)
    .build()?;
    let later = stop_after(&worker, &log, async {
        worker.start().await?;
        let saved = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await?;
        insert(source.client(), &items).await?;
        let held = || {
            log.batches()
                .into_iter()
                .find(|b| b.items.iter().any(|o| o.id.starts_with("ready-")))
        };
        until("first blocked invocation", || held().is_some()).await?;
        let first = held().expect("blocked callback not recorded");
        let range = &first.range;
        wire::wait_reads(&tap, "queued changes on other ranges", |r| {
            keys.keys().all(|id| {
                r.iter().any(|p| {
                    &p.range == id && p.ids.iter().any(|order| order.starts_with("ready-"))
                })
            })
        })
        .await?;
        let before = wire::leases(&leases).await?;
        assert_eq!(before[range].owner.as_deref(), Some("worker-a"));
        assert!(
            before[range].continuation_token.as_ref() == Some(&saved[range]),
            "blocked callback already checkpointed on {range}"
        );
        let renewed = wire::wait_leases(&leases, "renewal during competing callbacks", |r| {
            r.get(range)
                .is_some_and(|lease| lease.last_heartbeat_at > before[range].last_heartbeat_at)
        })
        .await?;
        assert_eq!(renewed[range].owner.as_deref(), Some("worker-a"));
        assert!(
            renewed[range].continuation_token.as_ref() == Some(&saved[range]),
            "checkpoint advanced during blocked callback on {range}"
        );
        let opened = Instant::now();
        log.gate.release();
        log.wait_for_orders(&items).await?;
        let later = wave(&[(range.clone(), keys[range].clone())].into(), "later", 1);
        insert(source.client(), &later).await?;
        log.wait_for_orders(&later).await?;
        let reads = wire::reads(&tap)?;
        assert!(
            !reads
                .iter()
                .any(|r| &r.range == range && r.start >= first.entered && r.start < opened),
            "read ahead on {range}"
        );
        assert!(
            reads
                .iter()
                .any(|r| &r.range == range && r.start >= opened && !r.ids.is_empty()),
            "no further page on {range}"
        );
        Ok(later)
    })
    .await?;
    assert_eq!(peak.load(Ordering::SeqCst), 1);
    log.verify_orders(&[&initial, &items, &later]);
    Ok(())
}

/// A blocked callback prevents read-ahead on its range, but reads resume after release.
#[spec_test]
pub async fn blocked_callback_prevents_read_ahead(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let target = one_range(&keys);
    let items = wave(&target, "held", 30);
    insert(source.client(), &items).await?;
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.block_orders_with_prefix("held"),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .with_max_item_count(page_size(10))
    .build()?;
    stop_after(&worker, &log, async {
        worker.start().await?;
        until("blocked first page", || !log.batches().is_empty()).await?;
        let first = log.batches().remove(0);
        let mut others = keys.clone();
        others.remove(&first.range);
        wire::idle(&tap, &others, first.entered, 1).await?;
        let opened = Instant::now();
        log.gate.release();
        log.wait_for_orders(&items).await?;
        let reads = wire::reads(&tap)?;
        assert!(!reads
            .iter()
            .any(|r| r.range == first.range && r.start >= first.entered && r.start < opened));
        assert!(reads
            .iter()
            .any(|r| r.range == first.range && r.start >= opened && !r.ids.is_empty()));
        Ok(())
    })
    .await?;
    log.verify_orders(&[&items]);
    Ok(())
}

/// Stop cancels a blocked callback and the unfinished orders return on restart.
#[spec_test]
pub async fn stop_cancels_blocked_callback(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let initial = wave(&keys, "initial", 1);
    insert(source.client(), &initial).await?;
    let pending = wave(&one_range(&keys), "held", 1);
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.block_orders_with_prefix("held"),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .with_lease_acquire_interval(RENEW)
    .with_lease_renew_interval(RENEW)
    .with_lease_expiration_interval(EXPIRATION)
    .build()?;

    stop_after(&worker, &log, async {
        worker.start().await?;
        let saved = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await?;
        insert(source.client(), &pending).await?;
        until("unfinished held order callback", || {
            log.batches().iter().any(|b| {
                b.succeeded.is_none()
                    && pending
                        .get(&b.range)
                        .is_some_and(|orders| b.items.contains(&orders[0]))
            })
        })
        .await?;
        let shutdown = Instant::now();
        tokio::time::timeout(WAIT, worker.stop()).await??;
        let stopped = log.batches();
        assert!(stopped.iter().all(|b| b.entered < shutdown));
        log.verify_orders_allowing_replays(&[&initial], &[&pending]);
        for batch in &stopped {
            if batch.items.iter().any(|order| order.id.starts_with("held")) {
                assert!(batch.succeeded.is_none(), "blocked callback completed");
            }
        }
        assert!(
            wire::positions(&wire::leases(&leases).await?) == saved,
            "stop advanced beyond unfinished work"
        );
        log.gate.release();
        log.clear();
        tap.clear();
        worker.start().await?;
        wire::resumed(&tap, &saved).await?;
        log.wait_for_orders(&pending).await
    })
    .await?;
    log.verify_orders_allowing_replays(&[&pending], &[&initial]);
    Ok(())
}

/// Three runs on the same processor resume each prior checkpoint independently.
#[spec_test]
pub async fn reuses_worker_for_three_runs(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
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
    .build()?;
    let mut previous = None;
    let waves = ["first", "second", "third"].map(|name| wave(&keys, name, 2));
    let mut prior = Vec::new();
    for items in &waves {
        tap.clear();
        log.clear();
        let saved = stop_after(&worker, &log, async {
            worker.start().await?;
            if let Some(ref saved) = previous {
                wire::resumed(&tap, saved).await?;
            }
            insert(source.client(), items).await?;
            wire::wait_for_checkpointed_orders(&leases, &tap, &log, items).await
        })
        .await?;
        log.verify_orders_allowing_replays(&[items], &prior);
        prior.push(items);
        previous = Some(saved);
    }
    Ok(())
}
