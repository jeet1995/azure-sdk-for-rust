// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Tier 2 — Seeded Deterministic Simulation Testing (DST) for the Change Feed
//! Processor runtime.
//!
//! Drives the **production** [`DriverProcessorRuntime`] (`Bootstrapper`,
//! `SupervisorActor`, `LeaseActor`, `PollQueue`, and `K` bounded pollers) over
//! injectable [`Clock::new_test()`], a simulated partitioned source feed
//! supporting live 2-way/4-way/nested splits and physical merges, and a
//! fault-injecting [`ChangeFeedLeaseStore`].
//!
//! Implements Spec 0035 §4:
//! - Injected fault & event palette (§4.1)
//! - 4 continuous global invariants (§4.2): Coverage Safety, Monotonic Progress
//!   Safety, Single-Owner Safety, and Quiescence Convergence Liveness
//! - Permanent fixed regression corpus + `>= 100` deterministic seeds with
//!   `CFP_SIM_SEED=<seed>` replay (§4.3)
//!
//! # Layout
//!
//! 1. Deterministic PRNG (`SplitMix64`) & minimal failure trace buffer
//! 2. `SimulatedPartitionedSource` (live splits, merges, `304`, empty `200`, multi-page `200`)
//! 3. `FaultInjectingLeaseStore` (`429`, `NotApplied`, committed/uncommitted `Unknown`, `412`, `404`, jitter, panics)
//! 4. Continuous 4-invariant oracle
//! 5. Seeded simulation driver, regression corpus, and 100-seed batch

use crate::{
    change_feed::processor::{
        bootstrap::{union_covers_full_keyspace, BootstrapTopologySource},
        config::{ChangeFeedCheckpointPolicy, ChangeFeedProcessorConfig, ProcessorState},
        lease_store::{
            ChangeFeedLeaseStore, ConditionalOutcome, CreateOutcome, LeaseStoreContext,
            LeaseStoreError, LeaseStoreListPage, LeaseStoreRecord,
        },
        records::{
            parse_coordination_record, ChangeFeedProcessorMode, CoordinationRecord, LeaseDocument,
            WorkloadIdentity, INFO_RECORD_ID,
        },
        source::{ChangeFeedPage, ChangeFeedSource},
        supervisor::DriverProcessorRuntime,
    },
    clock::Clock,
    diagnostics::DiagnosticsContext,
    error::{status_codes, CosmosError, CosmosStatus},
    models::{
        partition_key_range::PartitionKeyRange, AccountReference, ActivityId, ChangeFeedStartFrom,
        ContainerProperties, ContainerReference, EffectivePartitionKey, FeedRange,
        MaxItemCountHint, PartitionKeyDefinition, SystemProperties,
    },
};
use async_trait::async_trait;
use azure_core::http::StatusCode;
use bytes::Bytes;
use futures::{
    future::{self, Either},
    pin_mut,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io,
    num::NonZeroU32,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

// =============================================================================
// 1. Deterministic PRNG & Event Trace
// =============================================================================

/// Pure deterministic 64-bit PRNG (SplitMix64) independent of external RNG crate versions.
#[derive(Clone, Debug)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        debug_assert!(upper > 0);
        (self.next_u64() as usize) % upper
    }

    fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
        (self.next_u64() % denominator) < numerator
    }
}

#[derive(Clone, Default)]
struct SimTrace {
    events: Arc<Mutex<Vec<String>>>,
}

impl SimTrace {
    fn record(&self, msg: impl Into<String>) {
        let mut guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= 120 {
            guard.remove(0);
        }
        guard.push(msg.into());
    }

    fn dump(&self) -> String {
        let guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        guard.join("\n  ")
    }
}

// =============================================================================
// 2. Simulated Partitioned Source Feed (Splits, Merges, Multi-Page, Faults)
// =============================================================================

/// Maps a grid coordinate `0..=256` into canonical [`EffectivePartitionKey`].
/// `0` -> `MIN` (`""`), `256` -> `MAX` (`"FF"`), `1..=254` -> `"{:02X}"`.
fn grid_epk(point: u16) -> EffectivePartitionKey {
    match point {
        0 => EffectivePartitionKey::MIN,
        256 => EffectivePartitionKey::MAX,
        1..=254 => EffectivePartitionKey::try_from(format!("{point:02X}").as_str())
            .expect("valid 2-digit hex EPK"),
        _ => unreachable!("grid point 255 unused to avoid colliding with MAX FF"),
    }
}

fn grid_range(min: u16, max: u16) -> FeedRange {
    FeedRange::new(grid_epk(min), grid_epk(max)).expect("valid non-empty grid range")
}

/// Converts a canonical [`FeedRange`] back into `[min, max)` grid coordinates.
fn range_to_grid(range: &FeedRange) -> (u16, u16) {
    let parse_point = |epk: &EffectivePartitionKey| -> u16 {
        let hex = epk.to_canonical_hex();
        if hex.is_empty() {
            0
        } else if hex == "FF" {
            256
        } else {
            u16::from_str_radix(&hex, 16).expect("grid hex")
        }
    };
    (
        parse_point(range.min_inclusive()),
        parse_point(range.max_exclusive()),
    )
}

#[derive(Clone, Debug)]
struct PhysicalPartition {
    min: u16,
    max: u16,
    generation: u64,
}

#[derive(Clone, Debug)]
struct CommittedItem {
    lsn: u64,
    epk: u16,
}

struct SourceInner {
    rng: SplitMix64,
    faults_enabled: bool,
    next_generation: u64,
    next_lsn: u64,
    partitions: Vec<PhysicalPartition>,
    /// Last physical generation observed per logical lease range (used to fire
    /// `410/1007` once after a physical merge so `LeaseActor` runs merge recovery).
    seen_generation: HashMap<(u16, u16), u64>,
    /// Highest cursor LSN that received `304 NotModified` for each logical lease range
    /// during quiescence (faults disabled), proving the lease caught up to head.
    quiesced_304_lsn: HashMap<(u16, u16), u64>,
    items: Vec<CommittedItem>,
}

struct SimulatedPartitionedSource {
    inner: Mutex<SourceInner>,
    trace: SimTrace,
}

impl SimulatedPartitionedSource {
    fn new(seed: u64, initial_partitions: &[(u16, u16)], trace: SimTrace) -> Self {
        let mut next_generation = 1u64;
        let partitions = initial_partitions
            .iter()
            .map(|&(min, max)| {
                let g = next_generation;
                next_generation += 1;
                PhysicalPartition {
                    min,
                    max,
                    generation: g,
                }
            })
            .collect();

        Self {
            inner: Mutex::new(SourceInner {
                rng: SplitMix64::new(seed ^ 0x50A3_CE01),
                faults_enabled: true,
                next_generation,
                next_lsn: 1,
                partitions,
                seen_generation: HashMap::new(),
                quiesced_304_lsn: HashMap::new(),
                items: Vec::new(),
            }),
            trace,
        }
    }

