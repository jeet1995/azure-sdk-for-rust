// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{
    insert, monitoring::verify_positive, partition_keys, stop_after, until, wave, wire, Deliveries,
    EXPIRATION, POLL, RENEW,
};
use async_trait::async_trait;
use azure_data_cosmos::{
    change_feed::{
        ChangeFeedCheckpointPolicy, ChangeFeedLeaseStore, ChangeFeedProcessor,
        ChangeFeedProcessorMonitor, CreateOutcome, DeleteCondition, LeaseStoreContext,
        LeaseStoreError, LeaseStoreListPage, LeaseStoreOptions, LeaseStoreRecord,
        LeaseStoreRecordKey, ReplaceOutcome,
    },
    options::{ChangeFeedMode, ChangeFeedStartFrom},
};
use cosspec::{spec_test, ExclusiveContainer, HttpTap, SpecResult};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

type Records = BTreeMap<(String, String), LeaseStoreRecord>;

#[derive(Clone)]
struct DiscoveryPage {
    cursor: Option<String>,
    ids: Vec<String>,
    next: Option<String>,
}

#[derive(Default)]
struct State {
    records: Records,
    version: u64,
    creates: Vec<String>,
    discovery: Vec<DiscoveryPage>,
}

impl State {
    fn write(&mut self, key: LeaseStoreRecordKey<'_>, payload: &[u8]) -> String {
        self.version += 1;
        let token = self.version.to_string();
        self.records.insert(
            (key.workload_key.into(), key.id.into()),
            LeaseStoreRecord::new(key.id, token.clone(), payload),
        );
        token
    }
}

#[derive(Default)]
enum Pagination {
    #[default]
    OneRecordPerPage,
    EmptySecondPage,
}

#[derive(Default)]
struct MemoryStore {
    state: Mutex<State>,
    pagination: Pagination,
}

#[async_trait]
impl ChangeFeedLeaseStore for MemoryStore {
    async fn read(
        &self,
        _: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
    ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .records
            .get(&(key.workload_key.into(), key.id.into()))
            .cloned())
    }

    async fn list(
        &self,
        _: &LeaseStoreContext,
        workload: &str,
        cursor: Option<&str>,
        _: Option<u32>,
    ) -> Result<LeaseStoreListPage, LeaseStoreError> {
        let mut state = self.state.lock().unwrap();
        let (records, next) =
            if let Some(last) = cursor.and_then(|value| value.strip_prefix("gap:")) {
                (Vec::new(), Some(format!("after:{last}")))
            } else {
                let last = cursor.and_then(|value| value.strip_prefix("after:"));
                let mut rows = state.records.iter().filter(|((key, id), _)| {
                    key == workload && last.is_none_or(|previous| id.as_str() > previous)
                });
                let first = rows.next().map(|(_, row)| row.clone());
                let next = match (&first, rows.next()) {
                    (Some(row), Some(_))
                        if cursor.is_none()
                            && matches!(self.pagination, Pagination::EmptySecondPage) =>
                    {
                        Some(format!("gap:{}", row.id))
                    }
                    (Some(row), Some(_)) => Some(format!("after:{}", row.id)),
                    _ => None,
                };
                (first.into_iter().collect(), next)
            };
        // The initialization scan runs before the workload marker is committed.
        if state
            .records
            .contains_key(&(workload.into(), ".info".into()))
        {
            state.discovery.push(DiscoveryPage {
                cursor: cursor.map(str::to_owned),
                ids: records.iter().map(|row| row.id.clone()).collect(),
                next: next.clone(),
            });
        }
        Ok(LeaseStoreListPage::new(records, next))
    }

    async fn create(
        &self,
        _: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
        payload: &[u8],
    ) -> Result<CreateOutcome, LeaseStoreError> {
        let mut state = self.state.lock().unwrap();
        state.creates.push(key.id.into());
        if state
            .records
            .contains_key(&(key.workload_key.into(), key.id.into()))
        {
            return Ok(CreateOutcome::AlreadyExists);
        }
        Ok(CreateOutcome::Created(state.write(key, payload)))
    }

    async fn replace(
        &self,
        _: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
        expected: &str,
        payload: &[u8],
    ) -> Result<ReplaceOutcome, LeaseStoreError> {
        let mut state = self.state.lock().unwrap();
        let Some(row) = state.records.get(&(key.workload_key.into(), key.id.into())) else {
            return Ok(ReplaceOutcome::NotFound);
        };
        if row.concurrency_token != expected {
            return Ok(ReplaceOutcome::ConcurrencyMismatch);
        }
        Ok(ReplaceOutcome::Replaced(state.write(key, payload)))
    }

    async fn delete(
        &self,
        _: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
        condition: DeleteCondition<'_>,
    ) -> Result<(), LeaseStoreError> {
        let mut state = self.state.lock().unwrap();
        let id = (key.workload_key.into(), key.id.into());
        if let (Some(row), DeleteCondition::IfMatch(token)) = (state.records.get(&id), condition) {
            if row.concurrency_token != token {
                return Err(LeaseStoreError::permanent("stale token").with_write_not_applied());
            }
        }
        state.records.remove(&id);
        Ok(())
    }
}

