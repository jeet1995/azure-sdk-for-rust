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
        config::{
            ChangeFeedCheckpointPolicy, ChangeFeedProcessorConfig, ProcessorNotification,
            ProcessorState,
        },
        lease_store::{
            ChangeFeedLeaseStore, ConditionalOutcome, CreateOutcome, LeaseStoreContext,
            LeaseStoreError, LeaseStoreListPage, LeaseStoreRecord,
        },
        records::{
            canonical_lease_id, format_rfc3339_utc, parse_coordination_record,
            ChangeFeedProcessorMode, CoordinationRecord, LeaseDocument, WorkloadIdentity,
            INFO_RECORD_ID, LOCK_RECORD_ID,
        },
        source::{ChangeFeedPage, ChangeFeedSource},
        supervisor::DriverProcessorRuntime,
    },
    clock::Clock,
    diagnostics::DiagnosticsContext,
    error::{status_codes, CosmosError, CosmosStatus},
    models::{
        partition_key_range::PartitionKeyRange, AccountReference, ActivityId, ChangeFeedStartFrom,
        ContainerProperties, ContainerReference, CosmosResponseHeaders, CosmosResponsePayload,
        EffectivePartitionKey, FeedRange, MaxItemCountHint, PartitionKeyDefinition, ResponseBody,
        SystemProperties,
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
    time::{Duration, Instant},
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SimulatedOp {
    Create,
    Replace,
    Delete,
}

impl SimulatedOp {
    fn as_wire_str(self) -> &'static str {
        match self {
            SimulatedOp::Create => "create",
            SimulatedOp::Replace => "replace",
            SimulatedOp::Delete => "delete",
        }
    }
}

#[derive(Clone, Debug)]
struct CommittedItem {
    lsn: u64,
    epk: u16,
    op: SimulatedOp,
    doc_id: String,
    value: u64,
}

struct SourceInner {
    rng: SplitMix64,
    faults_enabled: bool,
    next_generation: u64,
    next_lsn: u64,
    next_doc_id: u64,
    live_docs: Vec<(String, u16, u64)>,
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
    pkranges_429_injected: AtomicUsize,
}

