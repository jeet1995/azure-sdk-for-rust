// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{insert, partition_keys, stop_after, until, wave, wire, Deliveries, Keys, POLL};
use azure_data_cosmos::{
    change_feed::{ChangeFeedCheckpointPolicy, ChangeFeedProcessor, LeaseStoreOptions},
    models::{ChangeFeedItem, ChangeFeedOperationType as Op},
    options::{ChangeFeedMode, ChangeFeedStartFrom},
};
use cosspec::{spec_test, ExclusiveContainer, HttpTap, SpecResult};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex},
    time::Instant,
};

/// LatestVersion delivers the original create before the update for every key.
#[spec_test]
pub async fn latest_delivers_creates_and_updates(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let originals = wave(&partition_keys(source.client()).await?, "version", 10);
    let mut updates = originals.clone();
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
        insert(source.client(), &originals).await?;
        log.wait_for_orders(&originals).await?;
        for item in updates.values_mut().flatten() {
            item.value = 2;
            source
                .client()
                .replace_item(&item.pk, &item.id, &*item, None)
                .await?;
        }
        log.wait_for_orders(&updates).await
    })
    .await?;
    log.verify_orders(&[&originals, &updates]);
    let received: Vec<_> = log.batches().into_iter().flat_map(|b| b.items).collect();
    for item in updates.values().flatten() {
        let versions: Vec<_> = received
            .iter()
            .filter(|d| d.id == item.id)
            .map(|d| {
                assert_eq!(d.pk, item.pk);
                d.value
            })
            .collect();
        assert_eq!(versions.first(), Some(&1));
        assert!(versions.contains(&2));
    }
    Ok(())
}

/// LatestVersion omits deletes but still delivers later marker orders.
#[spec_test]
pub async fn latest_omits_deletes(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let items = wave(&keys, "delete", 10);
    insert(source.client(), &items).await?;
    let log = Deliveries::default();
    let markers = wave(&keys, "marker", 1);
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
        log.wait_for_orders(&items).await?;
        for item in items.values().flatten() {
            source
                .client()
                .delete_item(&item.pk, &item.id, None)
                .await?;
        }
        insert(source.client(), &markers).await?;
        log.wait_for_orders(&markers).await?;
        wire::idle(&tap, &keys, Instant::now(), 1).await
    })
    .await?;
    assert!(
        log.batches().iter().all(|b| b.deletes == 0),
        "unexpected delete"
    );
    log.verify_orders(&[&items, &markers]);
    Ok(())
}

struct HistoryBatch {
    range: String,
    items: Vec<ChangeFeedItem<Value>>,
    succeeded: bool,
}

#[derive(Clone, Default)]
struct Changes(Arc<Mutex<Vec<HistoryBatch>>>);

impl Changes {
    fn record(
        self,
        range: String,
        items: Vec<ChangeFeedItem<Value>>,
    ) -> impl Future<Output = azure_data_cosmos::Result<()>> {
        let batches = self.0;
        let index = {
            let mut log = batches.lock().unwrap();
            let index = log.len();
            log.push(HistoryBatch {
                range,
                items,
                succeeded: false,
            });
            index
        };
        async move {
            batches.lock().unwrap()[index].succeeded = true;
            Ok(())
        }
    }
}

async fn wait_for_deletes(keys: &Keys, changes: &Changes) -> SpecResult {
    until(
        &format!("full-fidelity deletes on {:?}", keys.keys()),
        || {
            let changes = changes.0.lock().unwrap();
            keys.keys().all(|id| {
                changes.iter().any(|batch| {
                    &batch.range == id
                        && batch.succeeded
                        && batch
                            .items
                            .iter()
                            .any(|item| item.operation_type() == Some(Op::Delete))
                })
            })
        },
    )
    .await
}

/// Full fidelity preserves intermediate versions and the linked delete on every range.
#[spec_test]
pub async fn full_history_preserves_versions_and_deletes(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let mut items = wave(&keys, "history", 1);
    let changes = Changes::default();
    let recorder = changes.clone();
    let worker = ChangeFeedProcessor::<Value>::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::AllVersionsAndDeletes,
        move |ctx, items| recorder.clone().record(ctx.lease_token().to_owned(), items),
    )
    .with_start_from(ChangeFeedStartFrom::Now)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;
    stop_after(&worker, &Deliveries::default(), async {
        worker.start().await?;
        wire::initial_positions(&leases, &keys).await?;
        for item in items.values_mut().flatten() {
            source
                .client()
                .create_item(&item.pk, &item.id, &*item, None)
                .await?;
            for value in [2, 3] {
                item.value = value;
                source
                    .client()
                    .replace_item(&item.pk, &item.id, &*item, None)
                    .await?;
            }
            source
                .client()
                .delete_item(&item.pk, &item.id, None)
                .await?;
        }
        wait_for_deletes(&keys, &changes).await
    })
    .await?;
    let changes = changes.0.lock().unwrap();
    for batch in changes.iter() {
        assert!(!batch.items.is_empty(), "empty callback on {}", batch.range);
        assert!(
            items.contains_key(&batch.range),
            "unexpected range {}",
            batch.range
        );
    }
    for (range, docs) in items {
        let original = &docs[0];
        let mut seen = BTreeMap::new();
        let mut previous = None;
        let mut operations = Vec::new();
        let mut successful = BTreeMap::new();
        for (item, succeeded) in changes
            .iter()
            .filter(|batch| batch.range == range)
            .flat_map(|batch| batch.items.iter().map(|item| (item, batch.succeeded)))
        {
            let meta = item.metadata().expect("missing change metadata");
            let op = item.operation_type().expect("missing operation");
            let lsn = meta.lsn().expect("missing LSN").value();
            let value = if op == Op::Delete {
                assert_eq!(meta.id(), Some(original.id.as_str()));
                assert_eq!(meta.partition_key(), Some(&json!([original.pk])));
                None
            } else {
                let doc = item.current().unwrap();
                assert_eq!(doc["id"], original.id);
                assert_eq!(doc["pk"], original.pk);
                doc["value"].as_u64()
            };
            let version = (op, value, meta.previous_image_lsn().map(|n| n.value()));
            if succeeded {
                successful.insert(lsn, version);
            }
            if let Some(original) = seen.insert(lsn, version) {
                assert_eq!(
                    original, version,
                    "altered redelivery for LSN {lsn} on {range}"
                );
                continue;
            }
            if let Some(prior) = previous {
                assert!(lsn > prior);
                assert_eq!(meta.previous_image_lsn().map(|n| n.value()), Some(prior));
            }
            previous = Some(lsn);
            operations.push((op, value));
        }
        assert_eq!(
            operations,
            [
                (Op::Create, Some(1)),
                (Op::Replace, Some(2)),
                (Op::Replace, Some(3)),
                (Op::Delete, None)
            ]
        );
        assert_eq!(successful, seen, "not all versions succeeded on {range}");
    }
    Ok(())
}