impl MemoryStore {
    fn first_discovery_scan(&self) -> Vec<DiscoveryPage> {
        let state = self.state.lock().unwrap();
        let end = state
            .discovery
            .iter()
            .position(|page| page.next.is_none())
            .expect("no terminal page after initialization");
        state.discovery[..=end].to_vec()
    }

    fn snapshot(&self) -> Records {
        self.state.lock().unwrap().records.clone()
    }

    // Inspection belongs to the test, not the provider's storage contract.
    fn leases(&self) -> wire::Leases {
        self.snapshot()
            .into_values()
            .filter(|r| !r.id.starts_with('.'))
            .map(|r| {
                (
                    r.id,
                    serde_json::from_slice(&r.payload).expect("invalid processing lease"),
                )
            })
            .collect()
    }
}

fn verify_cursor_chain(scan: &[DiscoveryPage]) {
    assert!(scan[0].cursor.is_none(), "discovery skipped the first page");
    let mut seen = BTreeSet::new();
    for (index, pair) in scan.windows(2).enumerate() {
        assert!(
            pair[0].next == pair[1].cursor,
            "skipped cursor after page {index}"
        );
        assert!(
            seen.insert(&pair[0].next),
            "repeated cursor on page {index}"
        );
    }
}

/// A new processor reuses custom-store checkpoints instead of reinitializing or starting from Now.
#[spec_test]
pub async fn resumes_without_reinitialization(
    #[profile(super::orders)] source: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let store = Arc::new(MemoryStore::default());
    let initial = wave(&keys, "initial", 10);
    insert(source.client(), &initial).await?;
    let log = Deliveries::default();
    let first = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::custom(store.clone()),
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
    let accepted = stop_after(&first, &log, async {
        first.start().await?;
        let positions = wire::wait_for_accepted_orders(&tap, &log, &initial).await?;
        until("custom checkpoints before restart", || {
            wire::positions(&store.leases()) == positions
        })
        .await?;
        Ok(positions)
    })
    .await?;
    log.verify_orders(&[&initial]);
    assert!(store.snapshot().values().any(|record| record.id == ".info"));
    let saved = wire::positions(&store.leases());
    assert!(
        saved.keys().eq(keys.keys()),
        "incomplete custom checkpoints"
    );
    assert!(saved == accepted, "stop changed custom checkpoints");
    let later = wave(&keys, "later", 10);
    insert(source.client(), &later).await?;
    tap.clear();
    store.state.lock().unwrap().creates.clear();
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::custom(store.clone()),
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
    stop_after(&worker, &log, async {
        worker.start().await?;
        wire::resumed(&tap, &saved).await?;
        log.wait_for_orders(&later).await
    })
    .await?;
    log.verify_orders_allowing_replays(&[&later], &[&initial]);
    assert!(store.state.lock().unwrap().creates.is_empty());
    Ok(())
}