fn throttled_pkranges_error(retry_after_ms: u64) -> CosmosError {
    let mut headers = CosmosResponseHeaders::default();
    headers.retry_after_ms = Some(retry_after_ms);
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::TooManyRequests))
        .with_message("dst simulated transient pkranges 429")
        .with_response_parts(CosmosResponsePayload::new(ResponseBody::NoPayload, headers))
        .with_diagnostics(Arc::new(DiagnosticsContext::for_testing(
            ActivityId::new_uuid(),
        )))
        .build()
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
                next_doc_id: 1,
                live_docs: Vec::new(),
                partitions,
                seen_generation: HashMap::new(),
                quiesced_304_lsn: HashMap::new(),
                items: Vec::new(),
            }),
            trace,
            pkranges_429_injected: AtomicUsize::new(0),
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

    /// Appends `count` committed LatestVersion items across random EPKs (`0..254`).
    fn write_items(&self, count: usize, rng: &mut SplitMix64) -> Vec<u64> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut written = Vec::with_capacity(count);
        for _ in 0..count {
            let lsn = guard.next_lsn;
            guard.next_lsn += 1;
            // Pick an EPK strictly inside valid grid points (0..=253).
            let epk = (rng.gen_range(254)) as u16;
            guard.items.push(CommittedItem {
                lsn,
                epk,
                op: SimulatedOp::Create,
                doc_id: format!("lv-{lsn}"),
                value: lsn,
            });
            written.push(lsn);
        }
        written
    }

    /// Appends `count` committed full-fidelity (`Create`/`Replace`/`Delete`)
    /// events across random EPKs (`0..254`).
    fn write_avad_events(&self, count: usize, rng: &mut SplitMix64) -> Vec<u64> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut written = Vec::with_capacity(count);
        for _ in 0..count {
            let lsn = guard.next_lsn;
            guard.next_lsn += 1;
            let (doc_id, epk, op, value) = if guard.live_docs.is_empty() || rng.chance(1, 2) {
                let id_num = guard.next_doc_id;
                guard.next_doc_id += 1;
                let doc_id = format!("avad-{id_num}");
                let epk = (rng.gen_range(254)) as u16;
                guard.live_docs.push((doc_id.clone(), epk, 1));
                (doc_id, epk, SimulatedOp::Create, 1)
            } else if rng.chance(2, 3) {
                let idx = rng.gen_range(guard.live_docs.len());
                let entry = &mut guard.live_docs[idx];
                entry.2 += 1;
                (entry.0.clone(), entry.1, SimulatedOp::Replace, entry.2)
            } else {
                let idx = rng.gen_range(guard.live_docs.len());
                let (doc_id, epk, val) = guard.live_docs.swap_remove(idx);
                (doc_id, epk, SimulatedOp::Delete, val)
            };
            guard.items.push(CommittedItem {
                lsn,
                epk,
                op,
                doc_id,
                value,
            });
            written.push(lsn);
        }
        written
    }

    /// Appends one guaranteed `Create -> Replace -> Delete` lifecycle trio on
    /// a fresh document so every AVAD seed exercises all three operation types.
    fn write_avad_lifecycle_trio(&self, rng: &mut SplitMix64) -> Vec<u64> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let id_num = guard.next_doc_id;
        guard.next_doc_id += 1;
        let doc_id = format!("avad-trio-{id_num}");
        let epk = (rng.gen_range(254)) as u16;
        let mut written = Vec::with_capacity(3);
        for (op, value) in [
            (SimulatedOp::Create, 1),
            (SimulatedOp::Replace, 2),
            (SimulatedOp::Delete, 2),
        ] {
            let lsn = guard.next_lsn;
            guard.next_lsn += 1;
            guard.items.push(CommittedItem {
                lsn,
                epk,
                op,
                doc_id: doc_id.clone(),
                value,
            });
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
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.faults_enabled && guard.rng.chance(1, 5) {
            let retry_ms = 25 + (guard.rng.gen_range(75) as u64);
            self.pkranges_429_injected.fetch_add(1, Ordering::SeqCst);
            self.trace.record(format!(
                "source.bootstrap_pkranges: 429 retry_after={retry_ms}ms"
            ));
            return Err(throttled_pkranges_error(retry_ms));
        }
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
        mode: ChangeFeedProcessorMode,
        start_from: &ChangeFeedStartFrom,
        continuation: Option<&str>,
        max_item_count: MaxItemCountHint,
    ) -> crate::error::Result<ChangeFeedPage> {
        let (min, max) = range_to_grid(feed_range);
        let limit = match max_item_count {
            MaxItemCountHint::Limit(n) => n.get() as usize,
            MaxItemCountHint::ServerDecides => 4,
        };

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        // Enforce Cosmos DB's AVAD start-position rule: without a continuation,
        // AllVersionsAndDeletes only accepts `ChangeFeedStartFrom::Now`.
        if mode == ChangeFeedProcessorMode::AllVersionsAndDeletes
            && continuation.is_none()
            && !matches!(start_from, ChangeFeedStartFrom::Now)
        {
            return Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::BadRequest))
                .with_message("AllVersionsAndDeletes only supports StartFrom::Now")
                .build());
        }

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

        // Initial `StartFrom::Now` poll without continuation captures the
        // current high-water LSN and returns 304 so pre-start items are skipped.
        if continuation.is_none() && matches!(start_from, ChangeFeedStartFrom::Now) {
            let now_lsn = guard.next_lsn - 1;
            if !guard.faults_enabled {
                let entry = guard.quiesced_304_lsn.entry((min, max)).or_insert(0);
                if now_lsn > *entry || *entry == 0 {
                    *entry = now_lsn;
                }
            }
            return Ok(ChangeFeedPage {
                status: StatusCode::NotModified,
                items: Vec::new(),
                continuation_token: Some(now_lsn.to_string()),
                diagnostics: Arc::new(DiagnosticsContext::for_testing(ActivityId::new_uuid())),
                session_token: None,
            });
        }

        let cursor_lsn: u64 = continuation
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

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
            .map(|item| match mode {
                ChangeFeedProcessorMode::LatestVersion => {
                    Bytes::from(format!(r#"{{"lsn":{},"epk":{}}}"#, item.lsn, item.epk))
                }
                ChangeFeedProcessorMode::AllVersionsAndDeletes => match item.op {
                    SimulatedOp::Create | SimulatedOp::Replace => Bytes::from(format!(
                        r#"{{"current":{{"id":"{}","lsn":{},"epk":{},"value":{}}},"metadata":{{"operationType":"{}","lsn":{}}}}}"#,
                        item.doc_id,
                        item.lsn,
                        item.epk,
                        item.value,
                        item.op.as_wire_str(),
                        item.lsn,
                    )),
                    SimulatedOp::Delete => Bytes::from(format!(
                        r#"{{"current":{{}},"metadata":{{"operationType":"delete","lsn":{},"id":"{}","epk":{}}}}}"#,
                        item.lsn, item.doc_id, item.epk,
                    )),
                },
            })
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

        // Inject transient 429 + Retry-After and 503 range-refresh errors to
        // exercise Stage 1 retries (E-REC-03).
        if guard.faults_enabled {
            let roll = guard.rng.gen_range(10);
            if roll == 0 {
                let retry_ms = 25 + (guard.rng.gen_range(75) as u64);
                self.pkranges_429_injected.fetch_add(1, Ordering::SeqCst);
                self.trace
                    .record(format!("source.pkranges: 429 retry_after={retry_ms}ms"));
                return Err(throttled_pkranges_error(retry_ms));
            }
            if roll == 1 {
                return Err(CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::ServiceUnavailable))
                    .with_message("dst simulated transient pkranges 503")
                    .build());
            }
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

/// Per-worker source wrapper that enforces Invariant 3 expiry fencing on every
/// source poll dispatched by `worker_name`: no poll may start at or after
/// `last_heartbeat_monotonic + lease_expiration_interval`.
struct WorkerScopedSource {
    worker_name: String,
    workload_key: String,
    clock: Clock,
    source: Arc<SimulatedPartitionedSource>,
    store: Arc<FaultInjectingLeaseStore>,
}

#[async_trait]
impl BootstrapTopologySource for WorkerScopedSource {
    async fn refresh_container(
        &self,
        container: &ContainerReference,
    ) -> crate::error::Result<ContainerReference> {
        self.source.refresh_container(container).await
    }

    async fn resolve_account_id(&self) -> crate::error::Result<String> {
        self.source.resolve_account_id().await
    }

    async fn resolve_partition_key_ranges(
        &self,
        container: &ContainerReference,
        force_refresh: bool,
    ) -> crate::error::Result<Vec<PartitionKeyRange>> {
        self.source
            .resolve_partition_key_ranges(container, force_refresh)
            .await
    }
}

#[async_trait]
impl ChangeFeedSource for WorkerScopedSource {
    async fn poll_range(
        &self,
        container: &ContainerReference,
        feed_range: &FeedRange,
        mode: ChangeFeedProcessorMode,
        start_from: &ChangeFeedStartFrom,
        continuation: Option<&str>,
        max_item_count: MaxItemCountHint,
    ) -> crate::error::Result<ChangeFeedPage> {
        let lease_id = canonical_lease_id(feed_range);
        self.store.verify_poll_not_expired(
            &self.workload_key,
            &self.worker_name,
            &lease_id,
            self.clock.now(),
        );
        self.source
            .poll_range(
                container,
                feed_range,
                mode,
                start_from,
                continuation,
                max_item_count,
            )
            .await
    }

    async fn resolve_overlapping_online_ranges(
        &self,
        container: &ContainerReference,
        feed_range: &FeedRange,
        force_refresh: bool,
    ) -> crate::error::Result<Vec<FeedRange>> {
        self.source
            .resolve_overlapping_online_ranges(container, feed_range, force_refresh)
            .await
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
    /// Last monotonic heartbeat instant observed per `(workload_key, worker_name, lease_id)`
    /// for Invariant 3 expiry-fencing verification (no poll or commit at/after
    /// `last_heartbeat_monotonic + lease_expiration_interval`).
    worker_last_hb: HashMap<(String, String, String), Instant>,
    /// Monotonic/coverage/fencing invariant violation captured inside store hooks so
    /// assertions fail loudly with the exact seed + trace even across background tasks.
    violation: Option<String>,
}

struct FaultInjectingLeaseStore {
    clock: Clock,
    identity: WorkloadIdentity,
    feed_mode: ChangeFeedProcessorMode,
    lease_expiration_interval: Duration,
    inner: Mutex<StoreInner>,
    trace: SimTrace,
    panics_injected: AtomicUsize,
    unknown_committed_injected: AtomicUsize,
    peer_412_injected: AtomicUsize,
    peer_404_injected: AtomicUsize,
    checkpoints_committed: AtomicUsize,
}

impl FaultInjectingLeaseStore {
    fn new(
        seed: u64,
        clock: Clock,
        identity: WorkloadIdentity,
        feed_mode: ChangeFeedProcessorMode,
        lease_expiration_interval: Duration,
        trace: SimTrace,
    ) -> Self {
        Self {
            clock,
            identity,
            feed_mode,
            lease_expiration_interval,
            inner: Mutex::new(StoreInner {
                rng: SplitMix64::new(seed ^ 0x5708_EA02),
                faults_enabled: true,
                records: BTreeMap::new(),
                next_etag: 1,
                durable_epk_lsn: [0; 256],
                durable_lease_lsn: HashMap::new(),
                worker_last_hb: HashMap::new(),
                violation: None,
            }),
            trace,
            panics_injected: AtomicUsize::new(0),
            unknown_committed_injected: AtomicUsize::new(0),
            peer_412_injected: AtomicUsize::new(0),
            peer_404_injected: AtomicUsize::new(0),
            checkpoints_committed: AtomicUsize::new(0),
        }
    }

    /// Synchronously verifies Invariant 1 (Coverage Safety) inside storage
    /// mutations (`.info` create and lease delete) so any transient coverage gap
    /// is caught immediately rather than only between poll ticks.
    fn check_coverage_locked(&self, guard: &mut StoreInner, workload_key: &str, trigger: &str) {
        if !guard
            .records
            .contains_key(&(workload_key.to_owned(), INFO_RECORD_ID.to_owned()))
        {
            return;
        }
        let mut ranges = Vec::new();
        let mut ids = Vec::new();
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
                ids.push(doc.id);
                ranges.push(doc.feed_range);
            }
        }
        if !union_covers_full_keyspace(&ranges) && guard.violation.is_none() {
            guard.violation = Some(format!(
                "INVARIANT 1 VIOLATION (Coverage Safety) synchronously on {trigger}: leases {ids:?} do not cover [\"\", \"FF\")"
            ));
        }
    }

    /// Verifies Invariant 3 expiry fencing on every source poll dispatched by
    /// `worker_name`: no poll may start at or after `last_hb + lease_expiration_interval`.
    fn verify_poll_not_expired(
        &self,
        workload_key: &str,
        worker_name: &str,
        lease_id: &str,
        now: Instant,
    ) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&last_hb) = guard.worker_last_hb.get(&(
            workload_key.to_owned(),
            worker_name.to_owned(),
            lease_id.to_owned(),
        )) {
            if now >= last_hb + self.lease_expiration_interval && guard.violation.is_none() {
                guard.violation = Some(format!(
                    "INVARIANT 3 VIOLATION (Expiry Fencing): worker '{worker_name}' polled lease '{lease_id}' at {:?} >= expiry {:?}",
                    now.saturating_duration_since(last_hb),
                    self.lease_expiration_interval
                ));
            }
        }
    }

    /// Injects a realistic peer `412` takeover/renewal on one owned lease
    /// (preserving `feed_range` and `continuation_token` so Invariants 1 & 2 hold).
    fn inject_peer_412(&self, workload_key: &str, rng: &mut SplitMix64) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let candidates: Vec<(String, LeaseDocument)> = guard
            .records
            .iter()
            .filter(|((wk, id), _)| {
                wk == workload_key && id != INFO_RECORD_ID && id != LOCK_RECORD_ID
            })
            .filter_map(|((_, id), rec)| {
                let raw = LeaseStoreRecord {
                    id: id.clone(),
                    payload: rec.payload.clone(),
                    concurrency_token: rec.etag.clone(),
                };
                match parse_coordination_record(&raw, &self.identity, self.feed_mode) {
                    Ok(CoordinationRecord::Lease(doc))
                        if doc.owner.as_deref().is_some_and(|o| o != "dst-peer-worker") =>
                    {
                        Some((id.clone(), doc))
                    }
                    _ => None,
                }
            })
            .collect();
        if candidates.is_empty() {
            return false;
        }
        let (id, mut doc) = candidates[rng.gen_range(candidates.len())].clone();
        doc.owner = Some("dst-peer-worker".to_owned());
        doc.last_heartbeat_at = Some(format_rfc3339_utc(self.clock.utc_now()));
        let Ok(payload) = CoordinationRecord::Lease(doc).to_json_bytes() else {
            return false;
        };
        let etag = format!("e{}", guard.next_etag);
        guard.next_etag += 1;
        guard.records.insert(
            (workload_key.to_owned(), id.clone()),
            StoredRecord { payload, etag },
        );
        self.peer_412_injected.fetch_add(1, Ordering::SeqCst);
        self.trace
            .record(format!("peer.412: stole lease '{id}' as dst-peer-worker"));
        true
    }

    /// Injects a realistic peer `404` mutation by splitting one owned lease into
    /// two children (inheriting its continuation token) and deleting the parent,
    /// preserving Invariant 1 & Invariant 2 synchronously at every step.
    fn inject_peer_404(&self, workload_key: &str, rng: &mut SplitMix64) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !guard
            .records
            .contains_key(&(workload_key.to_owned(), INFO_RECORD_ID.to_owned()))
        {
            return false;
        }
        let all_leases: Vec<(String, LeaseDocument)> = guard
            .records
            .iter()
            .filter(|((wk, id), _)| {
                wk == workload_key && id != INFO_RECORD_ID && id != LOCK_RECORD_ID
            })
            .filter_map(|((_, id), rec)| {
                let raw = LeaseStoreRecord {
                    id: id.clone(),
                    payload: rec.payload.clone(),
                    concurrency_token: rec.etag.clone(),
                };
                match parse_coordination_record(&raw, &self.identity, self.feed_mode) {
                    Ok(CoordinationRecord::Lease(doc)) => Some((id.clone(), doc)),
                    _ => None,
                }
            })
            .collect();
        // Only split a non-overlapping leaf lease (never an already-superseded split
        // parent whose existing children may already have advanced past the parent).
        let candidates: Vec<(String, LeaseDocument, u16, u16)> = all_leases
            .iter()
            .filter(|(id, doc)| {
                doc.owner.is_some()
                    && !all_leases.iter().any(|(other_id, other_doc)| {
                        other_id != id && other_doc.feed_range.overlaps(&doc.feed_range)
                    })
            })
            .filter_map(|(id, doc)| {
                let (min, max) = range_to_grid(&doc.feed_range);
                let mid = min + (max - min) / 2;
                if (max - min) >= 8 && mid != 255 {
                    Some((id.clone(), doc.clone(), min, max))
                } else {
                    None
                }
            })
            .collect();
        if candidates.is_empty() {
            return false;
        }
        let (parent_id, parent_doc, min, max) = candidates[rng.gen_range(candidates.len())].clone();
        let mid = min + (max - min) / 2;
        let left_range = grid_range(min, mid);
        let right_range = grid_range(mid, max);
        let left_id = canonical_lease_id(&left_range);
        let right_id = canonical_lease_id(&right_range);
        if guard
            .records
            .contains_key(&(workload_key.to_owned(), left_id.clone()))
            || guard
                .records
                .contains_key(&(workload_key.to_owned(), right_id.clone()))
        {
            return false;
        }

        for (child_id, child_range) in [(&left_id, left_range), (&right_id, right_range)] {
            let child_doc = LeaseDocument {
                id: child_id.clone(),
                workload_identity: parent_doc.workload_identity.clone(),
                feed_mode: parent_doc.feed_mode,
                feed_range: child_range,
                owner: None,
                owner_instance_id: None,
                splitting: false,
                continuation_token: parent_doc.continuation_token.clone(),
                last_heartbeat_at: None,
                processed_at: parent_doc.processed_at.clone(),
            };
            let Ok(payload) = CoordinationRecord::Lease(child_doc).to_json_bytes() else {
                return false;
            };
            let etag = format!("e{}", guard.next_etag);
            guard.next_etag += 1;
            self.verify_and_record_durable_progress(&mut guard, child_id, &etag, &payload, true);
            guard.records.insert(
                (workload_key.to_owned(), child_id.clone()),
                StoredRecord { payload, etag },
            );
        }

        guard
            .records
            .remove(&(workload_key.to_owned(), parent_id.clone()));
        self.check_coverage_locked(&mut guard, workload_key, &format!("peer_404({parent_id})"));
        self.peer_404_injected.fetch_add(1, Ordering::SeqCst);
        self.trace.record(format!(
            "peer.404: split-deleted lease '{parent_id}' -> '{left_id}', '{right_id}'"
        ));
        true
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
            if id == INFO_RECORD_ID {
                self.check_coverage_locked(&mut guard, workload_key, "create(.info)");
            }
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
        let dispatch_at = self.clock.now();
        self.maybe_inject_jitter().await;
        if let Some(err) = self.maybe_pre_mutation_fault("replace") {
            return Err(err);
        }
        let new_etag = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let key = (workload_key.to_owned(), id.to_owned());
            let Some(existing) = guard.records.get(&key).cloned() else {
                return Ok(ConditionalOutcome::NotFound);
            };
            if existing.etag != expected_concurrency_token {
                return Ok(ConditionalOutcome::ConcurrencyMismatch);
            }
            let etag = format!("e{}", guard.next_etag);
            guard.next_etag += 1;

            let old_parsed = parse_coordination_record(
                &LeaseStoreRecord {
                    id: id.to_owned(),
                    payload: existing.payload.clone(),
                    concurrency_token: existing.etag.clone(),
                },
                &self.identity,
                self.feed_mode,
            )
            .ok();
            let new_parsed = parse_coordination_record(
                &LeaseStoreRecord {
                    id: id.to_owned(),
                    payload: payload.to_vec(),
                    concurrency_token: etag.clone(),
                },
                &self.identity,
                self.feed_mode,
            )
            .ok();

            if let (
                Some(CoordinationRecord::Lease(old_doc)),
                Some(CoordinationRecord::Lease(new_doc)),
            ) = (old_parsed, new_parsed)
            {
                let continuation_changed = old_doc.continuation_token != new_doc.continuation_token;
                if continuation_changed {
                    self.checkpoints_committed.fetch_add(1, Ordering::SeqCst);
                }
                // Expiry fencing: a continuation-advancing checkpoint commit (or same-owner
                // release) must never be dispatched at or after last_hb + lease_expiration_interval.
                // Expired interrupted-split fence clearing (`splitting: true -> false`, `owner: None`)
                // is legitimately executed by a peer strictly AFTER expiration.
                if let Some(owner) = old_doc.owner.as_deref() {
                    let is_expired_fence_clear =
                        old_doc.splitting && !new_doc.splitting && new_doc.owner.is_none();
                    let is_same_instance = new_doc.owner_instance_id == old_doc.owner_instance_id;
                    let is_same_owner_checkpoint = new_doc.owner.as_deref() == Some(owner)
                        && is_same_instance
                        && continuation_changed;
                    let is_release = new_doc.owner.is_none() && !is_expired_fence_clear;
                    if is_same_owner_checkpoint || is_release {
                        if let Some(&last_hb) = guard.worker_last_hb.get(&(
                            workload_key.to_owned(),
                            owner.to_owned(),
                            id.to_owned(),
                        )) {
                            if dispatch_at >= last_hb + self.lease_expiration_interval
                                && guard.violation.is_none()
                            {
                                guard.violation = Some(format!(
                                    "INVARIANT 3 VIOLATION (Expiry Fencing): worker '{owner}' dispatched replace (checkpoint={is_same_owner_checkpoint}, release={is_release}) on lease '{id}' at {:?} >= expiry {:?}",
                                    dispatch_at.saturating_duration_since(last_hb),
                                    self.lease_expiration_interval
                                ));
                            }
                        }
                    }
                }
                let commit_now = self.clock.now();
                match new_doc.owner {
                    Some(new_owner) => {
                        guard.worker_last_hb.insert(
                            (workload_key.to_owned(), new_owner, id.to_owned()),
                            commit_now,
                        );
                    }
                    None => {
                        if let Some(old_owner) = old_doc.owner {
                            guard.worker_last_hb.remove(&(
                                workload_key.to_owned(),
                                old_owner,
                                id.to_owned(),
                            ));
                        }
                    }
                }
            }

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
            let Some(existing) = guard.records.get(&key).cloned() else {
                return Ok(ConditionalOutcome::NotFound);
            };
            if existing.etag != expected_concurrency_token {
                return Ok(ConditionalOutcome::ConcurrencyMismatch);
            }
            if let Ok(CoordinationRecord::Lease(old_doc)) = parse_coordination_record(
                &LeaseStoreRecord {
                    id: id.to_owned(),
                    payload: existing.payload.clone(),
                    concurrency_token: existing.etag.clone(),
                },
                &self.identity,
                self.feed_mode,
            ) {
                if let Some(owner) = old_doc.owner {
                    guard
                        .worker_last_hb
                        .remove(&(workload_key.to_owned(), owner, id.to_owned()));
                }
            }
            guard.records.remove(&key);
            if id != LOCK_RECORD_ID && id != INFO_RECORD_ID {
                self.check_coverage_locked(&mut guard, workload_key, &format!("delete({id})"));
            }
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