    fn set_faults_enabled(&self, enabled: bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.faults_enabled = enabled;
        if !enabled {
            guard.quiesced_304_lsn.clear();
        }
    }

    fn every_lease_caught_up_at_304(&self, leases: &[LeaseDocument]) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        leases.iter().all(|lease| {
            let (min, max) = range_to_grid(&lease.feed_range);
            let max_lsn = guard
                .items
                .iter()
                .filter(|item| item.epk >= min && item.epk < max)
                .map(|item| item.lsn)
                .max()
                .unwrap_or(0);
            guard
                .quiesced_304_lsn
                .get(&(min, max))
                .is_some_and(|&observed| observed >= max_lsn)
        })
    }

    /// Appends `count` committed items across random EPKs (`0..254`).
    fn write_items(&self, count: usize, rng: &mut SplitMix64) -> Vec<u64> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut written = Vec::with_capacity(count);
        for _ in 0..count {
            let lsn = guard.next_lsn;
            guard.next_lsn += 1;
            // Pick an EPK strictly inside valid grid points (0..=253).
            let epk = (rng.gen_range(254)) as u16;
            guard.items.push(CommittedItem { lsn, epk });
            written.push(lsn);
        }
        written
    }

    /// Splits a physical partition into `ways` (2 or 4) contiguous children if wide enough.
    fn split_partition(&self, ways: usize, rng: &mut SplitMix64) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let min_width: u16 = if ways == 4 { 32 } else { 16 };
        let candidates: Vec<usize> = guard
            .partitions
            .iter()
            .enumerate()
            .filter(|(_, p)| (p.max - p.min) >= min_width)
            .map(|(i, _)| i)
            .collect();
        if candidates.is_empty() {
            return false;
        }
        let idx = candidates[rng.gen_range(candidates.len())];
        let target = guard.partitions.remove(idx);
        let step = (target.max - target.min) / (ways as u16);
        let mut children = Vec::with_capacity(ways);
        let mut cursor = target.min;
        for w in 0..ways {
            let end = if w + 1 == ways {
                target.max
            } else {
                // Keep split boundary off 255 (unused before MAX 256).
                (cursor + step).min(254)
            };
            let generation = guard.next_generation;
            guard.next_generation += 1;
            children.push(PhysicalPartition {
                min: cursor,
                max: end,
                generation,
            });
            cursor = end;
        }
        self.trace.record(format!(
            "source.split: [{:02X},{:02X}) -> {ways}-way",
            target.min, target.max
        ));
        for (offset, child) in children.into_iter().enumerate() {
            guard.partitions.insert(idx + offset, child);
        }
        true
    }

    /// Physically merges two adjacent partitions into one wider physical partition.
    fn merge_adjacent_partitions(&self, rng: &mut SplitMix64) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.partitions.len() < 2 {
            return false;
        }
        let idx = rng.gen_range(guard.partitions.len() - 1);
        let left = guard.partitions.remove(idx);
        let right = guard.partitions.remove(idx);
        let generation = guard.next_generation;
        guard.next_generation += 1;
        guard.partitions.insert(
            idx,
            PhysicalPartition {
                min: left.min,
                max: right.max,
                generation,
            },
        );
        self.trace.record(format!(
            "source.merge: [{:02X},{:02X}) + [{:02X},{:02X}) -> [{:02X},{:02X})",
            left.min, left.max, right.min, right.max, left.min, right.max
        ));
        true
    }

    fn total_committed_items(&self) -> u64 {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.next_lsn - 1
    }

    fn max_lsn_in_range(&self, min: u16, max: u16) -> u64 {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .items
            .iter()
            .filter(|item| item.epk >= min && item.epk < max)
            .map(|item| item.lsn)
            .max()
            .unwrap_or(0)
    }

    fn active_physical_ranges(&self) -> Vec<(u16, u16)> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.partitions.iter().map(|p| (p.min, p.max)).collect()
    }
}

#[async_trait]
impl BootstrapTopologySource for SimulatedPartitionedSource {
    async fn refresh_container(
        &self,
        container: &ContainerReference,
    ) -> crate::error::Result<ContainerReference> {
        Ok(container.clone())
    }

    async fn resolve_account_id(&self) -> crate::error::Result<String> {
        Ok("dst-account".to_owned())
    }

    async fn resolve_partition_key_ranges(
        &self,
        _container: &ContainerReference,
        _force_refresh: bool,
    ) -> crate::error::Result<Vec<PartitionKeyRange>> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard
            .partitions
            .iter()
            .map(|p| {
                PartitionKeyRange::new(p.generation.to_string(), grid_epk(p.min), grid_epk(p.max))
            })
            .collect())
    }
}