/// A TTL expiration is identified as such and retains the original id and partition key.
#[spec_test]
pub async fn full_history_identifies_ttl_expiration(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    source.enable_item_ttl().await?;
    let items = wave(&keys, "expire", 1);
    let changes = Changes::default();
    let recorder = changes.clone();
    let worker = ChangeFeedProcessor::<Value>::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::AllVersionsAndDeletes,
        move |ctx, items| recorder.clone().record(ctx.lease_token().to_owned(), items),
    )
    .with_start_from(ChangeFeedStartFrom::Now)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;
    stop_after(&worker, &Deliveries::default(), async {
        worker.start().await?;
        wire::initial_positions(&leases, &keys).await?;
        for item in items.values().flatten() {
            source
                .client()
                .create_item(
                    &item.pk,
                    &item.id,
                    json!({"id":item.id,"pk":item.pk,"ttl":5}),
                    None,
                )
                .await?;
        }
        wait_for_deletes(&keys, &changes).await
    })
    .await?;
    let changes = changes.0.lock().unwrap();
    for batch in changes.iter() {
        assert!(!batch.items.is_empty(), "empty callback on {}", batch.range);
        assert!(
            items.contains_key(&batch.range),
            "unexpected range {}",
            batch.range
        );
    }
    for (range, docs) in items {
        let doc = &docs[0];
        let mut created = false;
        for (change, succeeded) in changes
            .iter()
            .filter(|batch| batch.range == range)
            .flat_map(|batch| batch.items.iter().map(|item| (item, batch.succeeded)))
        {
            if change.operation_type() == Some(Op::Create) {
                let current = change.current().expect("missing created order");
                assert_eq!(current["id"], doc.id);
                assert_eq!(current["pk"], doc.pk);
                assert_eq!(current["ttl"], 5);
                created |= succeeded;
                continue;
            }
            assert_eq!(change.operation_type(), Some(Op::Delete));
            let meta = change.metadata().unwrap();
            assert_eq!(meta.time_to_live_expired(), Some(true));
            assert_eq!(meta.id(), Some(doc.id.as_str()));
            assert_eq!(meta.partition_key(), Some(&json!([doc.pk])));
        }
        assert!(created, "no create on {range}");
    }
    Ok(())
}

/// A LatestVersion workload rejects a restart in full-fidelity mode.
#[spec_test]
pub async fn latest_rejects_full_fidelity(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let items = wave(&keys, "mode", 1);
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
        insert(source.client(), &items).await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &items).await
    })
    .await?;
    log.verify_orders(&[&items]);
    let saved = wire::positions(&wire::leases(&leases).await?);

    tap.clear();
    let log = Deliveries::default();
    let next = ChangeFeedProcessor::builder(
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
    stop_after(&next, &log, async {
        let error = next.start().await.expect_err("feed mode change accepted");
        assert!(
            error.to_string().contains("stored change feed mode"),
            "{error}"
        );
        Ok(())
    })
    .await?;
    assert!(log.batches().is_empty());
    assert!(
        saved == wire::positions(&wire::leases(&leases).await?),
        "changed stored positions"
    );
    Ok(())
}

/// A full-fidelity workload rejects a restart in LatestVersion mode.
#[spec_test]
pub async fn full_fidelity_rejects_latest(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let items = wave(&keys, "mode", 1);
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
        insert(source.client(), &items).await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &items).await
    })
    .await?;
    log.verify_orders(&[&items]);
    let saved = wire::positions(&wire::leases(&leases).await?);
    tap.clear();
    let log = Deliveries::default();
    let next = ChangeFeedProcessor::builder(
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
    stop_after(&next, &log, async {
        let error = next.start().await.expect_err("feed mode change accepted");
        assert!(
            error.to_string().contains("stored change feed mode"),
            "{error}"
        );
        Ok(())
    })
    .await?;
    assert!(log.batches().is_empty());
    assert!(
        saved == wire::positions(&wire::leases(&leases).await?),
        "changed stored positions"
    );
    Ok(())
}