/// Returns `true` iff `leases` form an exact, pairwise-disjoint tiling of
/// `["", "FF")` with zero gaps and zero overlaps.
fn ranges_are_exact_disjoint_tiling(leases: &[LeaseDocument]) -> bool {
    if leases.is_empty() {
        return false;
    }
    let mut intervals: Vec<(u16, u16)> = leases
        .iter()
        .map(|l| range_to_grid(&l.feed_range))
        .collect();
    intervals.sort_unstable();
    intervals[0].0 == 0
        && intervals.last().is_some_and(|&(_, max)| max == 256)
        && intervals.iter().all(|&(min, max)| min < max)
        && intervals.windows(2).all(|w| w[0].1 == w[1].0)
}

fn assert_continuous_invariants(
    seed: u64,
    workload_key: &str,
    store: &FaultInjectingLeaseStore,
    in_flight_callbacks: &Mutex<HashSet<String>>,
    host_violation: &Mutex<Option<String>>,
    trace: &SimTrace,
) {
    // Invariant 1/2/3 violations flagged synchronously inside store or source hooks.
    if let Some(violation) = store.take_violation() {
        panic!(
            "DST seed {seed} failed!\n{violation}\nReplay with: CFP_SIM_SEED={seed}\nTrace:\n  {}",
            trace.dump()
        );
    }

    // Invariant 3 violations flagged from concurrent host callback tasks.
    if let Some(violation) = host_violation
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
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

const DST_LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(4);
const DST_LEASE_EXPIRATION_INTERVAL: Duration = Duration::from_secs(14);

#[derive(Clone, Debug)]
struct SeedOptions {
    seed: u64,
    feed_mode: ChangeFeedProcessorMode,
    deferred: bool,
    force_restart: bool,
    force_split_and_merge: bool,
    force_slow_callback: bool,
    force_mid_bootstrap_cancel: bool,
}

#[derive(Default, Debug)]
struct SimulationStats {
    batches_acked: u64,
    slow_callback_completed: bool,
    panics_injected: usize,
    unknown_committed_injected: usize,
    pkranges_429_injected: usize,
    peer_412_injected: usize,
    peer_404_injected: usize,
    decode_failures_injected: usize,
    checkpoints_committed: usize,
    avad_creates: usize,
    avad_replaces: usize,
    avad_deletes: usize,
}

impl SimulationStats {
    fn accumulate(&mut self, other: &SimulationStats) {
        self.batches_acked += other.batches_acked;
        self.slow_callback_completed |= other.slow_callback_completed;
        self.panics_injected += other.panics_injected;
        self.unknown_committed_injected += other.unknown_committed_injected;
        self.pkranges_429_injected += other.pkranges_429_injected;
        self.peer_412_injected += other.peer_412_injected;
        self.peer_404_injected += other.peer_404_injected;
        self.decode_failures_injected += other.decode_failures_injected;
        self.checkpoints_committed += other.checkpoints_committed;
        self.avad_creates += other.avad_creates;
        self.avad_replaces += other.avad_replaces;
        self.avad_deletes += other.avad_deletes;
    }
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

fn build_dst_config_for_worker(
    worker_name: &str,
    rng: &mut SplitMix64,
    opts: &SeedOptions,
    reverify_on_restart: bool,
) -> ChangeFeedProcessorConfig {
    let mut cfg = ChangeFeedProcessorConfig::new("dst-workload", worker_name, opts.feed_mode);
    cfg.start_from = match opts.feed_mode {
        ChangeFeedProcessorMode::LatestVersion => ChangeFeedStartFrom::Beginning,
        ChangeFeedProcessorMode::AllVersionsAndDeletes => ChangeFeedStartFrom::Now,
    };
    cfg.checkpoint_policy = if opts.deferred {
        // Short Deferred max_interval (3..=5s) so periodic Deferred flushes
        // execute repeatedly during active Phase 1 chaos faults.
        ChangeFeedCheckpointPolicy::Deferred {
            max_interval: Duration::from_secs(3 + (rng.gen_range(3) as u64)),
        }
    } else {
        ChangeFeedCheckpointPolicy::Eager
    };
    cfg.max_item_count =
        MaxItemCountHint::Limit(NonZeroU32::new(2 + (rng.gen_range(4) as u32)).unwrap());
    cfg.feed_poll_delay = Duration::from_millis(500);
    cfg.lease_renew_interval = DST_LEASE_RENEW_INTERVAL;
    cfg.lease_expiration_interval = DST_LEASE_EXPIRATION_INTERVAL;
    cfg.lease_verification_enabled_on_restart = reverify_on_restart;
    cfg.poller_count = 1 + rng.gen_range(4);
    cfg
}

async fn yield_sim_step() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    if tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::MultiThread
    {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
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
    let is_mt = tokio::runtime::Handle::current().runtime_flavor()
        == tokio::runtime::RuntimeFlavor::MultiThread;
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
        if is_mt {
            let pace = tokio::time::sleep(Duration::from_millis(1));
            pin_mut!(pace);
            match future::select(&mut fut, pace).await {
                Either::Left((val, _)) => return Some(val),
                Either::Right(((), _)) => {}
            }
        }
        clock.advance(tick_duration);
    }
    None
}

/// Starts `runtime` under active fault injection using virtual clock ticks.
///
/// Retries bounded `Err` results caused by injected lease-store panics or
/// ambiguous `Unknown` mutations, but FAILS LOUDLY if `start()` ever hangs /
/// times out instead of silencing faults.
async fn start_runtime_with_clock(
    runtime: &DriverProcessorRuntime,
    clock: &Clock,
    trace: &SimTrace,
    seed: u64,
    label: &str,
) {
    let mut last_err = None;
    for attempt in 0..16 {
        // 400 * 250ms = 100s virtual budget (> 60s orphaned .lock takeover + retries).
        match drive_with_clock(runtime.start(), clock, Duration::from_millis(250), 400).await {
            Some(Ok(())) => return,
            Some(Err(err)) => {
                trace.record(format!(
                    "chaos: {label} start attempt {attempt} failed with injected fault: {err}"
                ));
                last_err = Some(err);
                let stop_res =
                    drive_with_clock(runtime.stop(), clock, Duration::from_millis(250), 200).await;
                assert!(
                    stop_res.is_some(),
                    "DST seed {seed} ({label}) stop() timed out after failed start!\nReplay with: CFP_SIM_SEED={seed}\nTrace:\n  {}",
                    trace.dump()
                );
                clock.advance(Duration::from_secs(1));
            }
            None => {
                panic!(
                    "DST seed {seed} ({label}) start() TIMED OUT / HUNG on attempt {attempt} (never silencing faults)!\nReplay with: CFP_SIM_SEED={seed}\nTrace:\n  {}",
                    trace.dump()
                );
            }
        }
    }
    panic!(
        "DST seed {seed} ({label}) failed to start after 16 faulted attempts (last_err={last_err:?})!\nReplay with: CFP_SIM_SEED={seed}\nTrace:\n  {}",
        trace.dump()
    );
}

struct HostConsumerParams {
    runtime: Arc<DriverProcessorRuntime>,
    feed_mode: ChangeFeedProcessorMode,
    pre_start_max_lsn: u64,
    delivered: Arc<Mutex<BTreeSet<u64>>>,
    acked_set: Arc<Mutex<BTreeSet<u64>>>,
    in_flight: Arc<Mutex<HashSet<String>>>,
    host_violation: Arc<Mutex<Option<String>>>,
    clock: Clock,
    trace: SimTrace,
    seed: u64,
    force_slow: bool,
    slow_started: Arc<AtomicBool>,
    slow_completed: Arc<AtomicBool>,
    batches_acked: Arc<AtomicU64>,
    decode_failures_injected: Arc<AtomicUsize>,
    avad_creates: Arc<AtomicUsize>,
    avad_replaces: Arc<AtomicUsize>,
    avad_deletes: Arc<AtomicUsize>,
    faults_active: Arc<AtomicBool>,
}

/// Spawns a host consumer that dispatches each pulled batch into its own
/// concurrent task so `in_flight_callbacks` non-vacuously catches any duplicate
/// per-lease callback overlapping in flight (Invariant 3).
fn spawn_host_consumer(params: HostConsumerParams) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut host_rng = SplitMix64::new(params.seed ^ 0x4057_C0DE);
        let mut batch_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

        while let Some(batch) = params.runtime.next_batch().await {
            // Reap already-finished batch tasks so the handle vector stays bounded.
            batch_tasks.retain(|h| !h.is_finished());

            let chaos_on = params.faults_active.load(Ordering::SeqCst);
            let do_slow =
                chaos_on && params.force_slow && !params.slow_started.swap(true, Ordering::SeqCst);
            let do_decode_fail = !do_slow && chaos_on && host_rng.chance(1, 14);
            let do_handler_err = !do_slow && !do_decode_fail && chaos_on && host_rng.chance(1, 10);

            let feed_mode = params.feed_mode;
            let pre_start_max_lsn = params.pre_start_max_lsn;
            let delivered = Arc::clone(&params.delivered);
            let acked_set = Arc::clone(&params.acked_set);
            let in_flight = Arc::clone(&params.in_flight);
            let host_violation = Arc::clone(&params.host_violation);
            let host_clock = params.clock.clone();
            let host_trace = params.trace.clone();
            let slow_completed = Arc::clone(&params.slow_completed);
            let acked = Arc::clone(&params.batches_acked);
            let decode_failures = Arc::clone(&params.decode_failures_injected);
            let avad_creates = Arc::clone(&params.avad_creates);
            let avad_replaces = Arc::clone(&params.avad_replaces);
            let avad_deletes = Arc::clone(&params.avad_deletes);
            let faults_active = Arc::clone(&params.faults_active);
            let host_seed = params.seed;

            let task = tokio::spawn(async move {
                let lease_id = batch.lease_token.clone();

                // Invariant 3 (non-vacuous): NO lease may ever have 2 concurrent
                // callbacks in flight at the same instant!
                let inserted = {
                    let mut active = in_flight.lock().unwrap_or_else(|e| e.into_inner());
                    active.insert(lease_id.clone())
                };
                if !inserted {
                    let mut v = host_violation.lock().unwrap_or_else(|e| e.into_inner());
                    if v.is_none() {
                        *v = Some(format!(
                            "INVARIANT 3 VIOLATION (Single-Owner): concurrent callbacks in flight on lease '{lease_id}'!"
                        ));
                    }
                    panic!(
                        "DST seed {host_seed} failed INVARIANT 3 (Single-Owner): concurrent callbacks on lease '{lease_id}'!"
                    );
                }

                // Read diagnostics & items so production fields are genuinely exercised.
                let _diag_activity = batch.diagnostics.activity_id().to_string();

                if do_decode_fail {
                    decode_failures.fetch_add(1, Ordering::SeqCst);
                    host_trace.record(format!("host.decode_fail({lease_id})"));
                    in_flight
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&lease_id);
                    batch.ack_handle.abandon_with_failure(
                        "decode_item",
                        None,
                        None,
                        Some(_diag_activity),
                        false,
                        "dst simulated malformed JSON item".to_owned(),
                    );
                    return;
                }

                let mut parsed_lsn_values = Vec::with_capacity(batch.items.len());
                let mut batch_creates = 0usize;
                let mut batch_replaces = 0usize;
                let mut batch_deletes = 0usize;
                for raw in &batch.items {
                    let v: serde_json::Value =
                        serde_json::from_slice(raw).expect("valid simulated item json");
                    match feed_mode {
                        ChangeFeedProcessorMode::LatestVersion => {
                            parsed_lsn_values.push(v["lsn"].as_u64().expect("item lsn"));
                        }
                        ChangeFeedProcessorMode::AllVersionsAndDeletes => {
                            let metadata = v["metadata"]
                                .as_object()
                                .expect("AVAD envelope must carry metadata object");
                            let op = metadata
                                .get("operationType")
                                .and_then(|o| o.as_str())
                                .expect("AVAD metadata must carry operationType");
                            let lsn = metadata
                                .get("lsn")
                                .and_then(|n| n.as_u64())
                                .expect("AVAD metadata must carry lsn");
                            if lsn <= pre_start_max_lsn {
                                let mut viol =
                                    host_violation.lock().unwrap_or_else(|e| e.into_inner());
                                if viol.is_none() {
                                    *viol = Some(format!(
                                        "AVAD StartFrom::Now VIOLATION: pre-start LSN {lsn} <= {pre_start_max_lsn} delivered on lease '{lease_id}'!"
                                    ));
                                }
                            }
                            match op {
                                "create" => {
                                    assert!(v["current"]["id"].as_str().is_some());
                                    assert_eq!(v["current"]["lsn"].as_u64(), Some(lsn));
                                    batch_creates += 1;
                                }
                                "replace" => {
                                    assert!(v["current"]["id"].as_str().is_some());
                                    assert_eq!(v["current"]["lsn"].as_u64(), Some(lsn));
                                    batch_replaces += 1;
                                }
                                "delete" => {
                                    assert_eq!(v["current"], serde_json::json!({}));
                                    assert!(metadata.get("id").and_then(|s| s.as_str()).is_some());
                                    batch_deletes += 1;
                                }
                                other => panic!(
                                    "DST seed {host_seed}: unexpected AVAD operationType '{other}'"
                                ),
                            }
                            parsed_lsn_values.push(lsn);
                        }
                    }
                }

                // Exercise slow callback exceeding lease_renew_interval (4s -> 6s sleep)
                // so heartbeats must keep renewing concurrently without losing lease!
                if do_slow {
                    host_trace.record(format!("host.slow_callback({lease_id}): 6s"));
                    host_clock.sleep(Duration::from_secs(6)).await;
                    slow_completed.store(true, Ordering::SeqCst);
                }

                // Release callback-occupancy right BEFORE ack/abandon signals completion
                // and re-enqueues the lease into PollQueue.
                in_flight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&lease_id);

                if do_handler_err {
                    host_trace.record(format!("host.abandon({lease_id})"));
                    batch.ack_handle.abandon_with_failure(
                        "user_handler",
                        Some(500),
                        None,
                        None,
                        true,
                        "dst simulated handler error".to_owned(),
                    );
                } else {
                    {
                        let mut set = delivered.lock().unwrap_or_else(|e| e.into_inner());
                        for &lsn in &parsed_lsn_values {
                            set.insert(lsn);
                        }
                    }
                    avad_creates.fetch_add(batch_creates, Ordering::SeqCst);
                    avad_replaces.fetch_add(batch_replaces, Ordering::SeqCst);
                    avad_deletes.fetch_add(batch_deletes, Ordering::SeqCst);
                    batch.ack_handle.ack(Duration::from_millis(5)).await;
                    if !faults_active.load(Ordering::SeqCst) {
                        let mut set = acked_set.lock().unwrap_or_else(|e| e.into_inner());
                        for lsn in parsed_lsn_values {
                            set.insert(lsn);
                        }
                    }
                    acked.fetch_add(1, Ordering::SeqCst);
                }
            });
            batch_tasks.push(task);
        }

        for task in batch_tasks {
            if let Err(join_err) = task.await {
                let mut v = params
                    .host_violation
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if v.is_none() {
                    *v = Some(format!("host batch task panicked: {join_err}"));
                }
            }
        }
    })
}

