// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Read-only workload monitor (`DriverProcessorMonitor`) for inspecting lease
//! ownership/freshness (`leases()`, zero source container HTTP requests) and
//! estimating per-partition `u64` GLSN lag (`estimate_lag()`).
//!
//! Implements Spec 0034: Change feed processor.
//!
//! # Layout
//!
//! 1. Monitor snapshot types (`DriverLeaseState`, `DriverPartitionLag`, `DriverLagEstimate`)
//! 2. `DriverProcessorMonitor` (`leases()` and `estimate_lag()`)
//! 3. Coverage inspection & `u64` GLSN lag calculation helpers

use crate::{
    change_feed::processor::{
        bootstrap::{union_covers_full_keyspace, BootstrapTopologySource},
        config::find_cosmos_error_in_chain,
        lease_store::{ChangeFeedLeaseStore, LeaseStoreError},
        records::{
            parse_coordination_record, parse_rfc3339_utc, validate_workload_name,
            ChangeFeedProcessorMode, CoordinationRecord, LeaseDocument, WorkloadIdentity,
            INFO_RECORD_ID,
        },
        retry::{execute_lease_store_read, execute_source_read, LEASE_OPERATION_TIMEOUT},
        source::{is_topology_change_error, ChangeFeedSource},
    },
    clock::Clock,
    driver::CosmosDriver,
    error::{CosmosError, CosmosStatus},
    models::{
        ChangeFeedStartFrom, ContainerReference, FeedRange, MaxItemCountHint, SessionToken,
        SessionTokenSegment,
    },
    timeout::with_timeout,
};
use azure_core::{fmt::SafeDebug, http::StatusCode};
use futures::stream::{self, StreamExt, TryStreamExt};
use std::{fmt, num::NonZeroU32, sync::Arc};
use time::OffsetDateTime;

// =============================================================================
// 1. Monitor Snapshot Types
// =============================================================================

/// Bounded concurrency for per-lease `max_item_count = 1` lag estimation reads.
const LAG_ESTIMATION_CONCURRENCY: usize = 8;

/// Maximum consecutive empty `200 OK` pages re-polled per lease before returning
/// sentinel lag `1` (never prematurely reporting `0`).
const MAX_EMPTY_200_PAGES: usize = 5;

/// Zero-source-RU per-lease ownership and freshness snapshot.
#[derive(SafeDebug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DriverLeaseState {
    /// Canonical lease token (`<min>-<max>`).
    pub lease_token: String,
    /// Worker name currently owning this lease, if any.
    pub owner: Option<String>,
    /// Informational UTC timestamp of the last lease heartbeat, if any.
    pub last_heartbeat_at: Option<OffsetDateTime>,
    /// Informational UTC timestamp of the last persisted checkpoint, if any.
    pub processed_at: Option<OffsetDateTime>,
    /// Whether this lease carries a persisted continuation token.
    pub has_checkpoint: bool,
}

/// Per-partition lag estimate pairing lease state with estimated pending items.
#[derive(SafeDebug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DriverPartitionLag {
    /// Ownership and freshness snapshot for this lease.
    pub lease: DriverLeaseState,
    /// Estimated number of pending items for this partition (`0` when caught up).
    pub estimated_lag: u64,
}

/// Whole-workload lag snapshot returned by [`DriverProcessorMonitor::estimate_lag()`].
#[derive(SafeDebug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DriverLagEstimate {
    /// Saturating aggregate estimated lag across all partitions.
    pub total_estimated_lag: u64,
    /// Per-partition lag entries sorted ascending by `lease_token`.
    pub partitions: Vec<DriverPartitionLag>,
}

// =============================================================================
// 2. DriverProcessorMonitor
// =============================================================================

/// Read-only driver monitor executing only `validate`, `read`, and `list` on
/// the lease store so monitoring and autoscaler pods work with read-only RBAC.
#[derive(Clone)]
pub struct DriverProcessorMonitor {
    monitored_container: ContainerReference,
    workload_name: String,
    feed_mode: ChangeFeedProcessorMode,
    store: Arc<dyn ChangeFeedLeaseStore>,
    topology: Arc<dyn BootstrapTopologySource>,
    source: Arc<dyn ChangeFeedSource>,
    clock: Clock,
}

impl fmt::Debug for DriverProcessorMonitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriverProcessorMonitor")
            .field("feed_mode", &self.feed_mode)
            .finish_non_exhaustive()
    }
}

impl DriverProcessorMonitor {
    /// Constructs a validated read-only monitor wired to a [`CosmosDriver`] and
    /// a [`ChangeFeedSource`] wrapper.
    pub fn for_cosmos_driver_with_source(
        monitored_container: ContainerReference,
        workload_name: impl Into<String>,
        feed_mode: ChangeFeedProcessorMode,
        store: Arc<dyn ChangeFeedLeaseStore>,
        driver: Arc<CosmosDriver>,
        source: Arc<dyn ChangeFeedSource>,
    ) -> crate::error::Result<Self> {
        let topology: Arc<dyn BootstrapTopologySource> = driver as _;
        Self::new(
            monitored_container,
            workload_name,
            feed_mode,
            store,
            topology,
            source,
            Clock::default(),
        )
    }