#[async_trait]
impl ChangeFeedSource for SimulatedPartitionedSource {
    async fn poll_range(
        &self,
        _container: &ContainerReference,
        feed_range: &FeedRange,
        _mode: ChangeFeedProcessorMode,
        _start_from: &ChangeFeedStartFrom,
        continuation: Option<&str>,
        max_item_count: MaxItemCountHint,
    ) -> crate::error::Result<ChangeFeedPage> {
        let (min, max) = range_to_grid(feed_range);
        let cursor_lsn: u64 = continuation
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let limit = match max_item_count {
            MaxItemCountHint::Limit(n) => n.get() as usize,
            MaxItemCountHint::ServerDecides => 4,
        };

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        // Inject occasional transient source read errors while faults are active.
        if guard.faults_enabled && guard.rng.chance(1, 16) {
            return Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::ServiceUnavailable))
                .with_message("dst simulated transient source 503")
                .build());
        }

        let overlapping: Vec<PhysicalPartition> = guard
            .partitions
            .iter()
            .filter(|p| p.min < max && p.max > min)
            .cloned()
            .collect();

        // 2+ physical partitions overlap this logical lease -> split 410/1002!
        if overlapping.len() != 1 {
            return Err(CosmosError::builder()
                .with_status(
                    CosmosStatus::new(StatusCode::Gone)
                        .with_sub_status(status_codes::substatus::PARTITION_KEY_RANGE_GONE.value()),
                )
                .with_message("dst simulated 410/1002 split")
                .build());
        }

        let physical = &overlapping[0];
        if let Some(&prev_gen) = guard.seen_generation.get(&(min, max)) {
            if prev_gen != physical.generation {
                guard
                    .seen_generation
                    .insert((min, max), physical.generation);
                return Err(CosmosError::builder()
                    .with_status(
                        CosmosStatus::new(StatusCode::Gone)
                            .with_sub_status(status_codes::substatus::COMPLETING_SPLIT.value()),
                    )
                    .with_message("dst simulated 410/1007 merge/remap")
                    .build());
            }
        } else {
            guard
                .seen_generation
                .insert((min, max), physical.generation);
        }

        // Occasionally return an empty 200 OK page (advancing nothing or current cursor)
        // when faults are enabled to exercise empty-200 handling.
        if guard.faults_enabled && guard.rng.chance(1, 20) {
            return Ok(ChangeFeedPage {
                status: StatusCode::Ok,
                items: Vec::new(),
                continuation_token: Some(cursor_lsn.to_string()),
                diagnostics: Arc::new(DiagnosticsContext::for_testing(ActivityId::new_uuid())),
                session_token: None,
            });
        }

        let matched: Vec<CommittedItem> = guard
            .items
            .iter()
            .filter(|item| item.epk >= min && item.epk < max && item.lsn > cursor_lsn)
            .take(limit)
            .cloned()
            .collect();

        if matched.is_empty() {
            if !guard.faults_enabled {
                let entry = guard.quiesced_304_lsn.entry((min, max)).or_insert(0);
                if cursor_lsn > *entry || *entry == 0 {
                    *entry = cursor_lsn;
                }
            }
            return Ok(ChangeFeedPage {
                status: StatusCode::NotModified,
                items: Vec::new(),
                continuation_token: Some(cursor_lsn.to_string()),
                diagnostics: Arc::new(DiagnosticsContext::for_testing(ActivityId::new_uuid())),
                session_token: None,
            });
        }

        let next_lsn = matched.last().expect("non-empty").lsn;
        let items: Vec<Bytes> = matched
            .into_iter()
            .map(|item| Bytes::from(format!(r#"{{"lsn":{},"epk":{}}}"#, item.lsn, item.epk)))
            .collect();

        Ok(ChangeFeedPage {
            status: StatusCode::Ok,
            items,
            continuation_token: Some(next_lsn.to_string()),
            diagnostics: Arc::new(DiagnosticsContext::for_testing(ActivityId::new_uuid())),
            session_token: None,
        })
    }

    async fn resolve_overlapping_online_ranges(
        &self,
        _container: &ContainerReference,
        feed_range: &FeedRange,
        _force_refresh: bool,
    ) -> crate::error::Result<Vec<FeedRange>> {
        let (min, max) = range_to_grid(feed_range);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        // Inject transient 429/503 range-refresh errors to exercise Stage 1 retries (E-REC-03).
        if guard.faults_enabled && guard.rng.chance(1, 5) {
            return Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::ServiceUnavailable))
                .with_message("dst simulated transient pkranges 503")
                .build());
        }

        let clipped: Vec<FeedRange> = guard
            .partitions
            .iter()
            .filter(|p| p.min < max && p.max > min)
            .map(|p| grid_range(p.min.max(min), p.max.min(max)))
            .collect();
        Ok(clipped)
    }
}

// =============================================================================
// 3. Fault-Injecting ChangeFeedLeaseStore + Continuous Watermark Oracle
// =============================================================================

#[derive(Clone, Debug)]
struct StoredRecord {
    payload: Vec<u8>,
    etag: String,
}

struct StoreInner {
    rng: SplitMix64,
    faults_enabled: bool,
    records: BTreeMap<(String, String), StoredRecord>,
    next_etag: u64,
    /// Highest durably persisted continuation LSN per atomic grid cell `0..256`.
    /// Asserts Monotonic Progress Safety (Invariant 2) on every created child and
    /// every continuation-advancing replace.
    durable_epk_lsn: [u64; 256],
    /// Highest durably persisted continuation LSN per lease ID.
    durable_lease_lsn: HashMap<String, u64>,
    /// Monotonic invariant violation captured inside store hooks so assertions fail
    /// loudly with the exact seed + trace even across background tasks.
    violation: Option<String>,
}

struct FaultInjectingLeaseStore {
    clock: Clock,
    identity: WorkloadIdentity,
    feed_mode: ChangeFeedProcessorMode,
    inner: Mutex<StoreInner>,
    trace: SimTrace,
    panics_injected: AtomicUsize,
    unknown_committed_injected: AtomicUsize,
}

impl FaultInjectingLeaseStore {
    fn new(
        seed: u64,
        clock: Clock,
        identity: WorkloadIdentity,
        feed_mode: ChangeFeedProcessorMode,
        trace: SimTrace,
    ) -> Self {
        Self {
            clock,
            identity,
            feed_mode,
            inner: Mutex::new(StoreInner {
                rng: SplitMix64::new(seed ^ 0x5708_EA02),
                faults_enabled: true,
                records: BTreeMap::new(),
                next_etag: 1,
                durable_epk_lsn: [0; 256],
                durable_lease_lsn: HashMap::new(),
                violation: None,
            }),
            trace,
            panics_injected: AtomicUsize::new(0),
            unknown_committed_injected: AtomicUsize::new(0),
        }
    }