async fn run_simulation_seed(opts: SeedOptions) -> SimulationStats {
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
        opts.feed_mode,
        DST_LEASE_EXPIRATION_INTERVAL,
        trace.clone(),
    ));
    let worker_source = Arc::new(WorkerScopedSource {
        worker_name: "dst-worker-1".to_owned(),
        workload_key: workload_key.clone(),
        clock: clock.clone(),
        source: Arc::clone(&source),
        store: Arc::clone(&store),
    });

    // Seed initial committed writes. For AVAD (`StartFrom::Now`), these are
    // pre-start items that MUST be skipped once the initial Now baseline settles.
    let pre_start_max_lsn = match opts.feed_mode {
        ChangeFeedProcessorMode::LatestVersion => {
            source.write_items(4 + rng.gen_range(6), &mut rng);
            0
        }
        ChangeFeedProcessorMode::AllVersionsAndDeletes => {
            source.write_avad_events(4 + rng.gen_range(4), &mut rng);
            source.total_committed_items()
        }
    };

    let cfg = build_dst_config_for_worker("dst-worker-1", &mut rng, &opts, false);
    let mut runtime = Arc::new(
        DriverProcessorRuntime::new(
            cfg.clone(),
            container.clone(),
            store.clone(),
            worker_source.clone(),
            worker_source.clone(),
            clock.clone(),
        )
        .expect("valid dst config"),
    );

    // Track delivered & acknowledged LSNs (Invariant 2) and concurrent callbacks per lease (Invariant 3).
    let delivered_lsn_set: Arc<Mutex<BTreeSet<u64>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let acked_lsn_set: Arc<Mutex<BTreeSet<u64>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let in_flight_callbacks: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let host_violation: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let slow_callback_started = Arc::new(AtomicBool::new(false));
    let slow_callback_completed = Arc::new(AtomicBool::new(false));
    let batches_acked = Arc::new(AtomicU64::new(0));
    let decode_failures_injected = Arc::new(AtomicUsize::new(0));
    let avad_creates = Arc::new(AtomicUsize::new(0));
    let avad_replaces = Arc::new(AtomicUsize::new(0));
    let avad_deletes = Arc::new(AtomicUsize::new(0));

    // Exercise intentional mid-bootstrap stop/drop + clean recovery on selected seeds.
    if opts.force_mid_bootstrap_cancel {
        trace.record("lifecycle.mid_bootstrap_cancel: dropping start() partway through bootstrap");
        {
            let start_fut = runtime.start();
            pin_mut!(start_fut);
            for _ in 0..3 {
                let yield_fut = tokio::task::yield_now();
                pin_mut!(yield_fut);
                if matches!(
                    future::select(&mut start_fut, yield_fut).await,
                    Either::Left(_)
                ) {
                    break;
                }
                clock.advance(Duration::from_millis(10));
            }
        }
        let stop_res =
            drive_with_clock(runtime.stop(), &clock, Duration::from_millis(250), 200).await;
        assert!(
            stop_res.is_some(),
            "DST seed {seed} stop() after mid-bootstrap drop timed out!\nTrace:\n  {}",
            trace.dump()
        );
        assert_eq!(runtime.status().state, ProcessorState::Stopped);
        assert_continuous_invariants(
            seed,
            &workload_key,
            &store,
            &in_flight_callbacks,
            &host_violation,
            &trace,
        );
    }

    start_runtime_with_clock(&runtime, &clock, &trace, seed, "initial").await;

    let faults_active = Arc::new(AtomicBool::new(true));
    let mut host_handle = spawn_host_consumer(HostConsumerParams {
        runtime: Arc::clone(&runtime),
        feed_mode: opts.feed_mode,
        pre_start_max_lsn,
        delivered: Arc::clone(&delivered_lsn_set),
        acked_set: Arc::clone(&acked_lsn_set),
        in_flight: Arc::clone(&in_flight_callbacks),
        host_violation: Arc::clone(&host_violation),
        clock: clock.clone(),
        trace: trace.clone(),
        seed,
        force_slow: opts.force_slow_callback,
        slow_started: Arc::clone(&slow_callback_started),
        slow_completed: Arc::clone(&slow_callback_completed),
        batches_acked: Arc::clone(&batches_acked),
        decode_failures_injected: Arc::clone(&decode_failures_injected),
        avad_creates: Arc::clone(&avad_creates),
        avad_replaces: Arc::clone(&avad_replaces),
        avad_deletes: Arc::clone(&avad_deletes),
        faults_active: Arc::clone(&faults_active),
    });

    // For AVAD (`StartFrom::Now`), allow initial leases to establish their
    // persisted baseline `Now` continuation at `pre_start_max_lsn` before
    // emitting post-start events so every post-start Create/Replace/Delete is
    // deterministically expected and every pre-start item is strictly skipped.
    if opts.feed_mode == ChangeFeedProcessorMode::AllVersionsAndDeletes {
        let mut baseline_settled = false;
        for _ in 0..200 {
            let (_, leases) = store.snapshot_leases(&workload_key);
            if !leases.is_empty() && leases.iter().all(|l| l.continuation_token.is_some()) {
                baseline_settled = true;
                break;
            }
            clock.advance(Duration::from_millis(500));
            yield_sim_step().await;
            assert_continuous_invariants(
                seed,
                &workload_key,
                &store,
                &in_flight_callbacks,
                &host_violation,
                &trace,
            );
        }
        assert!(
            baseline_settled,
            "DST seed {seed}: AVAD StartFrom::Now baseline did not settle!\nReplay with: CFP_SIM_SEED={seed}\nTrace:\n  {}",
            trace.dump()
        );
        source.write_avad_lifecycle_trio(&mut rng);
    }

    // Phase 1: Extended chaos window (~28s virtual time > Deferred max_interval &
    // lease_expiration_interval) so periodic Deferred flushes, peer 412/404s,
    // splits, merges, UTC jumps, decode failures, and restarts all fire under active faults.
    let chaos_steps = 26usize;
    let mut did_split = false;
    let mut did_merge = false;
    let mut did_restart = false;

    for step in 0..chaos_steps {
        let dt_ms = 500 + (rng.gen_range(1200) as u64);
        clock.advance(Duration::from_millis(dt_ms));
        yield_sim_step().await;
        for _ in 0..8 {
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
            let count = 1 + rng.gen_range(4);
            match opts.feed_mode {
                ChangeFeedProcessorMode::LatestVersion => {
                    source.write_items(count, &mut rng);
                }
                ChangeFeedProcessorMode::AllVersionsAndDeletes => {
                    source.write_avad_events(count, &mut rng);
                }
            }
        }

        // Inject peer 412 takeover / renewal mutations.
        if rng.chance(1, 8) {
            store.inject_peer_412(&workload_key, &mut rng);
        }

        // Inject realistic peer 404 split-deletes (preserving Invariants 1 & 2).
        if rng.chance(1, 14) {
            store.inject_peer_404(&workload_key, &mut rng);
        }

        // Trigger 2-way or 4-way splits (including nested splits).
        if (opts.force_split_and_merge && !did_split && step == 4) || rng.chance(1, 7) {
            let ways = if rng.chance(1, 3) { 4 } else { 2 };
            if source.split_partition(ways, &mut rng) {
                did_split = true;
            }
        }

        // Trigger physical merges.
        if (opts.force_split_and_merge && !did_merge && step == 11) || rng.chance(1, 8) {
            if source.merge_adjacent_partitions(&mut rng) {
                did_merge = true;
            }
        }

        // Random stop() -> start() restart mid-run / mid-Deferred / mid-split.
        if (opts.force_restart && !did_restart && step == 15) || (!did_restart && rng.chance(1, 14))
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

            assert_continuous_invariants(
                seed,
                &workload_key,
                &store,
                &in_flight_callbacks,
                &host_violation,
                &trace,
            );

            let reverify = rng.chance(1, 2);
            let next_cfg = build_dst_config_for_worker("dst-worker-1", &mut rng, &opts, reverify);
            runtime = Arc::new(
                DriverProcessorRuntime::new(
                    next_cfg,
                    container.clone(),
                    store.clone(),
                    worker_source.clone(),
                    worker_source.clone(),
                    clock.clone(),
                )
                .expect("valid restart config"),
            );
            trace.record(format!("lifecycle.restart: starting (reverify={reverify})"));
            start_runtime_with_clock(&runtime, &clock, &trace, seed, "restart").await;

            host_handle = spawn_host_consumer(HostConsumerParams {
                runtime: Arc::clone(&runtime),
                feed_mode: opts.feed_mode,
                pre_start_max_lsn,
                delivered: Arc::clone(&delivered_lsn_set),
                acked_set: Arc::clone(&acked_lsn_set),
                in_flight: Arc::clone(&in_flight_callbacks),
                host_violation: Arc::clone(&host_violation),
                clock: clock.clone(),
                trace: trace.clone(),
                seed: seed.wrapping_add(1),
                force_slow: opts.force_slow_callback,
                slow_started: Arc::clone(&slow_callback_started),
                slow_completed: Arc::clone(&slow_callback_completed),
                batches_acked: Arc::clone(&batches_acked),
                decode_failures_injected: Arc::clone(&decode_failures_injected),
                avad_creates: Arc::clone(&avad_creates),
                avad_replaces: Arc::clone(&avad_replaces),
                avad_deletes: Arc::clone(&avad_deletes),
                faults_active: Arc::clone(&faults_active),
            });
        }

        let _ = runtime.drain_notifications();
        assert_continuous_invariants(
            seed,
            &workload_key,
            &store,
            &in_flight_callbacks,
            &host_violation,
            &trace,
        );
    }

    // Ensure a forced slow callback gets a chance to start and finish while
    // faults are still active (important on multi-thread runtimes where the
    // driver loop can outrun spawned consumer tasks).
    if opts.force_slow_callback && !slow_callback_completed.load(Ordering::SeqCst) {
        match opts.feed_mode {
            ChangeFeedProcessorMode::LatestVersion => {
                source.write_items(2, &mut rng);
            }
            ChangeFeedProcessorMode::AllVersionsAndDeletes => {
                source.write_avad_events(2, &mut rng);
            }
        }
        for _ in 0..80 {
            if slow_callback_completed.load(Ordering::SeqCst) {
                break;
            }
            clock.advance(Duration::from_millis(500));
            yield_sim_step().await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert_continuous_invariants(
                seed,
                &workload_key,
                &store,
                &in_flight_callbacks,
                &host_violation,
                &trace,
            );
        }
    }

    // Phase 2: Quiescence Convergence Liveness (Invariant 4).
    // Pause all faults, write one final wave of items, advance FakeClock, and
    // verify full convergence: every partition owned, pairwise-disjoint tiling,
    // zero wedged leases, lag == 0!
    faults_active.store(false, Ordering::SeqCst);
    store.set_faults_enabled(false);
    source.set_faults_enabled(false);
    match opts.feed_mode {
        ChangeFeedProcessorMode::LatestVersion => {
            source.write_items(3, &mut rng);
        }
        ChangeFeedProcessorMode::AllVersionsAndDeletes => {
            source.write_avad_events(3, &mut rng);
        }
    }
    trace.record("quiescence: faults paused, waiting for convergence");

    let expected_total = source.total_committed_items();
    let expected_delivered_count = expected_total.saturating_sub(pre_start_max_lsn);
    let mut converged = false;

    for _ in 0..400 {
        clock.advance(Duration::from_secs(1));
        yield_sim_step().await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_continuous_invariants(
            seed,
            &workload_key,
            &store,
            &in_flight_callbacks,
            &host_violation,
            &trace,
        );

        let snap = runtime.status();
        let (_, leases) = store.snapshot_leases(&workload_key);
        let active_phys = source.active_physical_ranges();

        let no_unsplit_parents = leases.iter().all(|l| {
            let (lease_min, lease_max) = range_to_grid(&l.feed_range);
            active_phys
                .iter()
                .filter(|&&(phys_min, phys_max)| phys_min < lease_max && phys_max > lease_min)
                .count()
                == 1
        });
        let exact_disjoint_tiling = ranges_are_exact_disjoint_tiling(&leases);
        let all_owned = !leases.is_empty()
            && snap.owned_lease_count == leases.len()
            && snap.total_leases_seen == leases.len()
            && leases
                .iter()
                .all(|l| l.owner.as_deref() == Some("dst-worker-1"));
        let all_idle = snap.buffered_batches == 0
            && in_flight_callbacks.lock().unwrap().is_empty()
            && snap.leases.iter().all(|l| {
                matches!(
                    l.activity,
                    crate::change_feed::processor::config::LeaseActivity::Idle
                )
            });
        let all_delivered =
            delivered_lsn_set.lock().unwrap().len() as u64 == expected_delivered_count;
        let all_caught_up = source.every_lease_caught_up_at_304(&leases);
        let final_wave_acked = {
            let set = acked_lsn_set.lock().unwrap();
            (expected_total.saturating_sub(2)..=expected_total)
                .all(|lsn| lsn <= pre_start_max_lsn || set.contains(&lsn))
        };

        if no_unsplit_parents
            && exact_disjoint_tiling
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
             owned={}/{} total_seen={} disjoint={} leases={:?} phys={:?} delivered={}/{}\n\
             Replay with: CFP_SIM_SEED={seed}\nTrace:\n  {}",
            snap.owned_lease_count,
            leases.len(),
            snap.total_leases_seen,
            ranges_are_exact_disjoint_tiling(&leases),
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
    assert_continuous_invariants(
        seed,
        &workload_key,
        &store,
        &in_flight_callbacks,
        &host_violation,
        &trace,
    );

    // Final storage checks: exact pairwise-disjoint tiling, every lease released
    // (`owner == None`), and caught up to its partition's latest committed LSN (`lag == 0`)!
    let (_, final_leases) = store.snapshot_leases(&workload_key);
    assert!(
        ranges_are_exact_disjoint_tiling(&final_leases),
        "DST seed {seed}: final leases are not pairwise disjoint exact tiling: {:?}",
        final_leases.iter().map(|l| &l.id).collect::<Vec<_>>()
    );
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

    // Verify every post-start committed item (pre_start_max_lsn+1)..=expected_total
    // was delivered at least once and zero pre-start items leaked past StartFrom::Now.
    let delivered = delivered_lsn_set.lock().unwrap();
    for pre_lsn in 1..=pre_start_max_lsn {
        assert!(
            !delivered.contains(&pre_lsn),
            "DST seed {seed}: pre-start item LSN {pre_lsn} leaked past AVAD StartFrom::Now!"
        );
    }
    for lsn in (pre_start_max_lsn + 1)..=expected_total {
        assert!(
            delivered.contains(&lsn),
            "DST seed {seed}: committed item LSN {lsn} was NEVER delivered!"
        );
    }

    let stats = SimulationStats {
        batches_acked: batches_acked.load(Ordering::SeqCst),
        slow_callback_completed: slow_callback_completed.load(Ordering::SeqCst),
        panics_injected: store.panics_injected.load(Ordering::SeqCst),
        unknown_committed_injected: store.unknown_committed_injected.load(Ordering::SeqCst),
        pkranges_429_injected: source.pkranges_429_injected.load(Ordering::SeqCst),
        peer_412_injected: store.peer_412_injected.load(Ordering::SeqCst),
        peer_404_injected: store.peer_404_injected.load(Ordering::SeqCst),
        decode_failures_injected: decode_failures_injected.load(Ordering::SeqCst),
        checkpoints_committed: store.checkpoints_committed.load(Ordering::SeqCst),
        avad_creates: avad_creates.load(Ordering::SeqCst),
        avad_replaces: avad_replaces.load(Ordering::SeqCst),
        avad_deletes: avad_deletes.load(Ordering::SeqCst),
    };

    assert!(
        stats.batches_acked > 0,
        "DST seed {seed}: expected at least 1 acknowledged batch"
    );
    if opts.feed_mode == ChangeFeedProcessorMode::AllVersionsAndDeletes {
        assert!(
            stats.avad_creates > 0 && stats.avad_replaces > 0 && stats.avad_deletes > 0,
            "DST seed {seed}: AVAD seed must observe create/replace/delete events, got {stats:?}"
        );
    }
    if opts.force_slow_callback {
        assert!(
            stats.slow_callback_completed,
            "DST seed {seed}: force_slow_callback did not complete a slow callback!"
        );
    }
    stats
}

