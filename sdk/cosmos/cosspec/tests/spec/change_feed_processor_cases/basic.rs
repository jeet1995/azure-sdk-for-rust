// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{insert, one_range, partition_keys, stop_after, wave, wire, Deliveries, POLL};
use azure_data_cosmos::{
    change_feed::{ChangeFeedCheckpointPolicy, ChangeFeedProcessor, LeaseStoreOptions},
    options::{ChangeFeedMode, ChangeFeedStartFrom},
};
use cosspec::{spec_test, ExclusiveContainer, HttpTap, SpecResult};
use std::{collections::HashSet, time::Instant};

/// The same worker delivers three waves, returning to idle between them.
#[spec_test]
pub async fn resumes_after_each_idle_period(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let log = Deliveries::default();
    let waves = ["first", "second", "third"].map(|name| wave(&keys, name, 1));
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

    stop_after(&worker, &log, async {
        let start = Instant::now();
        worker.start().await?;
        wire::idle(&tap, &keys, start, 2).await?;
        assert!(log.batches().is_empty(), "callback on an empty source");
        for orders in &waves {
            insert(source.client(), orders).await?;
            log.wait_for_orders(orders).await?;
            wire::idle(&tap, &keys, Instant::now(), 1).await?;
        }
        Ok(())
    })
    .await?;
    log.verify_orders(&waves.each_ref());
    Ok(())
}

/// First deliveries for the same logical key follow acknowledged insertion order.
#[spec_test]
pub async fn preserves_write_order_for_one_key(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let changes = wave(&one_range(&keys), "sequential", 20);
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

    stop_after(&worker, &log, async {
        worker.start().await?;
        for order in changes.values().flatten() {
            source
                .client()
                .create_item(&order.pk, &order.id, order, None)
                .await?;
        }
        log.wait_for_orders(&changes).await
    })
    .await?;
    log.verify_orders(&[&changes]);
    let mut seen = HashSet::new();
    let first: Vec<_> = log
        .batches()
        .into_iter()
        .flat_map(|b| b.items)
        .filter(|item| seen.insert(item.id.clone()))
        .collect();
    assert_eq!(first, changes.into_values().next().unwrap());
    Ok(())
}

/// Beginning includes writes made immediately after start returns, without waiting for a poll.
#[spec_test]
pub async fn delivers_immediate_writes(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let changes = wave(&partition_keys(source.client()).await?, "immediate", 2);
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

    stop_after(&worker, &log, async {
        worker.start().await?;
        insert(source.client(), &changes).await?;
        log.wait_for_orders(&changes).await
    })
    .await?;
    log.verify_orders(&[&changes]);
    Ok(())
}

/// Four large documents on one range span pages; all five arrive intact.
#[spec_test]
pub async fn delivers_large_documents_across_pages(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let mut changes = wave(&keys, "large", 4);
    let first = changes.keys().next().unwrap().clone();
    for (index, docs) in changes.values_mut().enumerate() {
        docs.truncate(match index {
            0 => 4,
            1 => 1,
            _ => 0,
        });
        for (i, doc) in docs.iter_mut().enumerate() {
            doc.padding = format!("{i}").repeat(1_500_000);
        }
    }
    insert(source.client(), &changes).await?;
    tap.clear();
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

    stop_after(&worker, &log, async {
        worker.start().await?;
        log.wait_for_orders(&changes).await
    })
    .await?;
    log.verify_orders(&[&changes]);
    let pages = wire::reads(&tap)?
        .into_iter()
        .filter(|r| r.range == first && !r.ids.is_empty())
        .count();
    assert!(
        pages > 1,
        "four 1.5 MB documents arrived in {pages} nonempty page(s) on {first}"
    );
    Ok(())
}