    fn set_faults_enabled(&self, enabled: bool) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .faults_enabled = enabled;
    }

    fn take_violation(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .violation
            .take()
    }

    fn snapshot_leases(&self, workload_key: &str) -> (bool, Vec<LeaseDocument>) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let has_info = guard
            .records
            .contains_key(&(workload_key.to_owned(), INFO_RECORD_ID.to_owned()));
        let mut leases = Vec::new();
        for ((wk, id), rec) in &guard.records {
            if wk != workload_key {
                continue;
            }
            let raw = LeaseStoreRecord {
                id: id.clone(),
                payload: rec.payload.clone(),
                concurrency_token: rec.etag.clone(),
            };
            if let Ok(CoordinationRecord::Lease(doc)) =
                parse_coordination_record(&raw, &self.identity, self.feed_mode)
            {
                leases.push(doc);
            }
        }
        (has_info, leases)
    }

    /// Verifies Invariant 2 (Monotonic Progress Safety) on every lease record write:
    /// - A lease's own persisted LSN must never move backward across replaces.
    /// - Any newly created child lease (`is_create`) or continuation-changing replace
    ///   must never rewind any EPK cell in `[min, max)` below its durably confirmed LSN.
    fn verify_and_record_durable_progress(
        &self,
        guard: &mut StoreInner,
        id: &str,
        etag: &str,
        payload: &[u8],
        is_create: bool,
    ) {
        let raw = LeaseStoreRecord {
            id: id.to_owned(),
            payload: payload.to_vec(),
            concurrency_token: etag.to_owned(),
        };
        let Ok(CoordinationRecord::Lease(doc)) =
            parse_coordination_record(&raw, &self.identity, self.feed_mode)
        else {
            return;
        };

        let (min, max) = range_to_grid(&doc.feed_range);
        let lsn = doc
            .continuation_token
            .as_deref()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        let prev_lease_lsn = guard.durable_lease_lsn.get(id).copied().unwrap_or(0);
        if !is_create && lsn < prev_lease_lsn && guard.violation.is_none() {
            guard.violation = Some(format!(
                "INVARIANT 2 VIOLATION (Monotonic Progress): lease '{id}' rewound its own LSN from {prev_lease_lsn} to {lsn}"
            ));
            return;
        }
        let continuation_changed = is_create || lsn != prev_lease_lsn;
        guard
            .durable_lease_lsn
            .insert(id.to_owned(), prev_lease_lsn.max(lsn));

        if continuation_changed {
            for cell in (min as usize)..(max as usize) {
                let prev = guard.durable_epk_lsn[cell];
                if lsn < prev && guard.violation.is_none() {
                    guard.violation = Some(format!(
                        "INVARIANT 2 VIOLATION (Monotonic Progress): lease '{id}' (is_create={is_create}) wrote LSN {lsn} < durable LSN {prev} at EPK cell {cell:#04X}"
                    ));
                    return;
                }
                if lsn > prev {
                    guard.durable_epk_lsn[cell] = lsn;
                }
            }
        }
    }

    async fn maybe_inject_jitter(&self) {
        let delay = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.faults_enabled && guard.rng.chance(1, 10) {
                Some(Duration::from_millis((1 + guard.rng.gen_range(50)) as u64))
            } else {
                None
            }
        };
        if let Some(d) = delay {
            self.clock.sleep(d).await;
        }
    }

    fn maybe_pre_mutation_fault(&self, op: &str) -> Option<LeaseStoreError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.faults_enabled {
            return None;
        }
        let roll = guard.rng.gen_range(100);
        match roll {
            // 4%: 429 NotApplied with custom Retry-After
            0..=3 => {
                let retry_ms = 20 + (guard.rng.gen_range(80) as u64);
                self.trace
                    .record(format!("store.{op}: 429 retry_after={retry_ms}ms"));
                Some(
                    LeaseStoreError::transient(io::Error::other("dst 429 throttled"))
                        .with_write_not_applied()
                        .with_retry_after(Duration::from_millis(retry_ms)),
                )
            }
            // 3%: pre-send drop (NotApplied)
            4..=6 => {
                self.trace
                    .record(format!("store.{op}: pre-send drop NotApplied"));
                Some(
                    LeaseStoreError::transient(io::Error::other("dst pre-send drop"))
                        .with_write_not_applied(),
                )
            }
            // 2%: uncommitted Unknown write
            7..=8 => {
                self.trace
                    .record(format!("store.{op}: uncommitted Unknown"));
                Some(LeaseStoreError::transient(io::Error::other(
                    "dst uncommitted unknown",
                )))
            }
            // 1%: provider panic (tests catch_unwind isolation!)
            9 => {
                self.panics_injected.fetch_add(1, Ordering::SeqCst);
                self.trace.record(format!("store.{op}: provider PANIC"));
                drop(guard);
                panic!("dst simulated lease store panic in {op}");
            }
            _ => None,
        }
    }

    fn maybe_post_commit_unknown(&self, op: &str) -> Option<LeaseStoreError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.faults_enabled {
            return None;
        }
        // 4%: committed-but-dropped Unknown write (state ALREADY mutated & ETag advanced!)
        if guard.rng.chance(4, 100) {
            self.unknown_committed_injected
                .fetch_add(1, Ordering::SeqCst);
            self.trace
                .record(format!("store.{op}: COMMITTED-BUT-DROPPED Unknown"));
            return Some(LeaseStoreError::transient(io::Error::other(
                "dst committed write dropped on response",
            )));
        }
        None
    }
}

#[async_trait]
impl ChangeFeedLeaseStore for FaultInjectingLeaseStore {
    async fn validate(&self, _ctx: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
        self.maybe_inject_jitter().await;
        Ok(())
    }

    async fn read(
        &self,
        _ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
    ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
        self.maybe_inject_jitter().await;
        if let Some(err) = self.maybe_pre_mutation_fault("read") {
            return Err(err);
        }
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard
            .records
            .get(&(workload_key.to_owned(), id.to_owned()))
            .map(|r| LeaseStoreRecord {
                id: id.to_owned(),
                payload: r.payload.clone(),
                concurrency_token: r.etag.clone(),
            }))
    }

    async fn list(
        &self,
        _ctx: &LeaseStoreContext,
        workload_key: &str,
        continuation: Option<&str>,
        limit: Option<u32>,
    ) -> Result<LeaseStoreListPage, LeaseStoreError> {
        self.maybe_inject_jitter().await;
        if let Some(err) = self.maybe_pre_mutation_fault("list") {
            return Err(err);
        }
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let all: Vec<LeaseStoreRecord> = guard
            .records
            .iter()
            .filter(|((wk, _), _)| wk == workload_key)
            .map(|((_, id), r)| LeaseStoreRecord {
                id: id.clone(),
                payload: r.payload.clone(),
                concurrency_token: r.etag.clone(),
            })
            .collect();
        // Exercise multi-page list paging deterministically (page size 2).
        let start: usize = continuation
            .and_then(|c| c.parse::<usize>().ok())
            .unwrap_or(0);
        let page_size = limit.map(|l| l as usize).unwrap_or(2).max(1);
        let end = (start + page_size).min(all.len());
        let records = if start < all.len() {
            all[start..end].to_vec()
        } else {
            Vec::new()
        };
        let next = if end < all.len() {
            Some(end.to_string())
        } else {
            None
        };
        Ok(LeaseStoreListPage {
            records,
            continuation: next,
        })
    }

    async fn create(
        &self,
        _ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
        payload: &[u8],
    ) -> Result<CreateOutcome, LeaseStoreError> {
        self.maybe_inject_jitter().await;
        if let Some(err) = self.maybe_pre_mutation_fault("create") {
            return Err(err);
        }
        let new_etag = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let key = (workload_key.to_owned(), id.to_owned());
            if guard.records.contains_key(&key) {
                return Ok(CreateOutcome::AlreadyExists);
            }
            let etag = format!("e{}", guard.next_etag);
            guard.next_etag += 1;
            self.verify_and_record_durable_progress(&mut guard, id, &etag, payload, true);
            guard.records.insert(
                key,
                StoredRecord {
                    payload: payload.to_vec(),
                    etag: etag.clone(),
                },
            );
            etag
        };
        if let Some(err) = self.maybe_post_commit_unknown("create") {
            return Err(err);
        }
        Ok(CreateOutcome::Applied(new_etag))
    }

    async fn replace(
        &self,
        _ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
        expected_concurrency_token: &str,
        payload: &[u8],
    ) -> Result<ConditionalOutcome<String>, LeaseStoreError> {
        self.maybe_inject_jitter().await;
        if let Some(err) = self.maybe_pre_mutation_fault("replace") {
            return Err(err);
        }
        let new_etag = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let key = (workload_key.to_owned(), id.to_owned());
            let Some(existing) = guard.records.get(&key) else {
                return Ok(ConditionalOutcome::NotFound);
            };
            if existing.etag != expected_concurrency_token {
                return Ok(ConditionalOutcome::ConcurrencyMismatch);
            }
            let etag = format!("e{}", guard.next_etag);
            guard.next_etag += 1;
            self.verify_and_record_durable_progress(&mut guard, id, &etag, payload, false);
            guard.records.insert(
                key,
                StoredRecord {
                    payload: payload.to_vec(),
                    etag: etag.clone(),
                },
            );
            etag
        };
        if let Some(err) = self.maybe_post_commit_unknown("replace") {
            return Err(err);
        }
        Ok(ConditionalOutcome::Applied(new_etag))
    }

    async fn delete(
        &self,
        _ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
        expected_concurrency_token: &str,
    ) -> Result<ConditionalOutcome<()>, LeaseStoreError> {
        self.maybe_inject_jitter().await;
        if let Some(err) = self.maybe_pre_mutation_fault("delete") {
            return Err(err);
        }
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let key = (workload_key.to_owned(), id.to_owned());
            let Some(existing) = guard.records.get(&key) else {
                return Ok(ConditionalOutcome::NotFound);
            };
            if existing.etag != expected_concurrency_token {
                return Ok(ConditionalOutcome::ConcurrencyMismatch);
            }
            guard.records.remove(&key);
        }
        if let Some(err) = self.maybe_post_commit_unknown("delete") {
            return Err(err);
        }
        Ok(ConditionalOutcome::Applied(()))
    }
}