/// Runs two overlapping `DriverProcessorRuntime` workers (`dst-worker-1` and
/// `dst-worker-2`) concurrently against one shared `FaultInjectingLeaseStore`,
/// verifying Single-Owner Safety, expiry fencing, `.lock` contention, splits,
/// merges, and clean quiescence convergence when worker 2 hands off to worker 1.
async fn run_two_worker_contention_seed(seed: u64, deferred: bool) {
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

    let source = Arc::new(SimulatedPartitionedSource::new(
        seed,
        &[(0, 128), (128, 256)],
        trace.clone(),
    ));
    let store = Arc::new(FaultInjectingLeaseStore::new(
        seed,
        clock.clone(),
        identity.clone(),
        ChangeFeedProcessorMode::LatestVersion,
        DST_LEASE_EXPIRATION_INTERVAL,
        trace.clone(),
    ));
    source.write_items(10, &mut rng);

    let opts = SeedOptions {
        seed,
        feed_mode: ChangeFeedProcessorMode::LatestVersion,
        deferred,
        force_restart: false,
        force_split_and_merge: true,
        force_slow_callback: false,
        force_mid_bootstrap_cancel: false,
    };

    let src1 = Arc::new(WorkerScopedSource {
        worker_name: "dst-worker-1".to_owned(),
        workload_key: workload_key.clone(),
        clock: clock.clone(),
        source: Arc::clone(&source),
        store: Arc::clone(&store),
    });
    let src2 = Arc::new(WorkerScopedSource {
        worker_name: "dst-worker-2".to_owned(),
        workload_key: workload_key.clone(),
        clock: clock.clone(),
        source: Arc::clone(&source),
        store: Arc::clone(&store),
    });

    let cfg1 = build_dst_config_for_worker("dst-worker-1", &mut rng, &opts, false);
    let cfg2 = build_dst_config_for_worker("dst-worker-2", &mut rng, &opts, false);
    let rt1 = Arc::new(
        DriverProcessorRuntime::new(
            cfg1,
            container.clone(),
            store.clone(),
            src1.clone(),
            src1.clone(),
            clock.clone(),
        )
        .expect("valid w1 config"),
    );
    let rt2 = Arc::new(
        DriverProcessorRuntime::new(
            cfg2,
            container.clone(),
            store.clone(),
            src2.clone(),
            src2.clone(),
            clock.clone(),
        )
        .expect("valid w2 config"),
    );

    let delivered_lsn_set: Arc<Mutex<BTreeSet<u64>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let acked_lsn_set: Arc<Mutex<BTreeSet<u64>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let in_flight_callbacks: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let host_violation: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let faults_active = Arc::new(AtomicBool::new(true));

    // Start both workers so they contend on bootstrap `.lock` and lease acquisition!
    let start_both = async {
        let f1 = start_runtime_with_clock(&rt1, &clock, &trace, seed, "2w-worker-1");
        let f2 = start_runtime_with_clock(&rt2, &clock, &trace, seed, "2w-worker-2");
        future::join(f1, f2).await;
    };
    start_both.await;

    let h1 = spawn_host_consumer(HostConsumerParams {
        runtime: Arc::clone(&rt1),
        feed_mode: ChangeFeedProcessorMode::LatestVersion,
        pre_start_max_lsn: 0,
        delivered: Arc::clone(&delivered_lsn_set),
        acked_set: Arc::clone(&acked_lsn_set),
        in_flight: Arc::clone(&in_flight_callbacks),
        host_violation: Arc::clone(&host_violation),
        clock: clock.clone(),
        trace: trace.clone(),
        seed,
        force_slow: false,
        slow_started: Arc::new(AtomicBool::new(false)),
        slow_completed: Arc::new(AtomicBool::new(false)),
        batches_acked: Arc::new(AtomicU64::new(0)),
        decode_failures_injected: Arc::new(AtomicUsize::new(0)),
        avad_creates: Arc::new(AtomicUsize::new(0)),
        avad_replaces: Arc::new(AtomicUsize::new(0)),
        avad_deletes: Arc::new(AtomicUsize::new(0)),
        faults_active: Arc::clone(&faults_active),
    });
    let h2 = spawn_host_consumer(HostConsumerParams {
        runtime: Arc::clone(&rt2),
        feed_mode: ChangeFeedProcessorMode::LatestVersion,
        pre_start_max_lsn: 0,
        delivered: Arc::clone(&delivered_lsn_set),
        acked_set: Arc::clone(&acked_lsn_set),
        in_flight: Arc::clone(&in_flight_callbacks),
        host_violation: Arc::clone(&host_violation),
        clock: clock.clone(),
        trace: trace.clone(),
        seed: seed.wrapping_add(77),
        force_slow: false,
        slow_started: Arc::new(AtomicBool::new(false)),
        slow_completed: Arc::new(AtomicBool::new(false)),
        batches_acked: Arc::new(AtomicU64::new(0)),
        decode_failures_injected: Arc::new(AtomicUsize::new(0)),
        avad_creates: Arc::new(AtomicUsize::new(0)),
        avad_replaces: Arc::new(AtomicUsize::new(0)),
        avad_deletes: Arc::new(AtomicUsize::new(0)),
        faults_active: Arc::clone(&faults_active),
    });

    for step in 0..20usize {
        clock.advance(Duration::from_millis(600 + (rng.gen_range(800) as u64)));
        yield_sim_step().await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        if rng.chance(2, 3) {
            source.write_items(2, &mut rng);
        }
        if step == 5 {
            source.split_partition(2, &mut rng);
        }
        if step == 12 {
            source.merge_adjacent_partitions(&mut rng);
        }
        assert_continuous_invariants(
            seed,
            &workload_key,
            &store,
            &in_flight_callbacks,
            &host_violation,
            &trace,
        );
    }

    // Quiesce faults, gracefully retire worker 2 (simulating rolling deploy handoff),
    // and verify worker 1 acquires every lease, delivers all items, and reaches lag == 0.
    faults_active.store(false, Ordering::SeqCst);
    store.set_faults_enabled(false);
    source.set_faults_enabled(false);

    drive_with_clock(rt2.stop(), &clock, Duration::from_millis(250), 200)
        .await
        .expect("worker 2 stop completed")
        .expect("worker 2 stop succeeded");
    assert!(drive_with_clock(h2, &clock, Duration::from_secs(1), 60)
        .await
        .is_some());

    source.write_items(4, &mut rng);
    let expected_total = source.total_committed_items();
    let mut converged = false;
    for _ in 0..400 {
        clock.advance(Duration::from_secs(1));
        yield_sim_step().await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_continuous_invariants(
            seed,
            &workload_key,
            &store,
            &in_flight_callbacks,
            &host_violation,
            &trace,
        );
        let snap = rt1.status();
        let (_, leases) = store.snapshot_leases(&workload_key);
        let all_owned = !leases.is_empty()
            && snap.owned_lease_count == leases.len()
            && leases
                .iter()
                .all(|l| l.owner.as_deref() == Some("dst-worker-1"));
        let all_delivered = delivered_lsn_set.lock().unwrap().len() as u64 == expected_total;
        if ranges_are_exact_disjoint_tiling(&leases)
            && all_owned
            && all_delivered
            && source.every_lease_caught_up_at_304(&leases)
        {
            converged = true;
            break;
        }
    }
    assert!(
        converged,
        "2-worker contention seed {seed} failed to converge after handoff!\nTrace:\n  {}",
        trace.dump()
    );

    drive_with_clock(rt1.stop(), &clock, Duration::from_millis(250), 200)
        .await
        .expect("worker 1 stop completed")
        .expect("worker 1 stop succeeded");
    assert!(drive_with_clock(h1, &clock, Duration::from_secs(1), 60)
        .await
        .is_some());
    assert_continuous_invariants(
        seed,
        &workload_key,
        &store,
        &in_flight_callbacks,
        &host_violation,
        &trace,
    );
}