/// Discovery follows every cursor when the custom store returns one record per page.
#[spec_test]
pub async fn discovers_single_record_pages(
    #[profile(super::orders)] source: ExclusiveContainer,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let store = Arc::new(MemoryStore {
        pagination: Pagination::OneRecordPerPage,
        ..Default::default()
    });
    let items = wave(&keys, "discovered", 1);
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::custom(store.clone()),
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
        insert(source.client(), &items).await?;
        log.wait_for_orders(&items).await?;
        let leases = store.leases();
        let scan = store.first_discovery_scan();
        verify_cursor_chain(&scan);
        assert!(scan.iter().all(|page| page.ids.len() == 1));
        for id in keys.keys() {
            assert!(
                scan.iter().any(|page| page.ids.contains(id)),
                "did not list {id}"
            );
            assert_eq!(
                leases[id].owner.as_deref(),
                Some("worker-a"),
                "owner of {id}"
            );
        }
        Ok(())
    })
    .await?;
    log.verify_orders(&[&items]);
    Ok(())
}

/// An empty page with an advancing cursor does not terminate discovery.
#[spec_test]
pub async fn discovers_past_empty_page(
    #[profile(super::orders)] source: ExclusiveContainer,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let store = Arc::new(MemoryStore {
        pagination: Pagination::EmptySecondPage,
        ..Default::default()
    });
    let items = wave(&keys, "discovered", 1);
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::custom(store.clone()),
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
        insert(source.client(), &items).await?;
        log.wait_for_orders(&items).await?;
        let leases = store.leases();
        let scan = store.first_discovery_scan();
        verify_cursor_chain(&scan);
        assert!(scan.len() >= 3, "no discovery page after the gap");
        assert!(scan[1]
            .cursor
            .as_deref()
            .is_some_and(|s| s.starts_with("gap:")));
        assert!(scan[1].ids.is_empty() && scan[1].next.is_some());
        assert!(scan.iter().all(|page| page.ids.len() <= 1));
        for id in keys.keys() {
            assert!(
                scan.iter().any(|page| page.ids.contains(id)),
                "did not list {id}"
            );
            assert_eq!(
                leases[id].owner.as_deref(),
                Some("worker-a"),
                "owner of {id}"
            );
        }
        Ok(())
    })
    .await?;
    log.verify_orders(&[&items]);
    Ok(())
}

/// Estimating lag after offline writes leaves the custom store byte-for-byte unchanged.
#[spec_test]
pub async fn monitoring_is_read_only(
    #[profile(super::orders)] source: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let store = Arc::new(MemoryStore::default());
    let initial = wave(&keys, "initial", 1);
    insert(source.client(), &initial).await?;
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::custom(store.clone()),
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
        let saved = wire::wait_for_accepted_orders(&tap, &log, &initial).await?;
        until("custom checkpoints before monitoring", || {
            wire::positions(&store.leases()) == saved
        })
        .await
    })
    .await?;
    log.verify_orders(&[&initial]);
    let snapshot = store.snapshot();
    insert(source.client(), &wave(&keys, "offline", 2)).await?;
    let monitor = ChangeFeedProcessorMonitor::new(
        source.client().clone(),
        LeaseStoreOptions::custom(store.clone()),
        "billing",
        ChangeFeedMode::LatestVersion,
    )?;
    let lag = tokio::time::timeout(super::WAIT, monitor.estimate_lag()).await??;
    verify_positive(&lag, &keys);
    assert_eq!(lag.partitions().len(), keys.len());
    assert!(
        store.snapshot() == snapshot,
        "lag estimation changed the custom store"
    );
    Ok(())
}