// =============================================================================
// 4. Continuous 4-Invariant Oracle
// =============================================================================

fn assert_continuous_invariants(
    seed: u64,
    workload_key: &str,
    store: &FaultInjectingLeaseStore,
    in_flight_callbacks: &Mutex<HashSet<String>>,
    trace: &SimTrace,
) {
    // Invariant 2 (Monotonic Progress Safety) violations flagged inside store hooks.
    if let Some(violation) = store.take_violation() {
        panic!(
            "DST seed {seed} failed!\n{violation}\nReplay with: CFP_SIM_SEED={seed}\nTrace:\n  {}",
            trace.dump()
        );
    }

    // Invariant 1 (Coverage Safety): once `.info` exists, union of storage leases
    // MUST tile ["", "FF") with zero coverage gaps at every single step.
    let (has_info, leases) = store.snapshot_leases(workload_key);
    if has_info {
        let ranges: Vec<FeedRange> = leases.iter().map(|l| l.feed_range.clone()).collect();
        if !union_covers_full_keyspace(&ranges) {
            panic!(
                "DST seed {seed} failed INVARIANT 1 (Coverage Safety)!\nLeases in storage do not cover [\"\", \"FF\"): {:?}\nReplay with: CFP_SIM_SEED={seed}\nTrace:\n  {}",
                leases.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(),
                trace.dump()
            );
        }
    }

    // Verify the in-flight callback tracker lock was never poisoned (Invariant 3).
    assert!(
        !in_flight_callbacks.is_poisoned(),
        "DST seed {seed} failed INVARIANT 3 (Single-Owner): callback tracker lock poisoned!\nReplay with: CFP_SIM_SEED={seed}\nTrace:\n  {}",
        trace.dump()
    );
}

// =============================================================================
// 5. Seeded Simulation Driver, Regression Corpus, & 100-Seed Batch
// =============================================================================

#[derive(Clone, Debug)]
struct SeedOptions {
    seed: u64,
    deferred: bool,
    force_restart: bool,
    force_split_and_merge: bool,
    force_slow_callback: bool,
}

fn test_container() -> ContainerReference {
    let account =
        AccountReference::with_account_key("https://localhost:8081".parse().unwrap(), "key");
    let props = ContainerProperties {
        id: "dst-items".into(),
        partition_key: PartitionKeyDefinition::from("/id"),
        vector_embedding_policy: None,
        system_properties: SystemProperties::default(),
    };
    ContainerReference::new(account, "db", "db-rid", "dst-items", "coll-rid", &props)
}

fn build_dst_config(
    rng: &mut SplitMix64,
    opts: &SeedOptions,
    reverify_on_restart: bool,
) -> ChangeFeedProcessorConfig {
    let mut cfg = ChangeFeedProcessorConfig::new(
        "dst-workload",
        "dst-worker-1",
        ChangeFeedProcessorMode::LatestVersion,
    );
    cfg.start_from = ChangeFeedStartFrom::Beginning;
    cfg.checkpoint_policy = if opts.deferred {
        ChangeFeedCheckpointPolicy::Deferred {
            max_interval: Duration::from_secs(30),
        }
    } else {
        ChangeFeedCheckpointPolicy::Eager
    };
    cfg.max_item_count =
        MaxItemCountHint::Limit(NonZeroU32::new(2 + (rng.gen_range(4) as u32)).unwrap());
    cfg.feed_poll_delay = Duration::from_millis(500);
    cfg.lease_renew_interval = Duration::from_secs(5);
    cfg.lease_expiration_interval = Duration::from_secs(20);
    cfg.lease_verification_enabled_on_restart = reverify_on_restart;
    cfg.poller_count = 1 + rng.gen_range(4);
    cfg
}

/// Polls a future to completion while advancing `FakeClock` in bounded virtual
/// ticks so `clock.sleep(...)` calls inside bootstrap, retry backoffs, slow
/// callbacks, or shutdown never deadlock waiting for virtual time.
async fn drive_with_clock<F, T>(
    fut: F,
    clock: &Clock,
    tick_duration: Duration,
    max_ticks: usize,
) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    pin_mut!(fut);
    for _ in 0..max_ticks {
        for _ in 0..8 {
            let yield_fut = tokio::task::yield_now();
            pin_mut!(yield_fut);
            match future::select(&mut fut, yield_fut).await {
                Either::Left((val, _)) => return Some(val),
                Either::Right(((), _)) => {}
            }
        }
        clock.advance(tick_duration);
    }
    None
}

