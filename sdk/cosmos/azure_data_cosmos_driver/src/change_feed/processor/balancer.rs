// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Pure `EqualPartitions` multi-worker lease balancing strategy and
//! deterministic RNG helpers.
//!
//! Implements Spec 0036: Cosmos DB change feed processor multi-worker scaling
//! and concurrent workloads.
//!
//! Adopts the Cosmos DB Java SDK `EqualPartitionsBalancingStrategy` while
//! adding four Rust safety properties:
//! 1. Local monotonic expiration (caller classifies expired leases before calling).
//! 2. `(owner, owner_instance_id)` worker keys for duplicate-name fencing.
//! 3. Exclusion of `splitting == true` leases from active stealing.
//! 4. Randomized donor tie-breaking, victim lease selection, and available shuffling.

use std::{collections::BTreeMap, num::NonZeroUsize, time::Duration};

// =============================================================================
// 1. Deterministic SplitMix64 PRNG & Scan Jitter
// =============================================================================

/// Lightweight deterministic 64-bit PRNG (SplitMix64) used for candidate
/// shuffling, donor tie-breaking, victim selection, and `±15%` scan jitter.
#[derive(Clone, Debug)]
pub(crate) struct BalancerRng {
    state: u64,
}

impl BalancerRng {
    /// Creates a deterministic generator from an explicit seed (tests & DST).
    pub(crate) fn from_seed(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Creates a generator seeded from OS entropy (production runtime).
    pub(crate) fn from_entropy() -> Self {
        let mut bytes = [0u8; 8];
        if getrandom::fill(&mut bytes).is_err() {
            // Fallback to a UUIDv4-derived seed if OS RNG reports an error.
            let id = uuid::Uuid::new_v4();
            let raw = id.as_bytes();
            bytes.copy_from_slice(&raw[..8]);
        }
        Self {
            state: u64::from_le_bytes(bytes),
        }
    }

    /// Returns the next pseudorandom `u64`.
    pub(crate) fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Returns a uniform index in `0..upper`.
    pub(crate) fn gen_range(&mut self, upper: usize) -> usize {
        debug_assert!(upper > 0);
        (self.next_u64() as usize) % upper
    }

    /// Performs an in-place Fisher-Yates shuffle.
    pub(crate) fn shuffle<T>(&mut self, slice: &mut [T]) {
        if slice.len() <= 1 {
            return;
        }
        for i in (1..slice.len()).rev() {
            let j = self.gen_range(i + 1);
            slice.swap(i, j);
        }
    }

    /// Applies uniform `±15%` jitter (`[0.85 * base, 1.15 * base]`) to `base`.
    pub(crate) fn jitter_scan_interval(&mut self, base: Duration) -> Duration {
        // Sample factor uniformly in [8500, 11500] basis points (0.85..=1.15).
        let bps = 8_500u128 + u128::from(self.next_u64() % 3_001);
        let nanos = base.as_nanos().saturating_mul(bps) / 10_000u128;
        let clamped = nanos.min(u128::from(u64::MAX)) as u64;
        Duration::from_nanos(clamped.max(1))
    }
}

// =============================================================================
// 2. Pure Data Model for EqualPartitions Balancing
// =============================================================================

/// Unique active worker identity combining `worker_name` and optional
/// per-start `owner_instance_id` so two live processes sharing a static
/// `worker_name` remain distinct in fleet accounting.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct WorkerKey {
    pub(crate) owner: String,
    pub(crate) instance_id: Option<String>,
}

impl WorkerKey {
    pub(crate) fn new(owner: impl Into<String>, instance_id: Option<String>) -> Self {
        Self {
            owner: owner.into(),
            instance_id,
        }
    }
}