fn parse_sim_seed(raw: &str) -> u64 {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16)
            .expect("CFP_SIM_SEED hex value must be a valid unsigned 64-bit integer")
    } else {
        trimmed
            .parse()
            .expect("CFP_SIM_SEED must be an unsigned 64-bit integer (decimal or 0x hex)")
    }
}

/// Canonical options mapping shared by both `dst_regression_corpus` and
/// `CFP_SIM_SEED=<seed>` replay so every corpus seed (hex or decimal) replays
/// identically.
fn seed_options_for_seed(seed: u64) -> SeedOptions {
    match seed {
        0xCF90_0001 => SeedOptions {
            seed,
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            deferred: true,
            force_restart: true,
            force_split_and_merge: true,
            force_slow_callback: true,
            force_mid_bootstrap_cancel: true,
        },
        0xCF90_0002 => SeedOptions {
            seed,
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            deferred: false,
            force_restart: true,
            force_split_and_merge: true,
            force_slow_callback: true,
            force_mid_bootstrap_cancel: false,
        },
        0xCF90_0003 => SeedOptions {
            seed,
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            deferred: true,
            force_restart: false,
            force_split_and_merge: true,
            force_slow_callback: false,
            force_mid_bootstrap_cancel: true,
        },
        0xCF90_0004 => SeedOptions {
            seed,
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            deferred: false,
            force_restart: false,
            force_split_and_merge: true,
            force_slow_callback: true,
            force_mid_bootstrap_cancel: false,
        },
        // Permanent AVAD regression corpus seeds (Deferred & Eager, StartFrom::Now,
        // create/replace/delete events, splits/merges, restarts, slow callbacks).
        0xCF90_A001 => SeedOptions {
            seed,
            feed_mode: ChangeFeedProcessorMode::AllVersionsAndDeletes,
            deferred: true,
            force_restart: true,
            force_split_and_merge: true,
            force_slow_callback: true,
            force_mid_bootstrap_cancel: true,
        },
        0xCF90_A002 => SeedOptions {
            seed,
            feed_mode: ChangeFeedProcessorMode::AllVersionsAndDeletes,
            deferred: false,
            force_restart: true,
            force_split_and_merge: true,
            force_slow_callback: true,
            force_mid_bootstrap_cancel: false,
        },
        0xCF90_A003 => SeedOptions {
            seed,
            feed_mode: ChangeFeedProcessorMode::AllVersionsAndDeletes,
            deferred: true,
            force_restart: false,
            force_split_and_merge: true,
            force_slow_callback: false,
            force_mid_bootstrap_cancel: false,
        },
        // Promoted regression seed: 4-way split with Unknown parent delete followed
        // by child progress + adjacent physical merge of children.
        10_027 => SeedOptions {
            seed,
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            deferred: false,
            force_restart: false,
            force_split_and_merge: true,
            force_slow_callback: false,
            force_mid_bootstrap_cancel: false,
        },
        // Promoted regression seed: partial 4-way split (one child failed Unknown)
        // followed by physical merge of partial child + missing sibling before retry.
        10_040 => SeedOptions {
            seed,
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            deferred: true,
            force_restart: true,
            force_split_and_merge: true,
            force_slow_callback: false,
            force_mid_bootstrap_cancel: false,
        },
        _ => SeedOptions {
            seed,
            feed_mode: if seed.is_multiple_of(5) {
                ChangeFeedProcessorMode::AllVersionsAndDeletes
            } else {
                ChangeFeedProcessorMode::LatestVersion
            },
            deferred: seed.is_multiple_of(2),
            force_restart: seed.is_multiple_of(4),
            force_split_and_merge: seed.is_multiple_of(3),
            force_slow_callback: seed.is_multiple_of(7),
            force_mid_bootstrap_cancel: seed.is_multiple_of(11),
        },
    }
}

/// Permanent fixed regression corpus exercising every high-risk interaction:
/// LatestVersion & AllVersionsAndDeletes, Eager & Deferred, splits & merges,
/// slow callbacks exceeding renew interval, committed-but-dropped Unknown writes,
/// provider panics, peer 412/404s, pkranges 429s, decode failures, mid-bootstrap
/// cancellation, UTC jumps, and restarts.
#[tokio::test]
async fn dst_regression_corpus() {
    let corpus_seeds = [
        0xCF90_0001,
        0xCF90_0002,
        0xCF90_0003,
        0xCF90_0004,
        0xCF90_A001,
        0xCF90_A002,
        0xCF90_A003,
        10_027,
        10_040,
        // Promoted regression seed: split child create panicked (zero children created)
        // followed by physical merge back into parent range under Deferred mode.
        10_004,
        // Promoted regression seed: orphaned bootstrap .lock after Unknown delete
        // requires clean 60s monotonic takeover on retry.
        10_687,
        // Promoted regression seed: late peer 412 lease theft on final chaos step
        // under Deferred mode must trigger LeaseLost, 14s takeover, and clean flush on stop.
        10_028,
    ];
    let mut totals = SimulationStats::default();
    for seed in corpus_seeds {
        let stats = run_simulation_seed(seed_options_for_seed(seed)).await;
        totals.accumulate(&stats);
    }

    assert!(
        totals.slow_callback_completed,
        "corpus must complete slow callbacks"
    );
    assert!(
        totals.panics_injected > 0,
        "corpus must inject store panics"
    );
    assert!(
        totals.unknown_committed_injected > 0,
        "corpus must inject committed-but-dropped Unknown writes"
    );
    assert!(
        totals.pkranges_429_injected > 0,
        "corpus must inject pkranges 429 + Retry-After"
    );
    assert!(
        totals.peer_412_injected > 0,
        "corpus must inject peer 412 mutations"
    );
    assert!(
        totals.peer_404_injected > 0,
        "corpus must inject peer 404 mutations"
    );
    assert!(
        totals.decode_failures_injected > 0,
        "corpus must inject decode failures"
    );
    assert!(
        totals.checkpoints_committed > 0,
        "corpus must commit checkpoints"
    );
    assert!(
        totals.avad_creates > 0 && totals.avad_replaces > 0 && totals.avad_deletes > 0,
        "corpus must exercise AVAD create, replace, and delete events"
    );
}

/// Deterministic batch of 100 simulation seeds asserting all 4 global invariants
/// continuously. Set `CFP_SIM_SEED=<u64 or 0xHEX>` to replay any seed (including
/// regression corpus seeds) instantly, or `CFP_SIM_SEEDS=<count>` for a soak batch.
#[tokio::test]
async fn dst_seeded_100_runs() {
    if let Ok(raw) = std::env::var("CFP_SIM_SEED") {
        let seed = parse_sim_seed(&raw);
        let _ = run_simulation_seed(seed_options_for_seed(seed)).await;
        return;
    }

    let seed_count: u64 = std::env::var("CFP_SIM_SEEDS")
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(100);

    let mut totals = SimulationStats::default();
    for i in 0..seed_count {
        let stats = run_simulation_seed(seed_options_for_seed(10_000 + i)).await;
        totals.accumulate(&stats);
    }

    assert!(totals.panics_injected > 0);
    assert!(totals.unknown_committed_injected > 0);
    assert!(totals.pkranges_429_injected > 0);
    assert!(totals.peer_412_injected > 0);
    assert!(totals.peer_404_injected > 0);
    assert!(totals.decode_failures_injected > 0);
    assert!(totals.checkpoints_committed > 0);
    assert!(totals.avad_creates > 0);
    assert!(totals.avad_replaces > 0);
    assert!(totals.avad_deletes > 0);
}

/// Exercises 2-worker contention (`.lock` contention, concurrent OCC lease
/// acquisition, splits/merges, and rolling-deploy handoff) under both Deferred
/// and Eager modes.
#[tokio::test]
async fn dst_two_worker_contention() {
    run_two_worker_contention_seed(0xCF90_2001, true).await;
    run_two_worker_contention_seed(0xCF90_2002, false).await;
}

/// Multi-threaded (`worker_threads = 4`) chaos stress test proving zero data
/// races, zero deadlocks, and all 4 global invariants under true parallel Tokio
/// work-stealing execution.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_multi_thread_chaos_stress() {
    for seed in [
        0xCF90_0001,
        0xCF90_0002,
        0xCF90_A001,
        0xCF90_A002,
        10_027,
        10_040,
    ] {
        let _ = run_simulation_seed(seed_options_for_seed(seed)).await;
    }
}

// =============================================================================
// 6. Tier 2 Multi-Worker Seeded DST (`MultiWorkerSim`, Spec 0037 §5)
// =============================================================================

/// Per-worker lease-store view allowing instant `SIGKILL` crash injection by
/// blocking all further store mutations from a crashed worker without releasing
/// its owned leases.
struct CrashSimFaultStore {
    inner: Arc<FaultInjectingLeaseStore>,
    crashed: Arc<AtomicBool>,
}

#[async_trait]
impl ChangeFeedLeaseStore for CrashSimFaultStore {
    async fn validate(&self, ctx: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
        self.inner.validate(ctx).await
    }

    async fn read(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        record_id: &str,
    ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
        self.inner.read(ctx, workload_key, record_id).await
    }

    async fn list(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        continuation: Option<&str>,
        limit: Option<u32>,
    ) -> Result<LeaseStoreListPage, LeaseStoreError> {
        self.inner
            .list(ctx, workload_key, continuation, limit)
            .await
    }

    async fn create(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        record_id: &str,
        payload: &[u8],
    ) -> Result<CreateOutcome, LeaseStoreError> {
        if self.crashed.load(Ordering::SeqCst) {
            return Err(LeaseStoreError::permanent(io::Error::other(
                "worker SIGKILL",
            )));
        }
        self.inner
            .create(ctx, workload_key, record_id, payload)
            .await
    }

    async fn replace(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        record_id: &str,
        expected_concurrency_token: &str,
        payload: &[u8],
    ) -> Result<ConditionalOutcome<String>, LeaseStoreError> {
        if self.crashed.load(Ordering::SeqCst) {
            return Err(LeaseStoreError::permanent(io::Error::other(
                "worker SIGKILL",
            )));
        }
        self.inner
            .replace(
                ctx,
                workload_key,
                record_id,
                expected_concurrency_token,
                payload,
            )
            .await
    }

    async fn delete(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        record_id: &str,
        expected_concurrency_token: &str,
    ) -> Result<ConditionalOutcome<()>, LeaseStoreError> {
        if self.crashed.load(Ordering::SeqCst) {
            return Err(LeaseStoreError::permanent(io::Error::other(
                "worker SIGKILL",
            )));
        }
        self.inner
            .delete(ctx, workload_key, record_id, expected_concurrency_token)
            .await
    }
}