async fn run_simulation_seed(opts: SeedOptions) {
    let seed = opts.seed;
    let mut rng = SplitMix64::new(seed);
    let trace = SimTrace::default();
    let clock = Clock::new_test();
    let container = test_container();
    let identity = WorkloadIdentity {
        workload_name: "dst-workload".to_owned(),
        account_id: "dst-account".to_owned(),
        feed_database_rid: "db-rid".to_owned(),
        feed_container_rid: "coll-rid".to_owned(),
    };
    let workload_key = identity.workload_key();

    // Start with 1 or 2 initial partitions.
    let initial_parts: Vec<(u16, u16)> = if rng.chance(1, 2) {
        vec![(0, 256)]
    } else {
        vec![(0, 128), (128, 256)]
    };

    let source = Arc::new(SimulatedPartitionedSource::new(
        seed,
        &initial_parts,
        trace.clone(),
    ));
    let store = Arc::new(FaultInjectingLeaseStore::new(
        seed,
        clock.clone(),
        identity.clone(),
        ChangeFeedProcessorMode::LatestVersion,
        trace.clone(),
    ));

    // Seed initial committed writes.
    source.write_items(4 + rng.gen_range(6), &mut rng);

    let cfg = build_dst_config(&mut rng, &opts, false);
    let mut runtime = Arc::new(
        DriverProcessorRuntime::new(
            cfg.clone(),
            container.clone(),
            store.clone(),
            source.clone(),
            source.clone(),
            clock.clone(),
        )
        .expect("valid dst config"),
    );

    // Track delivered & acknowledged LSNs (Invariant 2) and concurrent callbacks per lease (Invariant 3).
    let delivered_lsn_set: Arc<Mutex<BTreeSet<u64>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let acked_lsn_set: Arc<Mutex<BTreeSet<u64>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let in_flight_callbacks: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let slow_callback_done = Arc::new(AtomicBool::new(false));
    let batches_acked = Arc::new(AtomicU64::new(0));

    // Start runtime (driving FakeClock across any injected bootstrap jitter/retries).
    for attempt in 0..8 {
        let start_res =
            drive_with_clock(runtime.start(), &clock, Duration::from_millis(250), 200).await;
        match start_res {
            Some(Ok(())) => break,
            Some(Err(_)) | None if attempt < 7 => {
                trace.record("chaos: bootstrap retry after injected fault");
                let _ =
                    drive_with_clock(runtime.stop(), &clock, Duration::from_millis(250), 200).await;
                clock.advance(Duration::from_secs(1));
            }
            other => {
                store.set_faults_enabled(false);
                source.set_faults_enabled(false);
                let _ =
                    drive_with_clock(runtime.stop(), &clock, Duration::from_millis(250), 200).await;
                let retry =
                    drive_with_clock(runtime.start(), &clock, Duration::from_millis(250), 400)
                        .await;
                match retry {
                    Some(Ok(())) => {
                        store.set_faults_enabled(true);
                        source.set_faults_enabled(true);
                        break;
                    }
                    err => panic!(
                        "DST seed {seed} failed to start even after clearing faults ({other:?}; {err:?})\nTrace:\n  {}",
                        trace.dump()
                    ),
                }
            }
        }
    }

    // Spawn a host consumer loop that pulls batches, checks Invariant 3, and randomly
    // injects handler errors/abandons or slow callbacks exceeding lease_renew_interval.
    let spawn_host_consumer = |rt: Arc<DriverProcessorRuntime>,
                               delivered: Arc<Mutex<BTreeSet<u64>>>,
                               acked_set: Arc<Mutex<BTreeSet<u64>>>,
                               in_flight: Arc<Mutex<HashSet<String>>>,
                               host_clock: Clock,
                               host_trace: SimTrace,
                               host_seed: u64,
                               force_slow: bool,
                               slow_flag: Arc<AtomicBool>,
                               acked: Arc<AtomicU64>,
                               faults_active: Arc<AtomicBool>| {
        tokio::spawn(async move {
            let mut host_rng = SplitMix64::new(host_seed ^ 0x4057_C0DE);
            while let Some(batch) = rt.next_batch().await {
                let lease_id = batch.lease_token.clone();
                // Invariant 3: NO lease may ever have 2 concurrent in-flight callbacks!
                {
                    let mut active = in_flight.lock().unwrap();
                    assert!(
                        active.insert(lease_id.clone()),
                        "DST seed {host_seed} failed INVARIANT 3 (Single-Owner): concurrent callbacks on lease '{lease_id}'!"
                    );
                }

                // Read diagnostics & items so production fields are genuinely exercised.
                let _diag_activity = batch.diagnostics.activity_id().to_string();

                let chaos_on = faults_active.load(Ordering::SeqCst);
                let mut parsed_lsn_values = Vec::with_capacity(batch.items.len());
                for raw in &batch.items {
                    let v: serde_json::Value =
                        serde_json::from_slice(raw).expect("valid simulated item json");
                    parsed_lsn_values.push(v["lsn"].as_u64().expect("item lsn"));
                }

                // Exercise slow callback exceeding lease_renew_interval (5s -> 7s sleep)
                // so heartbeats must keep renewing concurrently!
                if chaos_on && force_slow && !slow_flag.swap(true, Ordering::SeqCst) {
                    host_trace.record(format!("host.slow_callback({lease_id}): 7s"));
                    host_clock.sleep(Duration::from_secs(7)).await;
                }

                // Occasionally abandon (simulating handler error/panic for at-least-once replay).
                if chaos_on && host_rng.chance(1, 10) {
                    host_trace.record(format!("host.abandon({lease_id})"));
                    batch.ack_handle.abandon("dst simulated handler error");
                } else {
                    {
                        let mut set = delivered.lock().unwrap();
                        for &lsn in &parsed_lsn_values {
                            set.insert(lsn);
                        }
                    }
                    batch.ack_handle.ack(Duration::from_millis(5)).await;
                    if !faults_active.load(Ordering::SeqCst) {
                        let mut set = acked_set.lock().unwrap();
                        for lsn in parsed_lsn_values {
                            set.insert(lsn);
                        }
                    }
                    acked.fetch_add(1, Ordering::SeqCst);
                }

                in_flight.lock().unwrap().remove(&lease_id);
            }
        })
    };

    let faults_active = Arc::new(AtomicBool::new(true));
    let mut host_handle = spawn_host_consumer(
        Arc::clone(&runtime),
        Arc::clone(&delivered_lsn_set),
        Arc::clone(&acked_lsn_set),
        Arc::clone(&in_flight_callbacks),
        clock.clone(),
        trace.clone(),
        seed,
        opts.force_slow_callback,
        Arc::clone(&slow_callback_done),
        Arc::clone(&batches_acked),
        Arc::clone(&faults_active),
    );

    // Phase 1: Chaos steps (faults + splits + merges + writes + UTC jumps + optional restart).
    let chaos_steps = 16usize;
    let mut did_split = false;
    let mut did_merge = false;
    let mut did_restart = false;

    for step in 0..chaos_steps {
        // Advance monotonic clock and yield so actors, heartbeats, pollers, and host run.
        let dt_ms = 250 + (rng.gen_range(1500) as u64);
        clock.advance(Duration::from_millis(dt_ms));
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }

        // Random +2h / -2h UTC wall-clock jumps (clock-skew immunity).
        if rng.chance(1, 3) {
            let jump_hours = if rng.chance(1, 2) { 2 } else { -2 };
            clock.advance_utc(time::Duration::hours(jump_hours));
            trace.record(format!("clock.utc_jump: {jump_hours:+}h"));
        }

        // Continuous writes.
        if rng.chance(2, 3) {
            source.write_items(1 + rng.gen_range(4), &mut rng);
        }

        // Trigger 2-way or 4-way splits (including nested splits).
        if (opts.force_split_and_merge && !did_split && step == 3) || rng.chance(1, 5) {
            let ways = if rng.chance(1, 3) { 4 } else { 2 };
            if source.split_partition(ways, &mut rng) {
                did_split = true;
            }
        }

        // Trigger physical merges.
        if (opts.force_split_and_merge && !did_merge && step == 8) || rng.chance(1, 6) {
            if source.merge_adjacent_partitions(&mut rng) {
                did_merge = true;
            }
        }

        // Random stop() -> start() restart mid-run / mid-Deferred / mid-split.
        if (opts.force_restart && !did_restart && step == 10) || (!did_restart && rng.chance(1, 10))
        {
            did_restart = true;
            trace.record("lifecycle.restart: stopping");
            let stop_done =
                drive_with_clock(runtime.stop(), &clock, Duration::from_millis(500), 200).await;
            assert!(
                stop_done.is_some(),
                "DST seed {seed} stop() timed out during restart!\nTrace:\n  {}",
                trace.dump()
            );
            assert!(
                drive_with_clock(host_handle, &clock, Duration::from_secs(1), 60)
                    .await
                    .is_some(),
                "DST seed {seed} host consumer did not exit after stop()!\nTrace:\n  {}",
                trace.dump()
            );

            // Verify invariants right across the restart boundary!
            assert_continuous_invariants(seed, &workload_key, &store, &in_flight_callbacks, &trace);

            // Restart with fresh runtime instance (alternating re-verify flag).
            let reverify = rng.chance(1, 2);
            let next_cfg = build_dst_config(&mut rng, &opts, reverify);
            runtime = Arc::new(
                DriverProcessorRuntime::new(
                    next_cfg,
                    container.clone(),
                    store.clone(),
                    source.clone(),
                    source.clone(),
                    clock.clone(),
                )
                .expect("valid restart config"),
            );
            trace.record(format!("lifecycle.restart: starting (reverify={reverify})"));
            for attempt in 0..8 {
                let start_res =
                    drive_with_clock(runtime.start(), &clock, Duration::from_millis(500), 160)
                        .await;
                match start_res {
                    Some(Ok(())) => break,
                    _ if attempt < 7 => {
                        let _ = drive_with_clock(
                            runtime.stop(),
                            &clock,
                            Duration::from_millis(500),
                            100,
                        )
                        .await;
                        clock.advance(Duration::from_secs(5));
                    }
                    _ => {
                        store.set_faults_enabled(false);
                        source.set_faults_enabled(false);
                        let _ = drive_with_clock(
                            runtime.stop(),
                            &clock,
                            Duration::from_millis(500),
                            100,
                        )
                        .await;
                        drive_with_clock(runtime.start(), &clock, Duration::from_millis(250), 400)
                            .await
                            .expect("restart completed without faults")
                            .expect("restart succeeds without faults");
                        store.set_faults_enabled(true);
                        source.set_faults_enabled(true);
                        break;
                    }
                }
            }
            host_handle = spawn_host_consumer(
                Arc::clone(&runtime),
                Arc::clone(&delivered_lsn_set),
                Arc::clone(&acked_lsn_set),
                Arc::clone(&in_flight_callbacks),
                clock.clone(),
                trace.clone(),
                seed.wrapping_add(1),
                false,
                Arc::clone(&slow_callback_done),
                Arc::clone(&batches_acked),
                Arc::clone(&faults_active),
            );
        }

        // Drain notifications periodically so ring buffer is exercised.
        let _ = runtime.drain_notifications();
        assert_continuous_invariants(seed, &workload_key, &store, &in_flight_callbacks, &trace);
    }

    // Phase 2: Quiescence Convergence Liveness (Invariant 4).
    // Pause all faults, write one final wave of items, advance FakeClock, and
    // verify full convergence: every partition owned, zero wedged leases, lag == 0!
    faults_active.store(false, Ordering::SeqCst);
    store.set_faults_enabled(false);
    source.set_faults_enabled(false);
    source.write_items(3, &mut rng);
    trace.record("quiescence: faults paused, waiting for convergence");

    let expected_total = source.total_committed_items();
    let mut converged = false;

    for _ in 0..400 {
        clock.advance(Duration::from_secs(1));
        for _ in 0..24 {
            tokio::task::yield_now().await;
        }
        assert_continuous_invariants(seed, &workload_key, &store, &in_flight_callbacks, &trace);

        let snap = runtime.status();
        let (_, leases) = store.snapshot_leases(&workload_key);
        let active_phys = source.active_physical_ranges();

        // Check that no unsplit parent remains (every lease overlaps exactly 1 physical partition).
        let no_unsplit_parents = leases.iter().all(|l| {
            let (lease_min, lease_max) = range_to_grid(&l.feed_range);
            active_phys
                .iter()
                .filter(|&&(phys_min, phys_max)| phys_min < lease_max && phys_max > lease_min)
                .count()
                == 1
        });
        let all_owned = !leases.is_empty()
            && snap.owned_lease_count == leases.len()
            && snap.total_leases_seen == leases.len();
        let all_idle = snap.buffered_batches == 0
            && in_flight_callbacks.lock().unwrap().is_empty()
            && snap.leases.iter().all(|l| {
                matches!(
                    l.activity,
                    crate::change_feed::processor::config::LeaseActivity::Idle
                )
            });
        let all_delivered = delivered_lsn_set.lock().unwrap().len() as u64 == expected_total;
        let all_caught_up = source.every_lease_caught_up_at_304(&leases);
        // Ensure at least the final wave items (`expected_total - 2..=expected_total`)
        // have finished `ack()` and every active lease observed `304 NotModified` at head.
        let final_wave_acked = {
            let set = acked_lsn_set.lock().unwrap();
            (expected_total.saturating_sub(2)..=expected_total)
                .all(|lsn| lsn == 0 || set.contains(&lsn))
        };

        if no_unsplit_parents
            && all_owned
            && all_idle
            && all_delivered
            && all_caught_up
            && final_wave_acked
        {
            converged = true;
            break;
        }
    }

    if !converged {
        let snap = runtime.status();
        let (_, leases) = store.snapshot_leases(&workload_key);
        let delivered_count = delivered_lsn_set.lock().unwrap().len();
        panic!(
            "DST seed {seed} failed INVARIANT 4 (Quiescence Convergence)!\n\
             owned={}/{} total_seen={} leases={:?} phys={:?} delivered={}/{}\n\
             Replay with: CFP_SIM_SEED={seed}\nTrace:\n  {}",
            snap.owned_lease_count,
            leases.len(),
            snap.total_leases_seen,
            leases
                .iter()
                .map(|l| (&l.id, &l.owner, &l.continuation_token))
                .collect::<Vec<_>>(),
            source.active_physical_ranges(),
            delivered_count,
            expected_total,
            trace.dump()
        );
    }

    // Verify graceful shutdown flushes all dirty Deferred progress and releases every lease.
    drive_with_clock(runtime.stop(), &clock, Duration::from_millis(250), 160)
        .await
        .expect("final stop completed")
        .unwrap_or_else(|err| {
            panic!(
                "DST seed {seed} final graceful stop failed: {err}\nReplay with: CFP_SIM_SEED={seed}\nTrace:\n  {}",
                trace.dump()
            )
        });
    assert!(
        drive_with_clock(host_handle, &clock, Duration::from_secs(1), 60)
            .await
            .is_some(),
        "DST seed {seed} host consumer did not exit after final stop!\nTrace:\n  {}",
        trace.dump()
    );

    assert_eq!(runtime.status().state, ProcessorState::Stopped);
    assert_continuous_invariants(seed, &workload_key, &store, &in_flight_callbacks, &trace);

    // Final storage checks: every lease released (`owner == None`) and caught up to
    // its partition's latest committed LSN (`lag == 0`)!
    let (_, final_leases) = store.snapshot_leases(&workload_key);
    for lease in &final_leases {
        assert_eq!(
            lease.owner, None,
            "DST seed {seed}: lease '{}' still owned after clean stop!",
            lease.id
        );
        let (min, max) = range_to_grid(&lease.feed_range);
        let expected_lsn = source.max_lsn_in_range(min, max);
        let persisted_lsn = lease
            .continuation_token
            .as_deref()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        assert!(
            persisted_lsn >= expected_lsn,
            "DST seed {seed}: lease '{}' lag > 0 after stop (persisted={persisted_lsn}, latest={expected_lsn})!\nReplay with: CFP_SIM_SEED={seed}\nTrace:\n  {}",
            lease.id,
            trace.dump()
        );
    }

    // Verify every single committed item 1..=expected_total was delivered at least once.
    let delivered = delivered_lsn_set.lock().unwrap();
    for lsn in 1..=expected_total {
        assert!(
            delivered.contains(&lsn),
            "DST seed {seed}: committed item LSN {lsn} was NEVER delivered!"
        );
    }
}