/// Classification of one listed lease produced by `SupervisorActor`'s
/// monotonic single-pass scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LeaseClassification {
    /// Actively owned by this local worker.
    Mine,
    /// Unowned (`owner == None`) or monotonically expired (`> lease_expiration_interval`).
    Available,
    /// Actively owned by a peer (`<= lease_expiration_interval`).
    ActiveForeign {
        worker: WorkerKey,
        /// When `true`, counts toward donor load for fairness but is never stolen.
        splitting: bool,
    },
    /// Superseded split parent (has strict child sub-leases or is a `splitting` parent
    /// handled by interrupted-split cleanup); excluded from `L`.
    InterruptedSplitParent,
}

/// Input entry describing one lease visible in the current scan snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LeaseBalanceEntry {
    pub(crate) lease_id: String,
    pub(crate) classification: LeaseClassification,
}

/// Balancing parameters extracted from [`ChangeFeedProcessorConfig`](crate::change_feed::processor::ChangeFeedProcessorConfig).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BalancerConfig {
    pub(crate) min_scale_count: usize,
    pub(crate) max_scale_count: Option<NonZeroUsize>,
    pub(crate) max_leases_to_acquire_per_cycle: Option<NonZeroUsize>,
}

/// Action selected for the current scan cycle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BalanceAction {
    /// No acquisition or steal needed this scan.
    None,
    /// Acquire these available (unowned or expired) lease IDs in order.
    AcquireAvailable(Vec<String>),
    /// Steal exactly one active, non-splitting foreign lease via conditional CAS.
    StealActive {
        lease_id: String,
        from_owner: String,
        donor_count: usize,
    },
}

/// Full pure output of one `EqualPartitions` balancing pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BalanceDecision {
    /// Distinct active workers observed (`>= 1`, always includes `self`).
    pub(crate) observed_active_workers: usize,
    /// Computed per-worker target share after applying `min`/`max` caps.
    pub(crate) target_count: usize,
    /// Available leases that could not be acquired because `max_scale_count` is reached.
    pub(crate) unowned_leases_due_to_max_cap: usize,
    /// Selected action for this scan cycle.
    pub(crate) action: BalanceAction,
}

#[derive(Default)]
struct ForeignWorkerBucket {
    total_active: usize,
    stealable_ids: Vec<String>,
}

// =============================================================================
// 3. EqualPartitions Balancing Algorithm (Java SDK Parity)
// =============================================================================