#[derive(Clone, Debug)]
struct MultiWorkerSeedOptions {
    seed: u64,
    initial_workers: usize,
    max_workers: usize,
    initial_partitions: usize,
    feed_mode: ChangeFeedProcessorMode,
    deferred: bool,
    force_duplicate_name: bool,
    force_crash_and_restart: bool,
    force_split_under_steal: bool,
    force_merge: bool,
}

fn mw_options_for_seed(seed: u64) -> MultiWorkerSeedOptions {
    match seed {
        // Active steal vs split under Deferred checkpointing
        0xCF96_0001 => MultiWorkerSeedOptions {
            seed,
            initial_workers: 2,
            max_workers: 4,
            initial_partitions: 5,
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            deferred: true,
            force_duplicate_name: false,
            force_crash_and_restart: false,
            force_split_under_steal: true,
            force_merge: true,
        },
        // Active steal vs split under Eager checkpointing
        0xCF96_0002 => MultiWorkerSeedOptions {
            seed,
            initial_workers: 2,
            max_workers: 4,
            initial_partitions: 5,
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            deferred: false,
            force_duplicate_name: false,
            force_crash_and_restart: false,
            force_split_under_steal: true,
            force_merge: true,
        },
        // Live duplicate worker_name fencing
        0xCF96_0003 => MultiWorkerSeedOptions {
            seed,
            initial_workers: 2,
            max_workers: 3,
            initial_partitions: 4,
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            deferred: true,
            force_duplicate_name: true,
            force_crash_and_restart: false,
            force_split_under_steal: false,
            force_merge: false,
        },
        // SIGKILL crash + restart reusing the same worker_name (fresh owner_instance_id)
        0xCF96_0004 => MultiWorkerSeedOptions {
            seed,
            initial_workers: 3,
            max_workers: 4,
            initial_partitions: 6,
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            deferred: true,
            force_duplicate_name: false,
            force_crash_and_restart: true,
            force_split_under_steal: true,
            force_merge: false,
        },
        // AVAD multi-worker scale-out, split, merge, scale-in
        0xCF96_A001 => MultiWorkerSeedOptions {
            seed,
            initial_workers: 2,
            max_workers: 4,
            initial_partitions: 4,
            feed_mode: ChangeFeedProcessorMode::AllVersionsAndDeletes,
            deferred: true,
            force_duplicate_name: false,
            force_crash_and_restart: true,
            force_split_under_steal: true,
            force_merge: true,
        },
        // 5-worker heavy contention + 429 storm
        0xCF96_0005 => MultiWorkerSeedOptions {
            seed,
            initial_workers: 3,
            max_workers: 5,
            initial_partitions: 5,
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            deferred: false,
            force_duplicate_name: false,
            force_crash_and_restart: true,
            force_split_under_steal: true,
            force_merge: true,
        },
        _ => {
            let max_workers = 2 + ((seed % 4) as usize); // W in 2..=5
            let initial_workers = 2.min(max_workers);
            let initial_partitions = 3 + ((seed % 4) as usize); // 3..=6
            MultiWorkerSeedOptions {
                seed,
                initial_workers,
                max_workers,
                initial_partitions,
                feed_mode: if seed.is_multiple_of(4) {
                    ChangeFeedProcessorMode::AllVersionsAndDeletes
                } else {
                    ChangeFeedProcessorMode::LatestVersion
                },
                deferred: seed.is_multiple_of(2),
                force_duplicate_name: seed.is_multiple_of(13),
                force_crash_and_restart: seed.is_multiple_of(3),
                force_split_under_steal: seed.is_multiple_of(2),
                force_merge: seed.is_multiple_of(5),
            }
        }
    }
}

struct SimWorkerSlot {
    worker_name: String,
    runtime: Arc<DriverProcessorRuntime>,
    crashed: Arc<AtomicBool>,
    in_flight: Arc<Mutex<HashSet<String>>>,
    consumer_handle: tokio::task::JoinHandle<()>,
}

fn equal_grid_partitions(count: usize) -> Vec<(u16, u16)> {
    assert!(count >= 1);
    let mut out = Vec::with_capacity(count);
    let mut prev = 0u16;
    for i in 1..=count {
        let mut next = if i == count {
            256u16
        } else {
            ((i * 256) / count) as u16
        };
        if next == 255 {
            next = 254;
        }
        out.push((prev, next));
        prev = next;
    }
    out
}

fn assert_mw_invariants(
    seed: u64,
    workload_key: &str,
    store: &FaultInjectingLeaseStore,
    host_violation: &Mutex<Option<String>>,
    trace: &SimTrace,
) {
    if let Some(err) = store.take_violation() {
        panic!(
            "MultiWorkerSim seed {seed} violated storage invariant: {err}\n\
             Replay with: CFP_MW_SIM_SEED={seed}\nTrace:\n  {}",
            trace.dump()
        );
    }
    if let Some(err) = host_violation.lock().unwrap().clone() {
        panic!(
            "MultiWorkerSim seed {seed} violated host invariant: {err}\n\
             Replay with: CFP_MW_SIM_SEED={seed}\nTrace:\n  {}",
            trace.dump()
        );
    }
    let (info_exists, leases) = store.snapshot_leases(workload_key);
    if info_exists {
        let ranges: Vec<FeedRange> = leases.iter().map(|l| l.feed_range.clone()).collect();
        assert!(
            union_covers_full_keyspace(&ranges),
            "MultiWorkerSim seed {seed} violated INVARIANT 1 (Coverage Safety): leases={:?}\n\
             Replay with: CFP_MW_SIM_SEED={seed}\nTrace:\n  {}",
            leases.iter().map(|l| &l.id).collect::<Vec<_>>(),
            trace.dump()
        );
    }
}

