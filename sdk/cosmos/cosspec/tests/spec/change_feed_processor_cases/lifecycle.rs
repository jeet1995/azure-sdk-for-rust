// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{insert, partition_keys, stop_after, wave, wire, Deliveries, EXPIRATION, POLL, RENEW};
use azure_data_cosmos::{
    change_feed::{ChangeFeedCheckpointPolicy, ChangeFeedProcessor, LeaseStoreOptions},
    options::{ChangeFeedMode, ChangeFeedStartFrom},
};
use cosspec::{spec_test, ExclusiveContainer, HttpTap, SpecResult};

/// A second worker steals each expired lease before resuming from its stored checkpoint.
#[spec_test]
pub async fn next_worker_resumes_after_lease_expiration(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let items = wave(&keys, "first", 10);
    insert(source.client(), &items).await?;
    let log = Deliveries::default();
    let first = ChangeFeedProcessor::builder(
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
    let saved = stop_after(&first, &log, async {
        first.start().await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &items).await
    })
    .await?;
    log.verify_orders(&[&items]);
    let retained = wire::retained_leases(&leases, &saved).await?;
    let offline = wave(&keys, "offline", 10);
    insert(source.client(), &offline).await?;
    let log = Deliveries::default();
    tap.clear();
    let second = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-b",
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
    stop_after(&second, &log, async {
        second.start().await?;
        wire::wait_leases(&leases, "worker-b acquisition", |r| {
            keys.keys()
                .all(|id| r.get(id).and_then(|l| l.owner.as_deref()) == Some("worker-b"))
        })
        .await?;
        wire::resumed_after_expiration(&tap, &saved, &retained, EXPIRATION, "worker-b").await?;
        log.wait_for_orders(&offline).await
    })
    .await?;
    log.verify_orders_allowing_replays(&[&offline], &[&items]);
    Ok(())
}