/// Evaluates one balancing pass over the classified lease snapshot.
pub(crate) fn compute_balance_decision(
    entries: &[LeaseBalanceEntry],
    cfg: BalancerConfig,
    rng: &mut BalancerRng,
) -> BalanceDecision {
    let mut my_count: usize = 0;
    let mut available: Vec<String> = Vec::new();
    let mut foreign: BTreeMap<WorkerKey, ForeignWorkerBucket> = BTreeMap::new();

    for entry in entries {
        match &entry.classification {
            LeaseClassification::Mine => {
                my_count += 1;
            }
            LeaseClassification::Available => {
                available.push(entry.lease_id.clone());
            }
            LeaseClassification::ActiveForeign { worker, splitting } => {
                let bucket = foreign.entry(worker.clone()).or_default();
                bucket.total_active += 1;
                if !splitting {
                    bucket.stealable_ids.push(entry.lease_id.clone());
                }
            }
            LeaseClassification::InterruptedSplitParent => {}
        }
    }

    let foreign_active_total: usize = foreign.values().map(|b| b.total_active).sum();
    let live_leases = my_count + available.len() + foreign_active_total;
    let observed_active_workers = 1 + foreign.len();

    if live_leases == 0 {
        return BalanceDecision {
            observed_active_workers,
            target_count: 0,
            unowned_leases_due_to_max_cap: 0,
            action: BalanceAction::None,
        };
    }

    // Step 1: Target calculation (`ceil(L / W)`, clamped by max then min).
    let mut target = live_leases.div_ceil(observed_active_workers).max(1);
    if let Some(max) = cfg.max_scale_count {
        target = target.min(max.get());
    }
    if cfg.min_scale_count > 0 {
        target = target.max(cfg.min_scale_count);
    }

    let remaining_capacity = cfg
        .max_scale_count
        .map(|m| m.get().saturating_sub(my_count));
    let unowned_leases_due_to_max_cap = match remaining_capacity {
        Some(room) => available.len().saturating_sub(room),
        None => 0,
    };

    let needed: isize = (target as isize) - (my_count as isize);

    // Step 2: Acquire available (unowned or expired) leases first.
    if !available.is_empty() {
        let mut to_acquire = needed.max(0) as usize;
        if cfg.max_scale_count.is_none() && to_acquire == 0 {
            // Never strand an unowned/expired lease when capacity is uncapped.
            to_acquire = 1;
        }
        if let Some(room) = remaining_capacity {
            to_acquire = to_acquire.min(room);
        }

        if let Some(cycle_cap) = cfg.max_leases_to_acquire_per_cycle {
            to_acquire = to_acquire.min(cycle_cap.get());
        } else if to_acquire > 1 && observed_active_workers > 1 {
            // Java non-greedy clamp: lone worker grabs all immediately; multi-worker grabs 1/cycle.
            to_acquire = 1;
        }

        if to_acquire == 0 {
            return BalanceDecision {
                observed_active_workers,
                target_count: target,
                unowned_leases_due_to_max_cap,
                action: BalanceAction::None,
            };
        }

        rng.shuffle(&mut available);
        available.truncate(to_acquire);
        return BalanceDecision {
            observed_active_workers,
            target_count: target,
            unowned_leases_due_to_max_cap,
            action: BalanceAction::AcquireAvailable(available),
        };
    }

    // Step 3: Otherwise, steal at most 1 active non-splitting foreign lease.
    if needed <= 0 || remaining_capacity == Some(0) {
        return BalanceDecision {
            observed_active_workers,
            target_count: target,
            unowned_leases_due_to_max_cap: 0,
            action: BalanceAction::None,
        };
    }

    let mut max_donor_count: usize = 0;
    for bucket in foreign.values() {
        if !bucket.stealable_ids.is_empty() && bucket.total_active > max_donor_count {
            max_donor_count = bucket.total_active;
        }
    }

    if max_donor_count == 0 {
        return BalanceDecision {
            observed_active_workers,
            target_count: target,
            unowned_leases_due_to_max_cap: 0,
            action: BalanceAction::None,
        };
    }

    // Java EqualPartitions exact anti-flapping threshold:
    // `donor_count > target - (needed > 1 ? 1 : 0)`
    let threshold = target.saturating_sub(if needed > 1 { 1 } else { 0 });
    if max_donor_count <= threshold {
        return BalanceDecision {
            observed_active_workers,
            target_count: target,
            unowned_leases_due_to_max_cap: 0,
            action: BalanceAction::None,
        };
    }

    let top_donors: Vec<(&WorkerKey, &ForeignWorkerBucket)> = foreign
        .iter()
        .filter(|(_, b)| !b.stealable_ids.is_empty() && b.total_active == max_donor_count)
        .collect();
    let (donor_key, donor_bucket) = top_donors[rng.gen_range(top_donors.len())];
    let victim_idx = rng.gen_range(donor_bucket.stealable_ids.len());
    let lease_id = donor_bucket.stealable_ids[victim_idx].clone();

    BalanceDecision {
        observed_active_workers,
        target_count: target,
        unowned_leases_due_to_max_cap: 0,
        action: BalanceAction::StealActive {
            lease_id,
            from_owner: donor_key.owner.clone(),
            donor_count: donor_bucket.total_active,
        },
    }
}