async fn run_multi_worker_sim(opts: MultiWorkerSeedOptions) {
    let seed = opts.seed;
    let mut rng = SplitMix64::new(seed);
    let trace = SimTrace::default();
    let clock = Clock::new_test();
    let container = test_container();
    let identity = WorkloadIdentity {
        workload_name: "mw-dst-workload".to_owned(),
        account_id: "dst-account".to_owned(),
        feed_database_rid: "db-rid".to_owned(),
        feed_container_rid: "coll-rid".to_owned(),
    };
    let workload_key = identity.workload_key();

    let init_ranges = equal_grid_partitions(opts.initial_partitions);
    let source = Arc::new(SimulatedPartitionedSource::new(
        seed,
        &init_ranges,
        trace.clone(),
    ));
    let store = Arc::new(FaultInjectingLeaseStore::new(
        seed,
        clock.clone(),
        identity.clone(),
        opts.feed_mode,
        DST_LEASE_EXPIRATION_INTERVAL,
        trace.clone(),
    ));

    let pre_start_max_lsn = match opts.feed_mode {
        ChangeFeedProcessorMode::LatestVersion => {
            source.write_items(10 + rng.gen_range(8), &mut rng);
            0
        }
        ChangeFeedProcessorMode::AllVersionsAndDeletes => {
            source.write_avad_events(6 + rng.gen_range(4), &mut rng);
            source.total_committed_items()
        }
    };

    let delivered_lsn_set: Arc<Mutex<BTreeSet<u64>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let acked_lsn_set: Arc<Mutex<BTreeSet<u64>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let host_violation: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let faults_active = Arc::new(AtomicBool::new(true));
    let avad_creates = Arc::new(AtomicUsize::new(0));
    let avad_replaces = Arc::new(AtomicUsize::new(0));
    let avad_deletes = Arc::new(AtomicUsize::new(0));

    let create_worker = |worker_name: String, worker_seed: u64| {
        let crashed = Arc::new(AtomicBool::new(false));
        let w_store: Arc<dyn ChangeFeedLeaseStore> = Arc::new(CrashSimFaultStore {
            inner: Arc::clone(&store),
            crashed: Arc::clone(&crashed),
        });
        let w_source = Arc::new(WorkerScopedSource {
            worker_name: worker_name.clone(),
            workload_key: workload_key.clone(),
            clock: clock.clone(),
            source: Arc::clone(&source),
            store: Arc::clone(&store),
        });
        let mut w_rng = SplitMix64::new(worker_seed);
        let mut cfg =
            ChangeFeedProcessorConfig::new("mw-dst-workload", &worker_name, opts.feed_mode);
        cfg.start_from = match opts.feed_mode {
            ChangeFeedProcessorMode::LatestVersion => ChangeFeedStartFrom::Beginning,
            ChangeFeedProcessorMode::AllVersionsAndDeletes => ChangeFeedStartFrom::Now,
        };
        cfg.checkpoint_policy = if opts.deferred {
            ChangeFeedCheckpointPolicy::Deferred {
                max_interval: Duration::from_secs(3 + (w_rng.gen_range(3) as u64)),
            }
        } else {
            ChangeFeedCheckpointPolicy::Eager
        };
        cfg.max_item_count = MaxItemCountHint::Limit(NonZeroU32::new(3).unwrap());
        cfg.feed_poll_delay = Duration::from_millis(400);
        cfg.lease_renew_interval = DST_LEASE_RENEW_INTERVAL;
        cfg.lease_expiration_interval = DST_LEASE_EXPIRATION_INTERVAL;
        cfg.lease_acquire_interval = Some(Duration::from_secs(4));
        cfg.poller_count = 4;

        let runtime = Arc::new(
            DriverProcessorRuntime::new_with_seed(
                cfg,
                container.clone(),
                w_store,
                w_source.clone(),
                w_source,
                clock.clone(),
                worker_seed,
            )
            .expect("valid multi-worker dst config"),
        );
        (runtime, crashed)
    };

    let attach_consumer = |worker_name: String,
                           worker_seed: u64,
                           runtime: Arc<DriverProcessorRuntime>,
                           crashed: Arc<AtomicBool>| {
        let in_flight = Arc::new(Mutex::new(HashSet::<String>::new()));
        let consumer_handle = spawn_host_consumer(HostConsumerParams {
            runtime: Arc::clone(&runtime),
            feed_mode: opts.feed_mode,
            pre_start_max_lsn,
            delivered: Arc::clone(&delivered_lsn_set),
            acked_set: Arc::clone(&acked_lsn_set),
            in_flight: Arc::clone(&in_flight),
            host_violation: Arc::clone(&host_violation),
            clock: clock.clone(),
            trace: trace.clone(),
            seed: worker_seed,
            force_slow: false,
            slow_started: Arc::new(AtomicBool::new(false)),
            slow_completed: Arc::new(AtomicBool::new(false)),
            batches_acked: Arc::new(AtomicU64::new(0)),
            decode_failures_injected: Arc::new(AtomicUsize::new(0)),
            avad_creates: Arc::clone(&avad_creates),
            avad_replaces: Arc::clone(&avad_replaces),
            avad_deletes: Arc::clone(&avad_deletes),
            faults_active: Arc::clone(&faults_active),
        });
        SimWorkerSlot {
            worker_name,
            runtime,
            crashed,
            in_flight,
            consumer_handle,
        }
    };

    let mut workers: Vec<SimWorkerSlot> = Vec::new();
    let mut next_worker_num = 0usize;

    // Boot initial workers (attach consumer AFTER start() enters Running!).
    for i in 0..opts.initial_workers {
        let name = if opts.force_duplicate_name && i == 1 {
            "mw-worker-0".to_owned()
        } else {
            let n = format!("mw-worker-{next_worker_num}");
            next_worker_num += 1;
            n
        };
        let w_seed = seed.wrapping_mul(31).wrapping_add(i as u64 + 1);
        let (rt, crashed) = create_worker(name.clone(), w_seed);
        start_runtime_with_clock(&rt, &clock, &trace, seed, &name).await;
        workers.push(attach_consumer(name, w_seed, rt, crashed));
    }

    // For AVAD (`StartFrom::Now`), settle initial `Now` continuations before emitting post-start events.
    if opts.feed_mode == ChangeFeedProcessorMode::AllVersionsAndDeletes {
        let mut baseline_settled = false;
        for _ in 0..240 {
            let (_, leases) = store.snapshot_leases(&workload_key);
            if !leases.is_empty() && leases.iter().all(|l| l.continuation_token.is_some()) {
                baseline_settled = true;
                break;
            }
            clock.advance(Duration::from_millis(500));
            yield_sim_step().await;
            assert_mw_invariants(seed, &workload_key, &store, &host_violation, &trace);
        }
        assert!(
            baseline_settled,
            "MultiWorkerSim seed {seed}: AVAD baseline did not settle!\nReplay with: CFP_MW_SIM_SEED={seed}\nTrace:\n  {}",
            trace.dump()
        );
        source.write_avad_lifecycle_trio(&mut rng);
    }

    // Phase 1: Multi-worker chaos window (joins, graceful stops, SIGKILL crashes,
    // same-name restarts, active stealing, concurrent splits & merges, UTC jumps).
    let mut did_split = false;
    let mut did_merge = false;
    let mut did_crash = false;
    let mut crashed_name_for_restart: Option<String> = None;

    for step in 0..24usize {
        let dt_ms = 600 + (rng.gen_range(1200) as u64);
        clock.advance(Duration::from_millis(dt_ms));
        yield_sim_step().await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        if rng.chance(1, 3) {
            let jump = if rng.chance(1, 2) { 2 } else { -2 };
            clock.advance_utc(time::Duration::hours(jump));
        }

        if rng.chance(2, 3) {
            let count = 2 + rng.gen_range(4);
            match opts.feed_mode {
                ChangeFeedProcessorMode::LatestVersion => {
                    source.write_items(count, &mut rng);
                }
                ChangeFeedProcessorMode::AllVersionsAndDeletes => {
                    source.write_avad_events(count, &mut rng);
                }
            }
        }

        // Scale out (WorkerJoin) up to max_workers.
        if workers.len() < opts.max_workers && (step == 3 || step == 10 || rng.chance(1, 6)) {
            let name = if let Some(reuse_name) = crashed_name_for_restart.take() {
                trace.record(format!("mw.restart_same_name: {reuse_name}"));
                reuse_name
            } else {
                let n = format!("mw-worker-{next_worker_num}");
                next_worker_num += 1;
                trace.record(format!("mw.join: {n}"));
                n
            };
            let w_seed = seed
                .wrapping_mul(131)
                .wrapping_add((step * 17 + next_worker_num) as u64);
            let (rt, crashed) = create_worker(name.clone(), w_seed);
            start_runtime_with_clock(&rt, &clock, &trace, seed, &name).await;
            workers.push(attach_consumer(name, w_seed, rt, crashed));
        }

        // Split under active stealing!
        if (opts.force_split_under_steal && !did_split && step == 5) || rng.chance(1, 8) {
            let ways = if rng.chance(1, 3) { 4 } else { 2 };
            if source.split_partition(ways, &mut rng) {
                did_split = true;
            }
        }

        // Physical merge across multi-worker logical leases!
        if (opts.force_merge && !did_merge && step == 12) || rng.chance(1, 9) {
            if source.merge_adjacent_partitions(&mut rng) {
                did_merge = true;
            }
        }

        // Ungraceful SIGKILL crash (keeping >= 2 workers alive so multi-worker continues).
        if ((opts.force_crash_and_restart && !did_crash && step == 8) || rng.chance(1, 10))
            && workers.len() > 2
        {
            did_crash = true;
            let idx = rng.gen_range(workers.len());
            let victim = workers.remove(idx);
            trace.record(format!("mw.crash_sigkill: {}", victim.worker_name));
            victim.crashed.store(true, Ordering::SeqCst);
            victim.runtime.request_cancel();
            victim.consumer_handle.abort();
            crashed_name_for_restart = Some(victim.worker_name);
            drop(victim.runtime);
        }

        // Graceful scale-in (keeping >= 2 workers alive).
        if step == 16 && workers.len() > 2 && !opts.force_duplicate_name {
            let victim = workers.pop().unwrap();
            trace.record(format!("mw.graceful_stop: {}", victim.worker_name));
            let _ = drive_with_clock(
                victim.runtime.stop(),
                &clock,
                Duration::from_millis(250),
                200,
            )
            .await
            .expect("mw graceful stop completed");
            let _ =
                drive_with_clock(victim.consumer_handle, &clock, Duration::from_secs(1), 60).await;
        }

        assert_mw_invariants(seed, &workload_key, &store, &host_violation, &trace);
    }

    // Phase 2: Pause faults, write final wave, verify Balanced Quiescence (Invariants 5 & 6).
    faults_active.store(false, Ordering::SeqCst);
    store.set_faults_enabled(false);
    source.set_faults_enabled(false);
    match opts.feed_mode {
        ChangeFeedProcessorMode::LatestVersion => {
            source.write_items(4, &mut rng);
        }
        ChangeFeedProcessorMode::AllVersionsAndDeletes => {
            source.write_avad_events(4, &mut rng);
        }
    }
    trace.record("mw.quiescence: faults paused, converging fleet");

    let expected_total = source.total_committed_items();
    let expected_delivered_count = expected_total.saturating_sub(pre_start_max_lsn);
    let mut converged = false;

    for _ in 0..450 {
        clock.advance(Duration::from_secs(1));
        yield_sim_step().await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_mw_invariants(seed, &workload_key, &store, &host_violation, &trace);

        let (_, leases) = store.snapshot_leases(&workload_key);
        let active_phys = source.active_physical_ranges();
        let no_unsplit_parents = leases.iter().all(|l| {
            let (lease_min, lease_max) = range_to_grid(&l.feed_range);
            active_phys
                .iter()
                .filter(|&&(phys_min, phys_max)| phys_min < lease_max && phys_max > lease_min)
                .count()
                == 1
        });
        let exact_tiling = ranges_are_exact_disjoint_tiling(&leases);
        let counts: Vec<usize> = workers
            .iter()
            .map(|w| w.runtime.status().owned_lease_count)
            .collect();
        let owned_total: usize = counts.iter().sum();
        let min_c = counts.iter().copied().min().unwrap_or(0);
        let max_c = counts.iter().copied().max().unwrap_or(0);
        let balanced = !leases.is_empty() && owned_total == leases.len() && (max_c - min_c) <= 1;
        let all_idle = workers.iter().all(|w| {
            let snap = w.runtime.status();
            snap.buffered_batches == 0
                && w.in_flight.lock().unwrap().is_empty()
                && snap.leases.iter().all(|l| {
                    matches!(
                        l.activity,
                        crate::change_feed::processor::config::LeaseActivity::Idle
                    )
                })
        });
        let all_delivered =
            delivered_lsn_set.lock().unwrap().len() as u64 == expected_delivered_count;
        let all_caught_up = source.every_lease_caught_up_at_304(&leases);

        if no_unsplit_parents
            && exact_tiling
            && balanced
            && all_idle
            && all_delivered
            && all_caught_up
        {
            converged = true;
            break;
        }
    }

    if !converged {
        let counts: Vec<_> = workers
            .iter()
            .map(|w| (w.worker_name.as_str(), w.runtime.status().owned_lease_count))
            .collect();
        let (_, leases) = store.snapshot_leases(&workload_key);
        panic!(
            "MultiWorkerSim seed {seed} failed INVARIANT 6 (Balanced Quiescence)!\n\
             counts={counts:?} leases={} disjoint={} delivered={}/{}\n\
             Replay with: CFP_MW_SIM_SEED={seed}\nTrace:\n  {}",
            leases.len(),
            ranges_are_exact_disjoint_tiling(&leases),
            delivered_lsn_set.lock().unwrap().len(),
            expected_delivered_count,
            trace.dump()
        );
    }

    // Verify duplicate worker_name detection when forced.
    if opts.force_duplicate_name {
        assert!(
            workers
                .iter()
                .any(|w| w.runtime.status().duplicate_worker_name_detected),
            "MultiWorkerSim seed {seed}: duplicate worker_name must be detected!"
        );
    }

    // Drain prior notifications and advance through 20 quiescent scan cycles
    // verifying ZERO active steals (Zero Steady-State Flapping, Invariant 6).
    for w in &workers {
        let _ = w.runtime.drain_notifications();
    }
    for _ in 0..50 {
        clock.advance(Duration::from_secs(2));
        yield_sim_step().await;
        assert_mw_invariants(seed, &workload_key, &store, &host_violation, &trace);
    }
    for w in &workers {
        let steals: Vec<_> = w
            .runtime
            .drain_notifications()
            .into_iter()
            .filter(|n| matches!(n, ProcessorNotification::LeaseStolen { .. }))
            .collect();
        assert!(
            steals.is_empty(),
            "MultiWorkerSim seed {seed}: worker '{}' flapped during 20 quiescent scans: {steals:?}\n\
             Replay with: CFP_MW_SIM_SEED={seed}",
            w.worker_name
        );
    }
    let post_counts: Vec<usize> = workers
        .iter()
        .map(|w| w.runtime.status().owned_lease_count)
        .collect();
    assert!(
        post_counts.iter().copied().max().unwrap_or(0)
            - post_counts.iter().copied().min().unwrap_or(0)
            <= 1,
        "MultiWorkerSim seed {seed}: fleet drifted out of +/-1 during quiescence: {post_counts:?}"
    );

    // Full fleet graceful stop -> 0 leaked tasks, all leases released, lag == 0!
    for w in workers {
        drive_with_clock(w.runtime.stop(), &clock, Duration::from_millis(250), 200)
            .await
            .expect("mw final stop completed")
            .unwrap_or_else(|err| {
                panic!(
                    "MultiWorkerSim seed {seed} worker '{}' final stop failed: {err}\n\
                     Replay with: CFP_MW_SIM_SEED={seed}\nTrace:\n  {}",
                    w.worker_name,
                    trace.dump()
                )
            });
        assert!(
            drive_with_clock(w.consumer_handle, &clock, Duration::from_secs(1), 60)
                .await
                .is_some(),
            "MultiWorkerSim seed {seed} consumer task leaked after stop!"
        );
        let snap = w.runtime.status();
        assert_eq!(snap.state, ProcessorState::Stopped);
        assert_eq!(snap.active_handler_count, 0);
    }

    assert_mw_invariants(seed, &workload_key, &store, &host_violation, &trace);

    let (_, final_leases) = store.snapshot_leases(&workload_key);
    assert!(ranges_are_exact_disjoint_tiling(&final_leases));
    for lease in &final_leases {
        assert_eq!(lease.owner, None);
        assert_eq!(lease.owner_instance_id, None);
        let (min, max) = range_to_grid(&lease.feed_range);
        let expected_lsn = source.max_lsn_in_range(min, max);
        let persisted_lsn = lease
            .continuation_token
            .as_deref()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        assert!(
            persisted_lsn >= expected_lsn,
            "MultiWorkerSim seed {seed}: lease '{}' lag > 0 after stop (persisted={persisted_lsn}, latest={expected_lsn})",
            lease.id
        );
    }

    // Invariant 5: Zero Missing Changes (and zero AVAD pre-start leaks).
    let delivered = delivered_lsn_set.lock().unwrap();
    for pre_lsn in 1..=pre_start_max_lsn {
        assert!(
            !delivered.contains(&pre_lsn),
            "MultiWorkerSim seed {seed}: pre-start LSN {pre_lsn} leaked past AVAD Now!"
        );
    }
    for lsn in (pre_start_max_lsn + 1)..=expected_total {
        assert!(
            delivered.contains(&lsn),
            "MultiWorkerSim seed {seed}: committed LSN {lsn} missing across entire fleet!"
        );
    }
}

/// Fixed multi-worker DST regression corpus covering active-steal-vs-split
/// (Deferred & Eager), duplicate worker_name fencing, SIGKILL crash + same-name
/// restart, AVAD multi-worker rebalance/split/merge, and 5-worker fault storms.
#[tokio::test]
async fn dst_multi_worker_regression_corpus() {
    for seed in [
        0xCF96_0001,
        0xCF96_0002,
        0xCF96_0003,
        0xCF96_0004,
        0xCF96_A001,
        0xCF96_0005,
        // Promoted seed: split -> pre-split fence -> merge-back -> SIGKILL -> same-name restart -> expired fence clear.
        20_019,
    ] {
        run_multi_worker_sim(mw_options_for_seed(seed)).await;
    }
}

/// 100 rotating multi-worker DST seeds across W in 2..=5, L in 3..=6, LV + AVAD,
/// Eager + Deferred. Set `CFP_MW_SIM_SEED=<u64 or 0xHEX>` for instant replay or
/// `CFP_MW_SIM_SEEDS=<N>` for nightly soak runs.
#[tokio::test]
async fn dst_multi_worker_seeded_100_runs() {
    if let Ok(raw) = std::env::var("CFP_MW_SIM_SEED") {
        let seed = parse_sim_seed(&raw);
        run_multi_worker_sim(mw_options_for_seed(seed)).await;
        return;
    }

    let seed_count: u64 = std::env::var("CFP_MW_SIM_SEEDS")
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(100);

    for i in 0..seed_count {
        run_multi_worker_sim(mw_options_for_seed(20_000 + i)).await;
    }
    run_two_worker_contention_seed(0xCF90_2003, true).await;
}