    /// Constructs a monitor with injectable topology, source, and clock seams.
    pub(crate) fn new(
        monitored_container: ContainerReference,
        workload_name: impl Into<String>,
        feed_mode: ChangeFeedProcessorMode,
        store: Arc<dyn ChangeFeedLeaseStore>,
        topology: Arc<dyn BootstrapTopologySource>,
        source: Arc<dyn ChangeFeedSource>,
        clock: Clock,
    ) -> crate::error::Result<Self> {
        let workload_name = workload_name.into();
        validate_workload_name(&workload_name)?;
        Ok(Self {
            monitored_container,
            workload_name,
            feed_mode,
            store,
            topology,
            source,
            clock,
        })
    }

    /// Lists all leases for this workload using **zero source-container HTTP
    /// requests** (`0` source RUs).
    ///
    /// Returns an empty `Vec` if the workload has not been initialized yet.
    /// Logs a `WARN` if range coverage gaps or unexpected overlaps exist.
    pub async fn leases(&self) -> crate::error::Result<Vec<DriverLeaseState>> {
        let (_, leases) = self.read_validated_leases().await?;
        let mut states: Vec<DriverLeaseState> = leases
            .iter()
            .map(lease_document_to_state)
            .collect::<crate::error::Result<_>>()?;
        states.sort_by(|a, b| a.lease_token.cmp(&b.lease_token));
        Ok(states)
    }

    /// Estimates per-partition and saturating aggregate lag across the workload.
    ///
    /// Returns `0` / empty partitions if the workload is not initialized yet.
    pub async fn estimate_lag(&self) -> crate::error::Result<DriverLagEstimate> {
        let (initialized, leases) = self.read_validated_leases().await?;
        if !initialized || leases.is_empty() {
            return Ok(DriverLagEstimate {
                total_estimated_lag: 0,
                partitions: Vec::new(),
            });
        }

        let mut partitions: Vec<DriverPartitionLag> = stream::iter(leases)
            .map(|doc| async move {
                let state = lease_document_to_state(&doc)?;
                let lag = self.estimate_single_lease_lag(&doc).await?;
                Ok::<DriverPartitionLag, CosmosError>(DriverPartitionLag {
                    lease: state,
                    estimated_lag: lag,
                })
            })
            .buffer_unordered(LAG_ESTIMATION_CONCURRENCY)
            .try_collect()
            .await?;

        partitions.sort_by(|a, b| a.lease.lease_token.cmp(&b.lease.lease_token));
        let total_estimated_lag = partitions
            .iter()
            .fold(0u64, |acc, part| acc.saturating_add(part.estimated_lag));

        Ok(DriverLagEstimate {
            total_estimated_lag,
            partitions,
        })
    }