// =============================================================================
// 4. Tier 1 Pure EqualPartitions Strategy Unit Matrix (MW-U-01..13)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::{
        compute_balance_decision, BalanceAction, BalancerConfig, BalancerRng, LeaseBalanceEntry,
        LeaseClassification, WorkerKey,
    };
    use crate::change_feed::processor::{
        config::{ChangeFeedProcessorConfig, MIN_LEASE_ACQUIRE_INTERVAL},
        records::ChangeFeedProcessorMode,
    };
    use azure_core::http::StatusCode;
    use std::{collections::BTreeSet, num::NonZeroUsize, time::Duration};

    fn mine(id: &str) -> LeaseBalanceEntry {
        LeaseBalanceEntry {
            lease_id: id.to_owned(),
            classification: LeaseClassification::Mine,
        }
    }

    fn avail(id: &str) -> LeaseBalanceEntry {
        LeaseBalanceEntry {
            lease_id: id.to_owned(),
            classification: LeaseClassification::Available,
        }
    }

    fn foreign(
        id: &str,
        owner: &str,
        instance: Option<&str>,
        splitting: bool,
    ) -> LeaseBalanceEntry {
        LeaseBalanceEntry {
            lease_id: id.to_owned(),
            classification: LeaseClassification::ActiveForeign {
                worker: WorkerKey::new(owner, instance.map(str::to_owned)),
                splitting,
            },
        }
    }

    fn interrupted(id: &str) -> LeaseBalanceEntry {
        LeaseBalanceEntry {
            lease_id: id.to_owned(),
            classification: LeaseClassification::InterruptedSplitParent,
        }
    }

    // MW-U-01
    #[test]
    fn balance_returns_empty_when_no_leases_or_single_owned_lease() {
        let mut rng = BalancerRng::from_seed(1);
        let cfg = BalancerConfig::default();

        // Empty list (L = 0)
        let d = compute_balance_decision(&[], cfg, &mut rng);
        assert_eq!(d.action, BalanceAction::None);
        assert_eq!(d.observed_active_workers, 1);

        // Own-only leases
        let own_only = vec![mine("L0"), mine("L1")];
        let d = compute_balance_decision(&own_only, cfg, &mut rng);
        assert_eq!(d.action, BalanceAction::None);

        // Single lease owned by peer (L = 1, W = 2): never steal lone lease
        let single_peer = vec![foreign("L0", "peer-1", Some("i1"), false)];
        let d = compute_balance_decision(&single_peer, cfg, &mut rng);
        assert_eq!(d.action, BalanceAction::None);
        assert_eq!(d.observed_active_workers, 2);
    }

    // MW-U-02
    #[test]
    fn balance_clamps_available_acquisition_to_one_when_multiple_workers_exist() {
        let mut entries = Vec::new();
        for i in 0..10 {
            entries.push(avail(&format!("avail-{i}")));
            entries.push(foreign(&format!("old1-{i}"), "old1", Some("i1"), false));
            entries.push(foreign(&format!("old2-{i}"), "old2", Some("i2"), false));
        }

        let mut rng = BalancerRng::from_seed(42);
        let d = compute_balance_decision(&entries, BalancerConfig::default(), &mut rng);
        assert_eq!(d.observed_active_workers, 3);
        match d.action {
            BalanceAction::AcquireAvailable(ids) => assert_eq!(ids.len(), 1),
            other => panic!("expected 1 available lease, got {other:?}"),
        }
    }

    // MW-U-03
    #[test]
    fn balance_acquires_up_to_configured_max_leases_per_cycle() {
        let mut entries = Vec::new();
        for i in 0..10 {
            entries.push(avail(&format!("avail-{i}")));
            entries.push(foreign(&format!("old1-{i}"), "old1", Some("i1"), false));
            entries.push(foreign(&format!("old2-{i}"), "old2", Some("i2"), false));
        }

        let mut rng = BalancerRng::from_seed(42);
        let cfg = BalancerConfig {
            max_leases_to_acquire_per_cycle: Some(NonZeroUsize::new(5).unwrap()),
            ..Default::default()
        };
        let d = compute_balance_decision(&entries, cfg, &mut rng);
        match d.action {
            BalanceAction::AcquireAvailable(ids) => {
                assert_eq!(ids.len(), 5);
                let unique: BTreeSet<_> = ids.iter().collect();
                assert_eq!(unique.len(), 5);
            }
            other => panic!("expected 5 distinct available leases, got {other:?}"),
        }
    }

    // MW-U-04
    #[test]
    fn balance_lone_worker_acquires_all_unowned_and_expired_leases() {
        let entries: Vec<_> = (0..10).map(|i| avail(&format!("L{i}"))).collect();
        let mut rng = BalancerRng::from_seed(7);
        let d = compute_balance_decision(&entries, BalancerConfig::default(), &mut rng);
        assert_eq!(d.observed_active_workers, 1);
        match d.action {
            BalanceAction::AcquireAvailable(ids) => assert_eq!(ids.len(), 10),
            other => panic!("lone worker must acquire all 10 immediately, got {other:?}"),
        }
    }

    // MW-U-05
    #[test]
    fn balance_prefers_unowned_and_expired_leases_over_active_stealing() {
        let mut entries: Vec<_> = (0..10)
            .map(|i| foreign(&format!("peer-{i}"), "old", Some("i1"), false))
            .collect();
        entries.push(avail("expired-0"));

        let mut rng = BalancerRng::from_seed(11);
        let d = compute_balance_decision(&entries, BalancerConfig::default(), &mut rng);
        assert_eq!(
            d.action,
            BalanceAction::AcquireAvailable(vec!["expired-0".to_owned()])
        );
    }

    // MW-U-06
    #[test]
    fn balance_always_clamps_active_stealing_to_one_per_cycle() {
        let entries: Vec<_> = (0..30)
            .map(|i| foreign(&format!("L{i}"), "old", Some("i1"), false))
            .collect();

        for cycle_cap in [None, Some(NonZeroUsize::new(5).unwrap())] {
            let mut rng = BalancerRng::from_seed(99);
            let cfg = BalancerConfig {
                max_leases_to_acquire_per_cycle: cycle_cap,
                ..Default::default()
            };
            let d = compute_balance_decision(&entries, cfg, &mut rng);
            match d.action {
                BalanceAction::StealActive {
                    from_owner,
                    donor_count,
                    ..
                } => {
                    assert_eq!(from_owner, "old");
                    assert_eq!(donor_count, 30);
                }
                other => panic!("expected exactly 1 StealActive, got {other:?}"),
            }
        }
    }

    // MW-U-07
    #[test]
    fn balance_steals_from_largest_donor_and_skips_when_equal_or_ahead() {
        // Two peers own 10 and 5; self owns 0 -> always steals from the 10-lease peer.
        let mut entries = Vec::new();
        for i in 0..10 {
            entries.push(foreign(&format!("big-{i}"), "big", Some("b1"), false));
        }
        for i in 0..5 {
            entries.push(foreign(&format!("small-{i}"), "small", Some("s1"), false));
        }
        let mut rng = BalancerRng::from_seed(3);
        let d = compute_balance_decision(&entries, BalancerConfig::default(), &mut rng);
        match d.action {
            BalanceAction::StealActive {
                from_owner,
                donor_count,
                ..
            } => {
                assert_eq!(from_owner, "big");
                assert_eq!(donor_count, 10);
            }
            other => panic!("expected steal from largest donor, got {other:?}"),
        }

        // Tied (5 vs 5) -> None
        let mut tied = Vec::new();
        for i in 0..5 {
            tied.push(mine(&format!("m-{i}")));
            tied.push(foreign(&format!("p-{i}"), "peer", Some("p1"), false));
        }
        assert_eq!(
            compute_balance_decision(&tied, BalancerConfig::default(), &mut rng).action,
            BalanceAction::None
        );

        // Ahead (6 vs 4) -> None
        let mut ahead = Vec::new();
        for i in 0..6 {
            ahead.push(mine(&format!("m-{i}")));
        }
        for i in 0..4 {
            ahead.push(foreign(&format!("p-{i}"), "peer", Some("p1"), false));
        }
        assert_eq!(
            compute_balance_decision(&ahead, BalancerConfig::default(), &mut rng).action,
            BalanceAction::None
        );

        // All other owners equal target count with needed == 1 (5, 5, 4 -> target 5) -> None
        let mut balanced = Vec::new();
        for i in 0..4 {
            balanced.push(mine(&format!("m-{i}")));
        }
        for i in 0..5 {
            balanced.push(foreign(&format!("a-{i}"), "a", Some("ia"), false));
            balanced.push(foreign(&format!("b-{i}"), "b", Some("ib"), false));
        }
        assert_eq!(
            compute_balance_decision(&balanced, BalancerConfig::default(), &mut rng).action,
            BalanceAction::None
        );
    }

    // MW-U-08
    #[test]
    fn balance_steals_one_when_deficit_exceeds_one_and_peers_equal_target() {
        // L = 28, W = 3 (target = 10): peers hold 10 and 10, self holds 8 (needed = 2 > 1).
        let mut entries = Vec::new();
        for i in 0..8 {
            entries.push(mine(&format!("m-{i}")));
        }
        for i in 0..10 {
            entries.push(foreign(&format!("a-{i}"), "a", Some("ia"), false));
            entries.push(foreign(&format!("b-{i}"), "b", Some("ib"), false));
        }

        let mut rng = BalancerRng::from_seed(17);
        let d = compute_balance_decision(&entries, BalancerConfig::default(), &mut rng);
        assert_eq!(d.target_count, 10);
        match d.action {
            BalanceAction::StealActive { donor_count, .. } => assert_eq!(donor_count, 10),
            other => panic!("needed=2>1 must steal 1 from peer at target=10, got {other:?}"),
        }
    }

    // MW-U-09
    #[test]
    fn balance_odd_partition_splits_converge_without_flapping() {
        for (lease_count, worker_count, expected_sorted) in [
            (5usize, 2usize, vec![2usize, 3]),
            (5, 3, vec![1, 2, 2]),
            (10, 3, vec![3, 3, 4]),
        ] {
            // Start with worker 0 holding all leases.
            let mut owners: Vec<usize> = vec![0; lease_count];
            let mut rng = BalancerRng::from_seed((lease_count * 31 + worker_count) as u64);

            for _round in 0..30 {
                for w in 0..worker_count {
                    let entries: Vec<_> = owners
                        .iter()
                        .enumerate()
                        .map(|(lid, &o)| {
                            if o == w {
                                mine(&format!("L{lid}"))
                            } else {
                                foreign(
                                    &format!("L{lid}"),
                                    &format!("w{o}"),
                                    Some(&format!("inst-{o}")),
                                    false,
                                )
                            }
                        })
                        .collect();
                    let d = compute_balance_decision(&entries, BalancerConfig::default(), &mut rng);
                    if let BalanceAction::StealActive { lease_id, .. } = d.action {
                        let lid: usize = lease_id.trim_start_matches('L').parse().unwrap();
                        owners[lid] = w;
                    }
                }
            }

            let mut counts = vec![0usize; worker_count];
            for &o in &owners {
                counts[o] += 1;
            }
            counts.sort();
            assert_eq!(
                counts, expected_sorted,
                "L={lease_count}, W={worker_count} must converge to {expected_sorted:?}"
            );

            // 50 subsequent quiescent ticks must trigger 0 steals.
            for _tick in 0..50 {
                for w in 0..worker_count {
                    let entries: Vec<_> = owners
                        .iter()
                        .enumerate()
                        .map(|(lid, &o)| {
                            if o == w {
                                mine(&format!("L{lid}"))
                            } else {
                                foreign(
                                    &format!("L{lid}"),
                                    &format!("w{o}"),
                                    Some(&format!("inst-{o}")),
                                    false,
                                )
                            }
                        })
                        .collect();
                    let d = compute_balance_decision(&entries, BalancerConfig::default(), &mut rng);
                    assert_eq!(
                        d.action,
                        BalanceAction::None,
                        "expected 0 steals after convergence for L={lease_count}, W={worker_count}"
                    );
                }
            }
        }
    }

    // MW-U-10
    #[test]
    fn balance_uncapped_never_strands_unowned_lease_while_capped_respects_max() {
        // Self already owns 3, peer owns 2, 1 unowned leftover (L = 6, W = 2, target = 3, needed = 0).
        let entries = vec![
            mine("m0"),
            mine("m1"),
            mine("m2"),
            foreign("p0", "peer", Some("ip"), false),
            foreign("p1", "peer", Some("ip"), false),
            avail("orphan-0"),
        ];
        let mut rng = BalancerRng::from_seed(5);

        // Uncapped: takes the unowned lease so it is never stranded.
        let uncapped = compute_balance_decision(&entries, BalancerConfig::default(), &mut rng);
        assert_eq!(
            uncapped.action,
            BalanceAction::AcquireAvailable(vec!["orphan-0".to_owned()])
        );
        assert_eq!(uncapped.unowned_leases_due_to_max_cap, 0);

        // Capped at max_scale_count = 3: takes 0 and reports 1 unowned due to max cap.
        let capped = compute_balance_decision(
            &entries,
            BalancerConfig {
                max_scale_count: Some(NonZeroUsize::new(3).unwrap()),
                ..Default::default()
            },
            &mut rng,
        );
        assert_eq!(capped.action, BalanceAction::None);
        assert_eq!(capped.unowned_leases_due_to_max_cap, 1);
    }

    // MW-U-11
    #[test]
    fn balance_validates_and_clamps_min_and_max_scale_counts() {
        // Config validation fails locally with 400 BadRequest on min > max or invalid acquire interval.
        let bad_min_max =
            ChangeFeedProcessorConfig::new("wl", "w1", ChangeFeedProcessorMode::LatestVersion)
                .with_min_scale_count(5)
                .with_max_scale_count(NonZeroUsize::new(3).unwrap());
        assert_eq!(
            bad_min_max.validate().unwrap_err().status().status_code(),
            StatusCode::BadRequest
        );

        let too_small_acquire =
            ChangeFeedProcessorConfig::new("wl", "w1", ChangeFeedProcessorMode::LatestVersion)
                .with_lease_acquire_interval(MIN_LEASE_ACQUIRE_INTERVAL - Duration::from_millis(1));
        assert_eq!(
            too_small_acquire
                .validate()
                .unwrap_err()
                .status()
                .status_code(),
            StatusCode::BadRequest
        );

        let too_large_acquire =
            ChangeFeedProcessorConfig::new("wl", "w1", ChangeFeedProcessorMode::LatestVersion)
                .with_lease_expiration_interval(Duration::from_secs(20))
                .with_lease_acquire_interval(Duration::from_secs(11));
        assert_eq!(
            too_large_acquire
                .validate()
                .unwrap_err()
                .status()
                .status_code(),
            StatusCode::BadRequest
        );

        // Valid min_scale_count = 7 clamps target upward; max_scale_count = 3 clamps downward.
        let entries: Vec<_> = (0..10).map(|i| avail(&format!("L{i}"))).collect();
        let mut rng = BalancerRng::from_seed(13);

        let with_max = compute_balance_decision(
            &entries,
            BalancerConfig {
                max_scale_count: Some(NonZeroUsize::new(3).unwrap()),
                ..Default::default()
            },
            &mut rng,
        );
        assert_eq!(with_max.target_count, 3);
        assert_eq!(with_max.unowned_leases_due_to_max_cap, 7);
        match with_max.action {
            BalanceAction::AcquireAvailable(ids) => assert_eq!(ids.len(), 3),
            other => panic!("expected 3 leases under max_scale_count=3, got {other:?}"),
        }

        // L = 12 across 3 workers -> raw target = 4, min_scale_count = 7 clamps target to 7.
        let mut with_peers = Vec::new();
        for i in 0..8 {
            with_peers.push(foreign(&format!("a-{i}"), "a", Some("ia"), false));
        }
        for i in 0..4 {
            with_peers.push(foreign(&format!("b-{i}"), "b", Some("ib"), false));
        }
        let with_min = compute_balance_decision(
            &with_peers,
            BalancerConfig {
                min_scale_count: 7,
                ..Default::default()
            },
            &mut rng,
        );
        assert_eq!(with_min.target_count, 7);
        assert!(matches!(
            with_min.action,
            BalanceAction::StealActive {
                ref from_owner,
                donor_count: 8,
                ..
            } if from_owner == "a"
        ));
    }

    // MW-U-12
    #[test]
    fn balance_never_steals_splitting_leases_or_interrupted_split_parents() {
        // Donor holds 4 leases, all marked splitting=true -> never stolen.
        let all_splitting = vec![
            foreign("P0", "donor", Some("id1"), true),
            foreign("P1", "donor", Some("id1"), true),
            foreign("P2", "donor", Some("id1"), true),
            foreign("P3", "donor", Some("id1"), true),
        ];
        let mut rng = BalancerRng::from_seed(21);
        let d = compute_balance_decision(&all_splitting, BalancerConfig::default(), &mut rng);
        assert_eq!(d.action, BalanceAction::None);
        assert_eq!(d.observed_active_workers, 2);

        // Donor holds 3 splitting + 1 non-splitting: splitting count still contributes
        // to donor_count=4, and ONLY the non-splitting lease may be chosen.
        let mixed = vec![
            foreign("P0", "donor", Some("id1"), true),
            foreign("P1", "donor", Some("id1"), true),
            foreign("P2", "donor", Some("id1"), true),
            foreign("NORMAL", "donor", Some("id1"), false),
        ];
        let d2 = compute_balance_decision(&mixed, BalancerConfig::default(), &mut rng);
        assert_eq!(
            d2.action,
            BalanceAction::StealActive {
                lease_id: "NORMAL".to_owned(),
                from_owner: "donor".to_owned(),
                donor_count: 4,
            }
        );

        // Interrupted split parent is excluded from L and never stolen.
        let with_interrupted = vec![
            interrupted("-FF"),
            foreign("-80", "donor", Some("id1"), false),
            mine("80-FF"),
        ];
        let d3 = compute_balance_decision(&with_interrupted, BalancerConfig::default(), &mut rng);
        assert_eq!(d3.target_count, 1);
        assert_eq!(d3.action, BalanceAction::None);
    }

    // MW-U-13
    #[test]
    fn balance_randomizes_victim_and_candidate_selection_under_seeded_rng() {
        let donor_leases: Vec<_> = (0..10)
            .map(|i| foreign(&format!("L{i}"), "donor", Some("id1"), false))
            .collect();
        let mut stolen_victims = BTreeSet::new();
        for seed in 1..=30u64 {
            let mut rng = BalancerRng::from_seed(seed);
            if let BalanceAction::StealActive { lease_id, .. } =
                compute_balance_decision(&donor_leases, BalancerConfig::default(), &mut rng).action
            {
                stolen_victims.insert(lease_id);
            }
        }
        assert!(
            stolen_victims.len() >= 5,
            "seeded RNG must spread victim selection across leases, got {stolen_victims:?}"
        );

        let mut avail_leases: Vec<_> = (0..10).map(|i| avail(&format!("A{i}"))).collect();
        avail_leases.push(foreign("P0", "peer", Some("ip"), false));
        let mut picked_avail = BTreeSet::new();
        for seed in 1..=30u64 {
            let mut rng = BalancerRng::from_seed(seed);
            if let BalanceAction::AcquireAvailable(ids) =
                compute_balance_decision(&avail_leases, BalancerConfig::default(), &mut rng).action
            {
                assert_eq!(ids.len(), 1);
                picked_avail.insert(ids[0].clone());
            }
        }
        assert!(
            picked_avail.len() >= 5,
            "seeded RNG must spread available selection across candidates, got {picked_avail:?}"
        );
    }
}
