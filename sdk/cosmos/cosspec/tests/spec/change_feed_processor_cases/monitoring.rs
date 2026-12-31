// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{
    insert, partition_keys, stop_after, topology::observed_keys, wave, wire, Deliveries, Keys,
    EXPIRATION, POLL, RENEW,
};
use azure_data_cosmos::{
    change_feed::{
        ChangeFeedCheckpointPolicy, ChangeFeedLagEstimate, ChangeFeedProcessor,
        ChangeFeedProcessorMonitor, LeaseStoreOptions,
    },
    options::{ChangeFeedMode, ChangeFeedStartFrom},
};
use cosspec::{spec_test, ExclusiveContainer, HttpTap, SpecResult};
use std::time::Duration;

pub(super) fn verify_positive(estimate: &ChangeFeedLagEstimate, keys: &Keys) {
    for id in keys.keys() {
        let lag = estimate
            .partitions()
            .iter()
            .find(|p| p.lease().lease_token() == id)
            .unwrap_or_else(|| panic!("missing lease {id}"));
        assert!(lag.estimated_lag() > 0, "expected positive lag on {id}");
    }
    assert_eq!(
        estimate.total_estimated_lag(),
        estimate
            .partitions()
            .iter()
            .map(|p| p.estimated_lag())
            .sum::<u64>()
    );
}

/// With no worker history, lag is empty and the monitor neither reads the feed nor writes leases.
#[spec_test]
pub async fn uninitialized_lag_is_empty(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    insert(source.client(), &wave(&keys, "existing", 1)).await?;
    let monitor = ChangeFeedProcessorMonitor::new(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        ChangeFeedMode::LatestVersion,
    )?;
    tap.clear();
    let lag = tokio::time::timeout(super::WAIT, monitor.estimate_lag()).await??;
    assert_eq!(lag.total_estimated_lag(), 0);
    assert!(lag.partitions().is_empty());
    assert!(wire::reads(&tap)?.is_empty());
    assert!(!tap.records().iter().any(|r| matches!(
        r.operation.as_deref(),
        Some("CreateItem" | "ReplaceItem" | "DeleteItem" | "UpsertItem" | "PatchItem")
    )));
    Ok(())
}

/// Offline changes increase lag on each lease until a restarted worker checkpoints them.
#[spec_test]
pub async fn stopped_worker_accumulates_lag(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let initial = wave(&keys, "initial", 10);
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
    .build()?;
    let monitor = ChangeFeedProcessorMonitor::new(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        ChangeFeedMode::LatestVersion,
    )?;
    let saved = stop_after(&worker, &log, async {
        worker.start().await?;
        let saved = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await?;
        let records = wire::leases(&leases).await?;
        let lag = monitor.estimate_lag().await?;
        assert_eq!(lag.total_estimated_lag(), 0);
        for id in records.keys() {
            let entry = lag
                .partitions()
                .iter()
                .find(|p| p.lease().lease_token() == id)
                .ok_or_else(|| format!("missing {id}"))?;
            assert!(entry.lease().has_checkpoint());
            assert_eq!(entry.estimated_lag(), 0);
        }
        Ok(saved)
    })
    .await?;
    log.verify_orders(&[&initial]);
    let offline = wave(&keys, "offline", 10);
    insert(source.client(), &offline).await?;
    let lag = tokio::time::timeout(super::WAIT, monitor.estimate_lag()).await??;
    verify_positive(&lag, &keys);
    tap.clear();
    log.clear();
    stop_after(&worker, &log, async {
        worker.start().await?;
        wire::resumed(&tap, &saved).await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &offline).await?;
        assert_eq!(monitor.estimate_lag().await?.total_estimated_lag(), 0);
        Ok(())
    })
    .await?;
    log.verify_orders_allowing_replays(&[&offline], &[&initial]);
    Ok(())
}

/// Deferred progress contributes to lag until scheduled persistence, not until handler success.
#[spec_test]
pub async fn pending_deferred_progress_counts_as_lag(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let initial = wave(&keys, "initial", 1);
    insert(source.client(), &initial).await?;
    let log = Deliveries::default();
    let pending = wave(&keys, "pending", 2);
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
        max_interval: Duration::from_secs(10),
    })
    .build()?;
    let monitor = ChangeFeedProcessorMonitor::new(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        ChangeFeedMode::LatestVersion,
    )?;
    stop_after(&worker, &log, async {
        worker.start().await?;
        let saved = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await?;
        insert(source.client(), &pending).await?;
        let accepted = wire::wait_for_accepted_orders(&tap, &log, &pending).await?;
        assert!(
            wire::positions(&wire::leases(&leases).await?) == saved,
            "orders already checkpointed before estimate"
        );
        assert!(monitor.estimate_lag().await?.total_estimated_lag() > 0);
        assert!(
            wire::positions(&wire::leases(&leases).await?) == saved,
            "estimate advanced checkpoints"
        );
        wire::wait_leases(&leases, "scheduled persistence", |records| {
            wire::positions(records) == accepted
        })
        .await?;
        assert_eq!(monitor.estimate_lag().await?.total_estimated_lag(), 0);
        Ok(())
    })
    .await?;
    log.verify_orders(&[&initial, &pending]);
    Ok(())
}

/// Lag estimation after a split reads the children without replacing the stored parent.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn monitors_split_without_restart(
    #[profile(empty)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let initial = wave(&observed_keys(&source, 1).await?, "initial", 10);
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
    stop_after(&worker, &log, async {
        worker.start().await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await
    })
    .await?;
    log.verify_orders(&[&initial]);
    let before = wire::leases(&leases).await?;
    source.simple_partition_split().await?;
    let children = observed_keys(&source, 2).await?;
    insert(
        &source.client_with_faults([]).await?,
        &wave(&children, "child", 10),
    )
    .await?;
    tap.clear();
    let monitor = ChangeFeedProcessorMonitor::new(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        ChangeFeedMode::LatestVersion,
    )?;
    let lag = tokio::time::timeout(super::WAIT, monitor.estimate_lag()).await??;
    assert!(lag.total_estimated_lag() > 0);
    assert!(
        wire::leases(&leases).await? == before,
        "monitor changed stored parent"
    );
    assert!(!tap
        .records()
        .iter()
        .any(|r| r.is("CreateItem") || r.is("DeleteItem")));
    Ok(())
}