    /// Runs read-only `validate`, resolves cached workload identity (0 source
    /// container HTTP requests), checks `.info`, and pages all leases.
    async fn read_validated_leases(&self) -> crate::error::Result<(bool, Vec<LeaseDocument>)> {
        execute_lease_store_read("monitor_validate", &self.clock, None, |ctx| {
            let store = Arc::clone(&self.store);
            async move { store.validate(&ctx).await }
        })
        .await
        .map_err(|err| map_monitor_store_error("validate", err))?;

        let account_id = self.topology.resolve_account_id().await?;
        let identity = WorkloadIdentity {
            workload_name: self.workload_name.clone(),
            account_id,
            feed_database_rid: self.monitored_container.database_rid().to_owned(),
            feed_container_rid: self.monitored_container.rid().to_owned(),
        };
        let workload_key = identity.workload_key();

        let info_record = execute_lease_store_read("monitor_read_info", &self.clock, None, |ctx| {
            let store = Arc::clone(&self.store);
            let workload_key = workload_key.clone();
            async move { store.read(&ctx, &workload_key, INFO_RECORD_ID).await }
        })
        .await
        .map_err(|err| map_monitor_store_error("read_info", err))?;

        let Some(info_raw) = info_record else {
            return Ok((false, Vec::new()));
        };
        match parse_coordination_record(&info_raw, &identity, self.feed_mode)? {
            CoordinationRecord::Info(_) => {}
            other => {
                return Err(CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::BadRequest))
                    .with_message(format!(
                        "expected '.info' record to have info record_type, found {other:?}"
                    ))
                    .build());
            }
        }

        let mut leases = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            let page_cont = continuation.clone();
            let page = execute_lease_store_read("monitor_list", &self.clock, None, |ctx| {
                let store = Arc::clone(&self.store);
                let workload_key = workload_key.clone();
                let page_cont = page_cont.clone();
                async move {
                    store
                        .list(&ctx, &workload_key, page_cont.as_deref(), None)
                        .await
                }
            })
            .await
            .map_err(|err| map_monitor_store_error("list", err))?;

            for record in page.records {
                if let CoordinationRecord::Lease(doc) =
                    parse_coordination_record(&record, &identity, self.feed_mode)?
                {
                    leases.push(doc);
                }
            }

            match page.continuation {
                Some(next) if !next.is_empty() => continuation = Some(next),
                _ => break,
            }
        }

        warn_on_coverage_anomalies(&self.workload_name, self.monitored_container.rid(), &leases);
        Ok((true, leases))
    }

    async fn estimate_single_lease_lag(&self, doc: &LeaseDocument) -> crate::error::Result<u64> {
        let Some(initial_continuation) = doc.continuation_token.clone() else {
            // Lease without a checkpoint reports sentinel lag 1 so autoscalers
            // wake up until a baseline checkpoint exists (matching .NET #5847).
            return Ok(1);
        };

        let fut = self.estimate_single_lease_lag_inner(doc, initial_continuation);
        with_timeout(LEASE_OPERATION_TIMEOUT, fut, self.clock.clone())
            .await
            .map_err(|_| {
                CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
                    .with_message(format!(
                        "lag estimation for lease '{}' timed out after {:?}",
                        doc.id, LEASE_OPERATION_TIMEOUT
                    ))
                    .build()
            })?
    }

    async fn estimate_single_lease_lag_inner(
        &self,
        doc: &LeaseDocument,
        initial_continuation: String,
    ) -> crate::error::Result<u64> {
        self.estimate_range_lag(&doc.feed_range, initial_continuation, true)
            .await
    }

    async fn estimate_range_lag(
        &self,
        feed_range: &FeedRange,
        mut current_continuation: String,
        allow_topology_retry: bool,
    ) -> crate::error::Result<u64> {
        let max_one = MaxItemCountHint::Limit(NonZeroU32::new(1).expect("1 is non-zero"));
        let mut topology_retried = !allow_topology_retry;
        let mut empty_pages = 0usize;

        loop {
            let poll_res = execute_source_read(&self.clock, None, || {
                let source = Arc::clone(&self.source);
                let container = self.monitored_container.clone();
                let feed_range = feed_range.clone();
                let cont = current_continuation.clone();
                let mode = self.feed_mode;
                async move {
                    source
                        .poll_range(
                            &container,
                            &feed_range,
                            mode,
                            &ChangeFeedStartFrom::Now,
                            Some(cont.as_str()),
                            max_one,
                        )
                        .await
                }
            })
            .await;

            match poll_res {
                Ok(page) => {
                    if page.status == StatusCode::NotModified {
                        return Ok(0);
                    }
                    if page.items.is_empty() {
                        // Empty 200 OK: advance continuation and re-poll up to
                        // `MAX_EMPTY_200_PAGES`, never prematurely reporting 0.
                        empty_pages += 1;
                        if empty_pages > MAX_EMPTY_200_PAGES {
                            return Ok(1);
                        }
                        match page.continuation_token {
                            Some(next) if next != current_continuation => {
                                current_continuation = next;
                                continue;
                            }
                            _ => return Ok(1),
                        }
                    }

                    let latest_glsn = page
                        .session_token
                        .as_ref()
                        .and_then(extract_session_global_lsn);
                    let first_item_glsn = parse_item_lsn(&page.items[0]);
                    return Ok(compute_glsn_lag(latest_glsn, first_item_glsn));
                }
                Err(err) if is_topology_change_error(&err) => {
                    // Decoupled from `empty_pages`: 410 refresh-once does not
                    // consume an empty-200 page slot.
                    if topology_retried {
                        return Ok(1);
                    }
                    topology_retried = true;
                    // Force-refresh overlapping partition ranges once before retrying
                    // (matching .NET #4285, E-MON-03). If the parent range split into
                    // multiple children externally, estimate and sum each child range.
                    let Ok(children) = self
                        .source
                        .resolve_overlapping_online_ranges(
                            &self.monitored_container,
                            feed_range,
                            true,
                        )
                        .await
                    else {
                        return Ok(1);
                    };

                    if children.len() == 1 && children[0] == *feed_range {
                        continue;
                    }

                    let mut total_lag = 0u64;
                    for child in children {
                        let child_cont = self
                            .source
                            .scope_continuation_for_child(
                                Some(current_continuation.as_str()),
                                &child,
                            )
                            .unwrap_or_else(|| current_continuation.clone());
                        let child_lag =
                            Box::pin(self.estimate_range_lag(&child, child_cont, false)).await?;
                        total_lag = total_lag.saturating_add(child_lag);
                    }
                    return Ok(total_lag);
                }
                Err(err) => return Err(err),
            }
        }
    }
}

// =============================================================================
// 3. Coverage Inspection & u64 GLSN Lag Helpers
// =============================================================================

