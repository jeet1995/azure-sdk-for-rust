// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{insert, partition_keys, stop_after, wave, wire, Deliveries, Wave, POLL};
use azure_data_cosmos::{
    change_feed::{ChangeFeedCheckpointPolicy, ChangeFeedProcessor, LeaseStoreOptions},
    options::{ChangeFeedMode, ChangeFeedStartFrom},
};
use cosspec::{spec_test, ExclusiveContainer, HttpTap, SpecResult};
use std::collections::BTreeMap;

async fn verify_new_checkpoints(
    before: &BTreeMap<String, wire::Leases>,
    leases: &ExclusiveContainer,
    tap: &HttpTap,
    log: &Deliveries,
    items: &Wave,
) -> SpecResult {
    let positions = wire::wait_for_accepted_orders(tap, log, items).await?;
    let workloads = wire::stored(leases).await?;
    assert!(
        workloads
            .iter()
            .any(|(id, records)| !before.contains_key(id) && wire::positions(records) == positions),
        "missing independent checkpoints for {:?}",
        items.keys()
    );
    Ok(())
}

async fn verify_original_checkpoints(
    leases: &ExclusiveContainer,
    before: &BTreeMap<String, wire::Leases>,
) -> SpecResult {
    let after = wire::stored(leases).await?;
    for (id, records) in before {
        assert!(
            after
                .get(id)
                .is_some_and(|r| wire::positions(r) == wire::positions(records)),
            "existing workload checkpoints changed"
        );
    }
    Ok(())
}

/// Inventory starts independently of billing on the same source and lease containers.
#[spec_test]
pub async fn workload_names_isolate_checkpoints(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::sharded_leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let items = wave(&partition_keys(source.client()).await?, "orders", 10);
    insert(source.client(), &items).await?;
    let before = wire::stored(&leases).await?;
    let invoices = Deliveries::default();
    let billing = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        invoices.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;
    tap.clear();
    stop_after(&billing, &invoices, async {
        billing.start().await?;
        verify_new_checkpoints(&before, &leases, &tap, &invoices, &items).await
    })
    .await?;
    invoices.verify_orders(&[&items]);
    verify_original_checkpoints(&leases, &before).await?;

    let saved = wire::stored(&leases).await?;
    let stock = Deliveries::default();
    let inventory = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "inventory",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        stock.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;
    tap.clear();
    stop_after(&inventory, &stock, async {
        inventory.start().await?;
        verify_new_checkpoints(&saved, &leases, &tap, &stock, &items).await
    })
    .await?;
    stock.verify_orders(&[&items]);
    verify_original_checkpoints(&leases, &saved).await
}

/// The same workload name on orders and payments keeps its leases separate.
#[spec_test]
pub async fn distinct_sources_isolate_checkpoints(
    #[profile(super::orders)] orders: ExclusiveContainer,
    #[profile(super::orders)] payments: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let orders_written = wave(&partition_keys(orders.client()).await?, "orders", 10);
    let payments_written = wave(&partition_keys(payments.client()).await?, "payments", 10);
    insert(orders.client(), &orders_written).await?;
    insert(payments.client(), &payments_written).await?;
    let before = wire::stored(&leases).await?;
    let order_log = Deliveries::default();
    let order_worker = ChangeFeedProcessor::builder(
        orders.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        order_log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;
    tap.clear();
    stop_after(&order_worker, &order_log, async {
        order_worker.start().await?;
        verify_new_checkpoints(&before, &leases, &tap, &order_log, &orders_written).await
    })
    .await?;
    order_log.verify_orders(&[&orders_written]);
    verify_original_checkpoints(&leases, &before).await?;

    let saved = wire::stored(&leases).await?;
    let payment_log = Deliveries::default();
    let payment_worker = ChangeFeedProcessor::builder(
        payments.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        payment_log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;
    tap.clear();
    stop_after(&payment_worker, &payment_log, async {
        payment_worker.start().await?;
        verify_new_checkpoints(&saved, &leases, &tap, &payment_log, &payments_written).await
    })
    .await?;
    payment_log.verify_orders(&[&payments_written]);
    verify_original_checkpoints(&leases, &saved).await
}

/// Recreating a source under its old name gives billing a distinct set of leases.
#[spec_test]
pub async fn recreated_source_isolates_checkpoints(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let original = source
        .client()
        .read(None)
        .await?
        .into_model()?
        .system_properties
        .resource_id
        .ok_or("missing original RID")?;
    let initial = wave(&partition_keys(source.client()).await?, "before", 10);
    insert(source.client(), &initial).await?;
    let before = wire::stored(&leases).await?;
    let first_log = Deliveries::default();
    let first = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        first_log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;
    tap.clear();
    stop_after(&first, &first_log, async {
        first.start().await?;
        verify_new_checkpoints(&before, &leases, &tap, &first_log, &initial).await
    })
    .await?;
    first_log.verify_orders(&[&initial]);
    verify_original_checkpoints(&leases, &before).await?;

    let recreated = source.recreate_empty().await?;
    let new_id = recreated
        .read(None)
        .await?
        .into_model()?
        .system_properties
        .resource_id
        .ok_or("missing new RID")?;
    assert_ne!(new_id, original);
    let later = wave(&partition_keys(&recreated).await?, "after", 10);
    insert(&recreated, &later).await?;
    let saved = wire::stored(&leases).await?;
    let log = Deliveries::default();
    let replacement = ChangeFeedProcessor::builder(
        recreated,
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
    tap.clear();
    stop_after(&replacement, &log, async {
        replacement.start().await?;
        verify_new_checkpoints(&saved, &leases, &tap, &log, &later).await
    })
    .await?;
    log.verify_orders(&[&later]);
    verify_original_checkpoints(&leases, &saved).await
}