/// Permanent fixed regression corpus exercising every high-risk interaction:
/// Eager & Deferred, splits & merges, slow callbacks exceeding renew interval,
/// committed-but-dropped Unknown writes, provider panics, UTC jumps, and restarts.
#[tokio::test]
async fn dst_regression_corpus() {
    let cases = [
        SeedOptions {
            seed: 0xCF90_0001,
            deferred: true,
            force_restart: true,
            force_split_and_merge: true,
            force_slow_callback: true,
        },
        SeedOptions {
            seed: 0xCF90_0002,
            deferred: false,
            force_restart: true,
            force_split_and_merge: true,
            force_slow_callback: true,
        },
        SeedOptions {
            seed: 0xCF90_0003,
            deferred: true,
            force_restart: false,
            force_split_and_merge: true,
            force_slow_callback: false,
        },
        SeedOptions {
            seed: 0xCF90_0004,
            deferred: false,
            force_restart: false,
            force_split_and_merge: true,
            force_slow_callback: true,
        },
        // Promoted regression seed: 4-way split with Unknown parent delete followed
        // by child progress + adjacent physical merge of children.
        SeedOptions {
            seed: 10_027,
            deferred: false,
            force_restart: false,
            force_split_and_merge: true,
            force_slow_callback: false,
        },
        // Promoted regression seed: partial 4-way split (one child failed Unknown)
        // followed by physical merge of partial child + missing sibling before retry.
        SeedOptions {
            seed: 10_040,
            deferred: true,
            force_restart: true,
            force_split_and_merge: true,
            force_slow_callback: false,
        },
        // Promoted regression seed: split child create panicked (zero children created)
        // followed by physical merge back into parent range under Deferred mode.
        seed_options_for_seed(10_004),
        // Promoted regression seed: orphaned bootstrap .lock after Unknown delete
        // requires clean 60s monotonic takeover on retry.
        seed_options_for_seed(10_687),
    ];
    for opts in cases {
        run_simulation_seed(opts).await;
    }
}

fn seed_options_for_seed(seed: u64) -> SeedOptions {
    SeedOptions {
        seed,
        deferred: seed.is_multiple_of(2),
        force_restart: seed.is_multiple_of(4),
        force_split_and_merge: seed.is_multiple_of(3),
        force_slow_callback: seed.is_multiple_of(7),
    }
}

/// Deterministic batch of 100 simulation seeds asserting all 4 global invariants
/// continuously. Set `CFP_SIM_SEED=<u64>` to replay a single seed instantly, or
/// `CFP_SIM_SEEDS=<count>` to run an extended soak batch (e.g. `1000`).
#[tokio::test]
async fn dst_seeded_100_runs() {
    if let Ok(raw) = std::env::var("CFP_SIM_SEED") {
        let seed: u64 = raw
            .trim()
            .parse()
            .expect("CFP_SIM_SEED must be an unsigned 64-bit integer");
        run_simulation_seed(seed_options_for_seed(seed)).await;
        return;
    }

    let seed_count: u64 = std::env::var("CFP_SIM_SEEDS")
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(100);

    for i in 0..seed_count {
        run_simulation_seed(seed_options_for_seed(10_000 + i)).await;
    }
}