fn lease_document_to_state(doc: &LeaseDocument) -> crate::error::Result<DriverLeaseState> {
    let last_heartbeat_at = doc
        .last_heartbeat_at
        .as_deref()
        .map(parse_rfc3339_utc)
        .transpose()?;
    let processed_at = doc
        .processed_at
        .as_deref()
        .map(parse_rfc3339_utc)
        .transpose()?;
    Ok(DriverLeaseState {
        lease_token: doc.id.clone(),
        owner: doc.owner.clone(),
        last_heartbeat_at,
        processed_at,
        has_checkpoint: doc.continuation_token.is_some(),
    })
}

fn warn_on_coverage_anomalies(workload_name: &str, container_rid: &str, leases: &[LeaseDocument]) {
    let ranges: Vec<_> = leases.iter().map(|l| l.feed_range.clone()).collect();
    if !union_covers_full_keyspace(&ranges) {
        tracing::warn!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.monitor_coverage_anomaly",
            workload_name,
            container_rid,
            lease_count = leases.len(),
            kind = "coverage_gap",
            "change feed processor leases do not cover the full [\"\", \"FF\") keyspace"
        );
    }

    let mut sorted: Vec<&LeaseDocument> = leases.iter().collect();
    sorted.sort_by(|a, b| {
        a.feed_range
            .min_inclusive()
            .cmp(b.feed_range.min_inclusive())
            .then_with(|| {
                b.feed_range
                    .max_exclusive()
                    .cmp(a.feed_range.max_exclusive())
            })
    });
    for pair in sorted.windows(2) {
        if pair[0].feed_range.overlaps(&pair[1].feed_range) {
            tracing::warn!(
                target: "azure_data_cosmos::change_feed",
                event = "cfp.monitor_coverage_anomaly",
                workload_name,
                container_rid,
                lease_a = %pair[0].id,
                lease_b = %pair[1].id,
                kind = "overlap",
                "change feed processor detected overlapping leases during monitor inspection"
            );
            break;
        }
    }
}

/// Extracts the `u64` global LSN (V1 or V2) from `x-ms-session-token` via the
/// driver's typed [`SessionTokenSegment`] parser (never per-region LLSN, never 32-bit).
pub(crate) fn extract_session_global_lsn(token: &SessionToken) -> Option<u64> {
    let mut max_glsn: Option<u64> = None;
    for raw in token.as_str().split(',') {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(segment) = trimmed.parse::<SessionTokenSegment>() {
            let glsn = segment.global_lsn();
            max_glsn = Some(max_glsn.map_or(glsn, |prev| prev.max(glsn)));
        }
    }
    max_glsn
}

/// Extracts the `u64` LSN of the first returned item across `LatestVersion`
/// (flat or enveloped) and `AllVersionsAndDeletes` shapes:
/// `metadata.lsn`, `current._lsn`, or top-level `_lsn`.
pub(crate) fn parse_item_lsn(raw_item: &[u8]) -> Option<u64> {
    let value: serde_json::Value = serde_json::from_slice(raw_item).ok()?;
    extract_u64_field(value.get("metadata").and_then(|m| m.get("lsn")))
        .or_else(|| extract_u64_field(value.get("current").and_then(|c| c.get("_lsn"))))
        .or_else(|| extract_u64_field(value.get("_lsn")))
}

fn extract_u64_field(value: Option<&serde_json::Value>) -> Option<u64> {
    let v = value?;
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
}

/// Computes `(latest_glsn.saturating_sub(first_item_glsn - 1)).max(1)` in `u64`
/// arithmetic, falling back to `1` when either LSN is missing or under LSN skew.
pub(crate) fn compute_glsn_lag(latest_glsn: Option<u64>, first_item_glsn: Option<u64>) -> u64 {
    match (latest_glsn, first_item_glsn) {
        (Some(latest), Some(first)) if first > 0 => {
            latest.saturating_sub(first.saturating_sub(1)).max(1)
        }
        _ => 1,
    }
}

