// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{
    insert, partition_keys, stop_after, until, wave, wire, Deliveries, EXPIRATION, POLL, RENEW,
};
use azure_core::time::OffsetDateTime;
use azure_data_cosmos::{
    change_feed::{ChangeFeedCheckpointPolicy, ChangeFeedProcessor, LeaseStoreOptions},
    options::{ChangeFeedMode, ChangeFeedStartFrom},
};
use cosspec::{spec_test, ExclusiveContainer, HttpTap, SpecResult};
use serde_json::Value;
use std::time::Instant;

/// LatestVersion from Now excludes earlier writes on every range.
#[spec_test]
pub async fn latest_from_now(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    insert(source.client(), &wave(&keys, "A", 10)).await?;
    let later = wave(&keys, "B", 10);
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Now)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;

    stop_after(&worker, &log, async {
        worker.start().await?;
        wire::initial_positions(&leases, &keys).await?;
        insert(source.client(), &later).await?;
        log.wait_for_orders(&later).await?;
        wire::idle(&tap, &keys, Instant::now(), 1).await
    })
    .await?;
    log.verify_orders(&[&later]);
    Ok(())
}

/// AllVersionsAndDeletes from Now excludes earlier writes on every range.
#[spec_test]
pub async fn full_fidelity_from_now(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    insert(source.client(), &wave(&keys, "A", 10)).await?;
    let later = wave(&keys, "B", 10);
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::AllVersionsAndDeletes,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Now)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;

    stop_after(&worker, &log, async {
        worker.start().await?;
        wire::initial_positions(&leases, &keys).await?;
        insert(source.client(), &later).await?;
        log.wait_for_orders(&later).await?;
        wire::idle(&tap, &keys, Instant::now(), 1).await
    })
    .await?;
    log.verify_orders(&[&later]);
    Ok(())
}

/// A UTC starting position excludes set A and includes set B strictly on either side.
#[spec_test]
pub async fn starts_after_utc_boundary(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let earlier = wave(&keys, "A", 10);
    let later = wave(&keys, "B", 10);
    insert(source.client(), &earlier).await?;
    let timestamps = source.query_all::<i64>("SELECT VALUE c._ts FROM c").await?;
    let boundary = timestamps
        .into_iter()
        .max()
        .ok_or("no service timestamps for A")?
        + 1;
    until("UTC clock beyond the service boundary", || {
        OffsetDateTime::now_utc().unix_timestamp() > boundary
    })
    .await?;
    insert(source.client(), &later).await?;
    let documents = source.query_all::<Value>("SELECT * FROM c").await?;
    let timestamp = |id: &str| {
        documents
            .iter()
            .find(|d| d["id"] == id)
            .and_then(|d| d["_ts"].as_i64())
            .ok_or("missing service timestamp")
    };
    for item in earlier.values().flatten() {
        if timestamp(&item.id)? >= boundary {
            return Err(format!("{} not strictly separated from T", item.id).into());
        }
    }
    for item in later.values().flatten() {
        if timestamp(&item.id)? <= boundary {
            return Err(format!("{} not strictly separated from T", item.id).into());
        }
    }
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::PointInTime(
        OffsetDateTime::from_unix_timestamp(boundary)?,
    ))
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;

    stop_after(&worker, &log, async {
        worker.start().await?;
        log.wait_for_orders(&later).await?;
        wire::idle(&tap, &keys, Instant::now(), 1).await
    })
    .await?;
    log.verify_orders(&[&later]);
    Ok(())
}

/// A replacement processor resumes from the durable positions rather than Now.
#[spec_test]
pub async fn saved_checkpoint_precedes_now(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let first = wave(&keys, "initial", 10);
    insert(source.client(), &first).await?;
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
    let checkpointed = stop_after(&worker, &log, async {
        worker.start().await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &first).await
    })
    .await?;
    log.verify_orders(&[&first]);
    let saved = wire::positions(&wire::leases(&leases).await?);
    assert!(saved == checkpointed, "stop changed saved positions");
    let next = wave(&keys, "offline", 10);
    insert(source.client(), &next).await?;
    let log = Deliveries::default();
    tap.clear();
    let resumed = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Now)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .with_lease_acquire_interval(RENEW)
    .with_lease_renew_interval(RENEW)
    .with_lease_expiration_interval(EXPIRATION)
    .build()?;
    stop_after(&resumed, &log, async {
        resumed.start().await?;
        wire::resumed(&tap, &saved).await?;
        log.wait_for_orders(&next).await
    })
    .await?;
    log.verify_orders_allowing_replays(&[&next], &[&first]);
    Ok(())
}