fn map_monitor_store_error(operation: &str, err: LeaseStoreError) -> CosmosError {
    if let Some(cosmos_err) = find_cosmos_error_in_chain(&err) {
        return cosmos_err.clone();
    }
    let status = if err.is_transient() {
        CosmosStatus::new(StatusCode::ServiceUnavailable)
    } else {
        CosmosStatus::new(StatusCode::InternalServerError)
    };
    CosmosError::builder()
        .with_status(status)
        .with_message(format!("change feed monitor '{operation}' failed: {err}"))
        .with_source(err)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        change_feed::processor::{
            lease_store::{
                ConditionalOutcome, CreateOutcome, LeaseStoreContext, LeaseStoreListPage,
                LeaseStoreRecord,
            },
            records::{format_rfc3339_utc, InfoRecord},
            source::ChangeFeedPage,
        },
        diagnostics::DiagnosticsContext,
        error::status_codes,
        models::{
            partition_key_range::PartitionKeyRange, AccountReference, ActivityId,
            ContainerProperties, EffectivePartitionKey, FeedRange, PartitionKeyDefinition,
            SystemProperties,
        },
    };
    use async_trait::async_trait;
    use bytes::Bytes;
    use std::{
        collections::HashMap,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Mutex,
        },
    };

    fn test_container() -> ContainerReference {
        let account =
            AccountReference::with_account_key("https://localhost:8081".parse().unwrap(), "key");
        let props = ContainerProperties {
            id: "items".into(),
            partition_key: PartitionKeyDefinition::from("/id"),
            vector_embedding_policy: None,
            system_properties: SystemProperties::default(),
        };
        ContainerReference::new(account, "db", "db-rid", "items", "coll-rid", &props)
    }

    fn test_identity() -> WorkloadIdentity {
        WorkloadIdentity {
            workload_name: "orders".to_owned(),
            account_id: "acc1".to_owned(),
            feed_database_rid: "db-rid".to_owned(),
            feed_container_rid: "coll-rid".to_owned(),
        }
    }

    fn range(min: &str, max: &str) -> FeedRange {
        FeedRange::new(
            EffectivePartitionKey::try_from(min).unwrap(),
            EffectivePartitionKey::try_from(max).unwrap(),
        )
        .unwrap()
    }

    struct ReadOnlyStore {
        records: Mutex<HashMap<String, (Vec<u8>, String)>>,
    }

    impl ReadOnlyStore {
        fn new() -> Self {
            Self {
                records: Mutex::new(HashMap::new()),
            }
        }

        fn insert(&self, id: &str, rec: &CoordinationRecord) {
            self.records.lock().unwrap().insert(
                id.to_owned(),
                (rec.to_json_bytes().unwrap(), format!("etag-{id}")),
            );
        }
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for ReadOnlyStore {
        async fn validate(&self, _ctx: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
            Ok(())
        }

        async fn read(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            id: &str,
        ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
            Ok(self
                .records
                .lock()
                .unwrap()
                .get(id)
                .map(|(payload, etag)| LeaseStoreRecord {
                    id: id.to_owned(),
                    payload: payload.clone(),
                    concurrency_token: etag.clone(),
                }))
        }

        async fn list(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            _continuation: Option<&str>,
            _limit: Option<u32>,
        ) -> Result<LeaseStoreListPage, LeaseStoreError> {
            let records = self
                .records
                .lock()
                .unwrap()
                .iter()
                .map(|(id, (payload, etag))| LeaseStoreRecord {
                    id: id.clone(),
                    payload: payload.clone(),
                    concurrency_token: etag.clone(),
                })
                .collect();
            Ok(LeaseStoreListPage {
                records,
                continuation: None,
            })
        }

        async fn create(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            _id: &str,
            _payload: &[u8],
        ) -> Result<CreateOutcome, LeaseStoreError> {
            panic!("monitor must never call create()");
        }

        async fn replace(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            _id: &str,
            _expected_concurrency_token: &str,
            _payload: &[u8],
        ) -> Result<ConditionalOutcome<String>, LeaseStoreError> {
            panic!("monitor must never call replace()");
        }

        async fn delete(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            _id: &str,
            _expected_concurrency_token: &str,
        ) -> Result<ConditionalOutcome<()>, LeaseStoreError> {
            panic!("monitor must never call delete()");
        }
    }

    struct CountingTopology {
        refresh_container_calls: AtomicUsize,
    }

    #[async_trait]
    impl BootstrapTopologySource for CountingTopology {
        async fn refresh_container(
            &self,
            container: &ContainerReference,
        ) -> crate::error::Result<ContainerReference> {
            self.refresh_container_calls.fetch_add(1, Ordering::SeqCst);
            Ok(container.clone())
        }

        async fn resolve_account_id(&self) -> crate::error::Result<String> {
            Ok("acc1".to_owned())
        }

        async fn resolve_partition_key_ranges(
            &self,
            _container: &ContainerReference,
            _force_refresh: bool,
        ) -> crate::error::Result<Vec<PartitionKeyRange>> {
            Ok(vec![PartitionKeyRange::new(
                "0".to_owned(),
                EffectivePartitionKey::MIN,
                EffectivePartitionKey::MAX,
            )])
        }
    }

    type ScriptedPollMap = HashMap<String, Vec<crate::error::Result<ChangeFeedPage>>>;

    struct ScriptedMonitorSource {
        poll_calls: AtomicUsize,
        refresh_calls: AtomicUsize,
        responses: Mutex<ScriptedPollMap>,
        split_children: Mutex<HashMap<String, Vec<FeedRange>>>,
    }

    impl ScriptedMonitorSource {
        fn new() -> Self {
            Self {
                poll_calls: AtomicUsize::new(0),
                refresh_calls: AtomicUsize::new(0),
                responses: Mutex::new(HashMap::new()),
                split_children: Mutex::new(HashMap::new()),
            }
        }

        fn push(&self, lease_id: &str, res: crate::error::Result<ChangeFeedPage>) {
            self.responses
                .lock()
                .unwrap()
                .entry(lease_id.to_owned())
                .or_default()
                .push(res);
        }

        fn set_split_children(&self, parent_id: &str, children: Vec<FeedRange>) {
            self.split_children
                .lock()
                .unwrap()
                .insert(parent_id.to_owned(), children);
        }
    }

    #[async_trait]
    impl ChangeFeedSource for ScriptedMonitorSource {
        async fn poll_range(
            &self,
            _container: &ContainerReference,
            feed_range: &FeedRange,
            _mode: ChangeFeedProcessorMode,
            _start_from: &ChangeFeedStartFrom,
            _continuation: Option<&str>,
            _max_item_count: MaxItemCountHint,
        ) -> crate::error::Result<ChangeFeedPage> {
            self.poll_calls.fetch_add(1, Ordering::SeqCst);
            let lease_id = crate::change_feed::processor::records::canonical_lease_id(feed_range);
            let mut guard = self.responses.lock().unwrap();
            guard
                .get_mut(&lease_id)
                .and_then(|q| (!q.is_empty()).then(|| q.remove(0)))
                .expect("scripted monitor poll response")
        }

        async fn resolve_overlapping_online_ranges(
            &self,
            _container: &ContainerReference,
            feed_range: &FeedRange,
            _force_refresh: bool,
        ) -> crate::error::Result<Vec<FeedRange>> {
            self.refresh_calls.fetch_add(1, Ordering::SeqCst);
            let id = crate::change_feed::processor::records::canonical_lease_id(feed_range);
            if let Some(children) = self.split_children.lock().unwrap().get(&id).cloned() {
                return Ok(children);
            }
            Ok(vec![feed_range.clone()])
        }
    }

    fn page(
        status: StatusCode,
        items: Vec<&[u8]>,
        cont: Option<&str>,
        session: Option<&str>,
    ) -> crate::error::Result<ChangeFeedPage> {
        Ok(ChangeFeedPage {
            status,
            items: items.into_iter().map(Bytes::copy_from_slice).collect(),
            continuation_token: cont.map(str::to_owned),
            diagnostics: Arc::new(DiagnosticsContext::for_testing(ActivityId::new_uuid())),
            session_token: session.map(|s| SessionToken::new(s.to_owned())),
        })
    }

    /// E-MON-01: Uninitialized workload returns [] / 0; initialized returns lease
    /// state using zero source-container requests (never calls poll or refresh).
    #[tokio::test]
    async fn leases_executes_zero_source_requests_and_handles_uninitialized() {
        let clock = Clock::new_test();
        let store = Arc::new(ReadOnlyStore::new());
        let topology = Arc::new(CountingTopology {
            refresh_container_calls: AtomicUsize::new(0),
        });
        let source = Arc::new(ScriptedMonitorSource::new());

        let monitor = DriverProcessorMonitor::new(
            test_container(),
            "orders",
            ChangeFeedProcessorMode::LatestVersion,
            store.clone(),
            topology.clone(),
            source.clone(),
            clock.clone(),
        )
        .unwrap();

        // Uninitialized -> [] and lag 0 with 0 source calls.
        assert!(monitor.leases().await.unwrap().is_empty());
        let empty_lag = monitor.estimate_lag().await.unwrap();
        assert_eq!(empty_lag.total_estimated_lag, 0);
        assert!(empty_lag.partitions.is_empty());
        assert_eq!(source.poll_calls.load(Ordering::SeqCst), 0);
        assert_eq!(topology.refresh_container_calls.load(Ordering::SeqCst), 0);

        // Initialize with 1 owned checkpointed lease + 1 unowned lease without a checkpoint.
        let identity = test_identity();
        store.insert(
            INFO_RECORD_ID,
            &CoordinationRecord::Info(InfoRecord {
                id: INFO_RECORD_ID.to_owned(),
                workload_identity: identity.clone(),
                feed_mode: ChangeFeedProcessorMode::LatestVersion,
            }),
        );
        let ts = format_rfc3339_utc(clock.utc_now());
        store.insert(
            "-80",
            &CoordinationRecord::Lease(LeaseDocument {
                id: "-80".to_owned(),
                workload_identity: identity.clone(),
                feed_mode: ChangeFeedProcessorMode::LatestVersion,
                feed_range: range("", "80"),
                owner: Some("worker-01".to_owned()),
                owner_instance_id: None,
                splitting: false,
                continuation_token: Some("\"42\"".to_owned()),
                last_heartbeat_at: Some(ts.clone()),
                processed_at: Some(ts),
            }),
        );
        store.insert(
            "80-FF",
            &CoordinationRecord::Lease(LeaseDocument {
                id: "80-FF".to_owned(),
                workload_identity: identity,
                feed_mode: ChangeFeedProcessorMode::LatestVersion,
                feed_range: range("80", "FF"),
                owner: None,
                owner_instance_id: None,
                splitting: false,
                continuation_token: None,
                last_heartbeat_at: None,
                processed_at: None,
            }),
        );

        let leases = monitor.leases().await.unwrap();
        assert_eq!(leases.len(), 2);
        assert_eq!(leases[0].lease_token, "-80");
        assert_eq!(leases[0].owner.as_deref(), Some("worker-01"));
        assert!(leases[0].has_checkpoint);
        assert!(leases[0].last_heartbeat_at.is_some());
        assert!(leases[0].processed_at.is_some());
        assert_eq!(leases[1].lease_token, "80-FF");
        assert_eq!(leases[1].owner, None);
        assert!(!leases[1].has_checkpoint);
        assert_eq!(source.poll_calls.load(Ordering::SeqCst), 0);
        assert_eq!(topology.refresh_container_calls.load(Ordering::SeqCst), 0);
    }

    /// E-MON-02 & E-MON-03: null -> 1, 304 -> 0, empty 200 re-poll, u64 GLSN
    /// > u32::MAX (V2 vector session token), AVAD metadata.lsn + skew clamping,
    /// and 410 force-refresh + single retry.
    #[tokio::test]
    async fn estimate_lag_covers_null_304_empty_200_u64_glsn_skew_and_410_retry() {
        let clock = Clock::new_test();
        let store = Arc::new(ReadOnlyStore::new());
        let identity = test_identity();
        store.insert(
            INFO_RECORD_ID,
            &CoordinationRecord::Info(InfoRecord {
                id: INFO_RECORD_ID.to_owned(),
                workload_identity: identity.clone(),
                feed_mode: ChangeFeedProcessorMode::LatestVersion,
            }),
        );

        let lease_specs = [
            ("-40", range("", "40"), None),
            ("40-80", range("40", "80"), Some("\"c1\"")),
            ("80-C0", range("80", "C0"), Some("\"c2\"")),
            ("C0-FF", range("C0", "FF"), Some("\"c3\"")),
        ];
        for (id, r, cont) in lease_specs {
            store.insert(
                id,
                &CoordinationRecord::Lease(LeaseDocument {
                    id: id.to_owned(),
                    workload_identity: identity.clone(),
                    feed_mode: ChangeFeedProcessorMode::LatestVersion,
                    feed_range: r,
                    owner: None,
                    owner_instance_id: None,
                    splitting: false,
                    continuation_token: cont.map(str::to_owned),
                    last_heartbeat_at: None,
                    processed_at: None,
                }),
            );
        }

        let source = Arc::new(ScriptedMonitorSource::new());
        // -40: null continuation -> sentinel 1 (0 polls).
        // 40-80: empty 200 advancing continuation -> 304 -> lag 0.
        source.push("40-80", page(StatusCode::Ok, vec![], Some("\"c1b\""), None));
        source.push(
            "40-80",
            page(StatusCode::NotModified, vec![], Some("\"c1b\""), None),
        );
        // 80-C0: V2 session token with u64 GLSN > u32::MAX (5_000_000_010) and
        // AVAD metadata.lsn = 5_000_000_001 -> lag = 10.
        source.push(
            "80-C0",
            page(
                StatusCode::Ok,
                vec![br#"{"metadata":{"lsn":5000000001},"current":{"id":"a"}}"#],
                Some("\"c2b\""),
                Some("2:1#5000000010#1=5000000008#2=5000000010"),
            ),
        );
        // C0-FF: first poll hits 410/1002 -> refreshes ranges once and retries ->
        // returns item with LSN skew (first_item_glsn 50 > latest_glsn 45) -> clamped to 1!
        source.push(
            "C0-FF",
            Err(CosmosError::builder()
                .with_status(
                    CosmosStatus::new(StatusCode::Gone)
                        .with_sub_status(status_codes::substatus::PARTITION_KEY_RANGE_GONE.value()),
                )
                .with_message("split")
                .build()),
        );
        source.push(
            "C0-FF",
            page(
                StatusCode::Ok,
                vec![br#"{"id":"skewed","_lsn":50}"#],
                Some("\"c3b\""),
                Some("3:45"),
            ),
        );

        let monitor = DriverProcessorMonitor::new(
            test_container(),
            "orders",
            ChangeFeedProcessorMode::LatestVersion,
            store,
            Arc::new(CountingTopology {
                refresh_container_calls: AtomicUsize::new(0),
            }),
            source.clone(),
            clock,
        )
        .unwrap();

        let estimate = monitor.estimate_lag().await.unwrap();
        assert_eq!(source.refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(estimate.partitions.len(), 4);
        assert_eq!(estimate.partitions[0].lease.lease_token, "-40");
        assert_eq!(estimate.partitions[0].estimated_lag, 1);
        assert_eq!(estimate.partitions[1].lease.lease_token, "40-80");
        assert_eq!(estimate.partitions[1].estimated_lag, 0);
        assert_eq!(estimate.partitions[2].lease.lease_token, "80-C0");
        assert_eq!(estimate.partitions[2].estimated_lag, 10);
        assert_eq!(estimate.partitions[3].lease.lease_token, "C0-FF");
        assert_eq!(estimate.partitions[3].estimated_lag, 1);
        assert_eq!(estimate.total_estimated_lag, 12);
    }

    #[test]
    fn parse_item_lsn_supports_metadata_current_and_flat_shapes() {
        assert_eq!(
            parse_item_lsn(br#"{"metadata":{"lsn":5000000001}}"#),
            Some(5_000_000_001)
        );
        assert_eq!(
            parse_item_lsn(br#"{"current":{"id":"1","_lsn":77}}"#),
            Some(77)
        );
        assert_eq!(parse_item_lsn(br#"{"id":"1","_lsn":99}"#), Some(99));
        assert_eq!(parse_item_lsn(br#"{"id":"1","_lsn":"123"}"#), Some(123));
        assert_eq!(parse_item_lsn(br#"{"id":"1"}"#), None);
    }

    #[test]
    fn map_monitor_store_error_preserves_underlying_cosmos_error() {
        let forbidden = CosmosError::builder()
            .with_status(CosmosStatus::new(StatusCode::Forbidden))
            .with_message("rbac denied")
            .build();
        let wrapped = LeaseStoreError::permanent(forbidden).with_write_not_applied();
        let mapped = map_monitor_store_error("list", wrapped);
        assert_eq!(mapped.status().status_code(), StatusCode::Forbidden);
        assert!(mapped.to_string().contains("rbac denied"));
    }

    #[tokio::test]
    async fn estimate_lag_fans_out_and_sums_children_after_external_split() {
        let clock = Clock::new_test();
        let store = Arc::new(ReadOnlyStore::new());
        let identity = test_identity();
        store.insert(
            INFO_RECORD_ID,
            &CoordinationRecord::Info(InfoRecord {
                id: INFO_RECORD_ID.to_owned(),
                workload_identity: identity.clone(),
                feed_mode: ChangeFeedProcessorMode::LatestVersion,
            }),
        );
        store.insert(
            "-FF",
            &CoordinationRecord::Lease(LeaseDocument {
                id: "-FF".to_owned(),
                workload_identity: identity,
                feed_mode: ChangeFeedProcessorMode::LatestVersion,
                feed_range: range("", "FF"),
                owner: None,
                owner_instance_id: None,
                splitting: false,
                continuation_token: Some("\"c0\"".to_owned()),
                last_heartbeat_at: None,
                processed_at: None,
            }),
        );

        let source = Arc::new(ScriptedMonitorSource::new());
        source.set_split_children("-FF", vec![range("", "80"), range("80", "FF")]);

        // Call 1: parent hits 410, both split children return 304 -> exact 0 lag!
        source.push(
            "-FF",
            Err(CosmosError::builder()
                .with_status(
                    CosmosStatus::new(StatusCode::Gone)
                        .with_sub_status(status_codes::substatus::PARTITION_KEY_RANGE_GONE.value()),
                )
                .with_message("split")
                .build()),
        );
        source.push(
            "-80",
            page(StatusCode::NotModified, vec![], Some("\"c0\""), None),
        );
        source.push(
            "80-FF",
            page(StatusCode::NotModified, vec![], Some("\"c0\""), None),
        );

        // Call 2: parent hits 410, child 1 has lag 3 and child 2 has lag 4 -> sum 7!
        source.push(
            "-FF",
            Err(CosmosError::builder()
                .with_status(
                    CosmosStatus::new(StatusCode::Gone)
                        .with_sub_status(status_codes::substatus::PARTITION_KEY_RANGE_GONE.value()),
                )
                .with_message("split")
                .build()),
        );
        source.push(
            "-80",
            page(
                StatusCode::Ok,
                vec![br#"{"id":"a","_lsn":10}"#],
                Some("\"c1\""),
                Some("1:12"),
            ),
        );
        source.push(
            "80-FF",
            page(
                StatusCode::Ok,
                vec![br#"{"id":"b","_lsn":20}"#],
                Some("\"c2\""),
                Some("2:23"),
            ),
        );

        let monitor = DriverProcessorMonitor::new(
            test_container(),
            "orders",
            ChangeFeedProcessorMode::LatestVersion,
            store,
            Arc::new(CountingTopology {
                refresh_container_calls: AtomicUsize::new(0),
            }),
            source.clone(),
            clock,
        )
        .unwrap();

        assert_eq!(monitor.estimate_lag().await.unwrap().total_estimated_lag, 0);
        assert_eq!(monitor.estimate_lag().await.unwrap().total_estimated_lag, 7);
        assert_eq!(source.refresh_calls.load(Ordering::SeqCst), 2);
    }
}
