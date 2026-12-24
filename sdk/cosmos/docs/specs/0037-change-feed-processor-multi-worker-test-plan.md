# Change Feed Processor Multi-Worker and Concurrency Test Plan

**Status**: Implemented (behind `unstable_change_feed_processor`)  
**Date**: 2026-12-11  
**Crates**: `azure_data_cosmos`, `azure_data_cosmos_driver`, `cosspec`  
**Governing Spec**: `specs/0036-change-feed-processor-multi-worker.md`  
**Baseline Test Plan**: `specs/0035-change-feed-processor-test-plan.md`  
**Feature Gate**: `unstable_change_feed_processor`

## Table of Contents

- [1. Purpose and Verification Strategy](#1-purpose-and-verification-strategy)
- [2. Verification Tiers](#2-verification-tiers)
- [3. Tier 0 — Formal Verification (TLA+ Models)](#3-tier-0--formal-verification-tla-models)
- [4. Tier 1 — Deterministic Unit and FakeClock Actor Tests](#4-tier-1--deterministic-unit-and-fakeclock-actor-tests)
- [5. Tier 2 — Multi-Worker Seeded Deterministic Simulation Testing (DST)](#5-tier-2--multi-worker-seeded-deterministic-simulation-testing-dst)
- [6. Tier 3 — Black-Box Behavioral Specs (cosspec)](#6-tier-3--black-box-behavioral-specs-cosspec)
- [7. Tier 4 — Live-Account Scale, Chaos, and Soak Qualification](#7-tier-4--live-account-scale-chaos-and-soak-qualification)
- [8. Anti-Flake and Completeness Rules](#8-anti-flake-and-completeness-rules)

---

## 1. Purpose and Verification Strategy

This test plan validates every contract, safety invariant, liveness property,
wire schema rule, and operational boundary in
`specs/0036-change-feed-processor-multi-worker.md` across three dimensions that
single-worker tests (`specs/0035-change-feed-processor-test-plan.md`) cannot
exercise:

1. **Multi-worker lease balancing and active stealing** (Java-parity
   `EqualPartitions` strategy, `owner_instance_id` duplicate-name fencing, and
   the 4-step Pre-Split CAS Fence).
2. **Per-worker parallel callback execution** (zero-config internal
   `K`-bounded buffer-and-drain over `PollQueue`, preserving strict
   per-partition ordering, bounded RAM, fault isolation, and join-before-release
   `stop()`).
3. **Concurrent workloads** (multiple distinct `workload_name` processors
   sharing one process/`CosmosClient` and/or one `/id` Cosmos DB lease
   container).

All verification rules from `specs/0035-change-feed-processor-test-plan.md` §8
apply unchanged: zero real-time sleeps in Tiers 1–2, deterministic seeded RNG
for every random choice (scan jitter, candidate shuffling, victim pick),
observable `HttpTap` wire evidence in Tier 3, and zero missing changes verified
across **both** `LatestVersion` (LV) and `AllVersionsAndDeletes` (AVAD).

---

## 2. Verification Tiers

| Tier | Harness / Backend | Primary Evidence | Speed | Execution |
| --- | --- | --- | --- | --- |
| **0 — TLA+** | TLC 2.19 model checker on 2 focused specs + 2 negative mutation checks | Exhaustive proof of split-under-steal monotonicity and flap-free convergence | `< 4 min` | Before implementing protocol changes and on any protocol edit |
| **1 — Unit / `FakeClock`** | Pure strategy unit tests + `FakeClock` + seeded RNG on driver/SDK actors | Exact Java parity matrix, monotonic boundaries, `K`-bounded backpressure, duplicate-name detection | Milliseconds–seconds | Every PR / local loop |
| **2 — Multi-Worker DST** | `MultiWorkerSim` (`W` in `2..=5` real `DriverProcessorRuntime`s on `FakeClock` + `FaultInjectingLeaseStore`) | 6 global invariants across fixed regression corpus + `100` rotating chaos seeds with `CFP_MW_SIM_SEED` replay | Seconds (PR); minutes (nightly) | Every PR and nightly |
| **3 — `cosspec` E2E** | `#[spec_test]` + `HttpTap` + `FaultInjectionRule` over `inmemory` and `live` (`SingleRegion`/`MultiRead`/`MultiWrite`) | Zero missing changes (LV + AVAD) across multi-worker scale-out/in, splits/merges, parallel callbacks, and concurrent workloads | Seconds (`inmemory`); minutes (`live`) | Every PR (`inmemory`) + live CI |
| **4 — Live Scale / Chaos** | Provisioned multi-partition Continuous-Backup Cosmos DB + AKS fleet | Real physical splits, shared lease container RU validation, multi-hour soak and `SIGKILL` chaos | Minutes–hours | Nightly / release gate |

### 2.1 Target Feed and Lease Container Sizing

`cosspec` provisions multi-partition containers identically across `inmemory`
(`ContainerConfig::with_partition_count(N)`) and `live` (`N * RU_PER_PHYSICAL_PARTITION`,
where `RU_PER_PHYSICAL_PARTITION = 10_000`). The reusable
`#[profile(multi_partition)]` profile (`physical_partitions: 4`, `/pk`) lets
all non-split multi-worker and parallel-callback specs run on both `inmemory`
and `live` without requiring `SimpleSplitMerge`:

| Tier | Feed Container Profile / Partitions | Feed RU/s (Live) | Lease Container RU/s | Item Volume and Payload |
| --- | --- | --- | --- | --- |
| **Tier 1–2 (Unit / DST)** | `1`, `4`, `5` (odd anti-flap), `6`, `20`, `1,000` (`PollQueue`) | N/A | N/A | `10–200` small docs |
| **Tier 3 (`cosspec` — single-worker / split / merge)** | `#[profile(empty)]` (`1` partition) | `400` | `400` | `10–20` docs, `max_item_count = 2` |
| **Tier 3 (`cosspec` — multi-worker / parallel)** | `#[profile(multi_partition)]` (`>= 4` partitions; assert `ranges >= 4`, never `== 4`) | `40,000` (`4 × 10,000`) | `400–800` | `16–40` docs across `>= 16` distinct PKs, `max_item_count = 2–4` |
| **Tier 4 (Live scale / soak)** | `5–10` partitions (odd count validates `±1` non-flapping live) | `50,000–100,000` | `4,000` autoscale (shared) | `10,000+` docs, `1–10 KB` payloads |

---

## 3. Tier 0 — Formal Verification (TLA+ Models)

Building on the single-worker TLA+ baseline `ChangeFeedLeaseProtocol.tla`
(`703,156` distinct states, `0` violations), multi-worker verification uses two
focused models checked with TLC 2.19:

### 3.1 Model A — `ChangeFeedSplitUnderSteal.tla`

- **Scope:** `Workers = {"w1", "w2"}`, `Ranges = {"P", "L", "R"}`, `MaxLsn = 2`,
  `MaxVer = 10`, `MaxFaults = 2`.
- **Key fidelity detail:** `SplitCreateChildActive` models real create-if-absent
  child creation with **no** parent ETag check; `MonotonicProgressSafety` holds
  strictly because `PreSplitFenceApplied` commits `store["P"].splitting = TRUE`
  via CAS before any child can be created, disabling active stealing and
  freezing `P`'s durable LSN.
- **Verified TLC 2.19 result:** **2,031,962 distinct states** (`11,455,937`
  generated, depth `29`), **0 violations** across `TypeOK`, `CoverageSafety`,
  `MonotonicProgressSafety`, `BoundedOverlapFencing`, and temporal liveness
  `EventualConvergence`.
- **Mandatory Negative Mutation (`M-SPL-01`):** Removing `PreSplitFenceApplied`
  so `SplitCreateChildUnfenced` writes directly from `held[w]["P"].lsn` halted
  TLC at depth `7` (`871` distinct states) with the exact stale-child-rewind
  counterexample (`w1` acquires `P` -> `w2` steals `P` -> `w2` commits `lsn=1`
  -> `TriggerSplit` -> stale `w1` creates child `L` at `lsn=0 < parentMaxAtSplit=1`).

### 3.2 Model B — `ChangeFeedRebalance.tla`

- **Scope:** `Workers = {"w1", "w2", "w3"}`, `Leases = {1, 2, 3, 4, 5}`,
  `MaxFaults = 2` (checked both uncapped `MaxScale = 0` and capped `MaxScale = 1`).
- **Verified TLC 2.19 results:**
  - Uncapped (`MaxScale = 0`): **63,012 distinct states** (`607,933` generated,
    depth `13`), **0 violations** across `TypeOK`, `MaxScaleSafety`,
    `ImbalanceStrictlyDecreases` (sum-of-squares imbalance drops by `>= 2` per
    steal), `BalancedQuiescence`, and `ZeroSteadyStateFlapping`.
  - Capped (`MaxScale = 1`): **5,286 distinct states** (`17,986` generated,
    depth `8`), **0 violations**.
- **Mandatory Negative Mutation (`M-BAL-01`):** Relaxing the steal threshold
  from `target - (IF needed > 1 THEN 1 ELSE 0)` to `target - 1` on `L = 5, W = 2`
  halted TLC at depth `4` (`17` distinct states) with the `{3, 2} -> {2, 3}`
  ping-pong counterexample violating `ImbalanceStrictlyDecreases` and
  `ZeroSteadyStateFlapping`.

---

## 4. Tier 1 — Deterministic Unit and `FakeClock` Actor Tests

All Tier 1 unit and actor tests use `FakeClock` and deterministic seeded RNG
(`BalancerRng`) with zero real sleeps.

### 4.1 Pure `EqualPartitions` Strategy Matrix (`MW-U-01..13`)

| ID | Test Name | Scenario | Expected Assertion |
| --- | --- | --- | --- |
| `MW-U-01` | `balance_returns_empty_when_no_leases_or_single_owned_lease` | Empty list (`L = 0`), own-only leases, or lone peer-owned lease (`L = 1, W = 2`) | Returns `BalanceAction::None`; never steals lone lease. |
| `MW-U-02` | `balance_clamps_available_acquisition_to_one_when_multiple_workers_exist` | 10 unowned + 10 owned by `old1` + 10 owned by `old2`, default `max_leases_to_acquire_per_cycle = None` | Selects exactly `1` unowned lease. |
| `MW-U-03` | `balance_acquires_up_to_configured_max_leases_per_cycle` | Same setup with `max_leases_to_acquire_per_cycle = Some(5)` | Selects exactly `5` distinct unowned leases. |
| `MW-U-04` | `balance_lone_worker_acquires_all_unowned_and_expired_leases` | Lone worker (`W = 1`) with 10 unowned/expired leases, uncapped | Selects all `10` leases in 1 scan. |
| `MW-U-05` | `balance_prefers_unowned_and_expired_leases_over_active_stealing` | Active peer owns 10 leases + 1 expired/unowned lease exists | Selects only the available lease; steals `0`. |
| `MW-U-06` | `balance_always_clamps_active_stealing_to_one_per_cycle` | 30 leases owned by `old`, tested with `max_leases_to_acquire_per_cycle = None` and `Some(5)` | Always returns at most 1 `StealActive`. |
| `MW-U-07` | `balance_steals_from_largest_donor_and_skips_when_equal_or_ahead` | Two peers own `10` and `5`; tied `{5, 5}`; ahead `{6, 4}`; balanced `{5, 5, 4}` | Always picks `10`-lease donor; returns `None` when equal, ahead, or balanced within `±1`. |
| `MW-U-08` | `balance_steals_one_when_deficit_exceeds_one_and_peers_equal_target` | `L = 28, W = 3` (`target = 10`): peers hold `10, 10`, self holds `8` (`needed = 2 > 1`) | Threshold `9 < 10`; steals 1 -> `{10, 9, 9}`. |
| `MW-U-09` | `balance_odd_partition_splits_converge_without_flapping` | `L = 5, W = 2`; `L = 5, W = 3`; `L = 10, W = 3` | Converges within `±1` with `0` steals across 50 subsequent ticks. |
| `MW-U-10` | `balance_uncapped_never_strands_unowned_lease_while_capped_respects_max` | Unowned leftover when `my_count >= target` comparing `max_scale_count = None` vs. `Some(3)` | Uncapped takes `1`; capped takes `0` and reports `unowned_leases_due_to_max_cap == 1`. |
| `MW-U-11` | `balance_validates_and_clamps_min_and_max_scale_counts` | `min > max`, `lease_acquire_interval < 1s`, `> expiration / 2`, valid `min = 7` / `max = 3` | Invalid configs fail `validate()` with `400 BadRequest`; valid caps clamp `target`. |
| `MW-U-12` | `balance_never_steals_splitting_leases_or_interrupted_split_parents` | Donor holds `splitting == true` leases; interrupted parent + children in snapshot | Never steals `splitting == true`; excludes superseded parent from `L`. |
| `MW-U-13` | `balance_randomizes_victim_and_candidate_selection_under_seeded_rng` | Repeated scans across seeds on 10 donor/available leases | Spreads selections across distinct lease IDs deterministically. |

### 4.2 Multi-Worker `FakeClock` Lifecycle, Fencing, and Pre-Split Tests (`MW-ACT-01..10`)

| ID | Test Name | Scenario | Expected Assertion |
| --- | --- | --- | --- |
| `MW-ACT-01` | `scale_out_and_graceful_scale_in_rebalance_with_zero_replay` | 1 -> 2 -> 3 workers scale-out on 5 leases, then 3 -> 2 -> 1 graceful `stop()` | Converges to `{2, 2, 1}` via steals; graceful release hands off in `<= 1` scan (`0s` expiry wait). |
| `MW-ACT-02` | `crashed_worker_leases_expire_strictly_after_monotonic_interval` | Simulated `SIGKILL` of 1 of 3 balanced workers on 6 leases | Orphaned leases remain unclaimed before expiration; taken over after expiry and balanced to `{3, 3}`. |
| `MW-ACT-03` | `multi_acquire_continues_attempting_remaining_leases_after_first_failure` | 3 available leases (`max_leases_to_acquire_per_cycle = 3`), 1 fails replace | Acquires remaining 2 leases in the same scan cycle. |
| `MW-ACT-04` | `scan_jitter_spreads_simultaneous_worker_startups` | 5 simultaneous startups with seeded RNG | Jittered intervals spread across `[8.5s, 11.5s]` deterministically. |
| `MW-ACT-05` | `duplicate_worker_name_is_fenced_by_instance_id_and_logged` | 2 live workers sharing static `worker_name` on 4 leases | Both balance `{2, 2}` (`observed_active_workers == 2`), flag `duplicate_worker_name_detected`, emit `DuplicateWorkerName`. |
| `MW-ACT-06` | `v1_lease_document_without_instance_id_or_splitting_upgrades_cleanly` | Lease JSON missing `owner_instance_id` and `splitting` | Deserializes cleanly (`None`, `false`) and acquires/renews without error. |
| `MW-ACT-07` | `pre_split_cas_fence_prevents_stolen_victim_from_rewinding_children` | Thief steals `P` and commits `LSN = 6`; stale victim then hits `RecoverTopology` | Victim fails Stage 2 fence (`412`), creates `0` children, exits `Lost`; thief creates children at `LSN = 6`. |
| `MW-ACT-08` | `crashed_fenced_split_recovers_from_frozen_parent_continuation` | Crashed owner after Stage 2 (`0` children) and partial Stage 3 (`1` of `2` children) | Active peer never steals while `splitting == true`; at `expiration + 1ns`, finishes children at frozen continuation and deletes `P`. |
| `MW-ACT-09` | `split_still_deletes_parent_when_peer_already_created_children` | Both children already exist at progressed continuation while `P` remains | Validates existing children without rewinding and deletes obsolete `P`. |
| `MW-ACT-10` | `max_scale_count_shortfall_leaves_excess_unowned_and_warns` | 5 leases, 2 workers with `max_scale_count = 1` | Each owns `1`; both report `unowned_leases_due_to_max_cap == 3`. |

### 4.3 Internal `K`-Bounded Parallel Callback Dispatcher Tests (`MW-PAR-01..05`)

| ID | Test Name | Scenario | Expected Assertion |
| --- | --- | --- | --- |
| `MW-PAR-01` | `parallel_callbacks_run_simultaneously_across_leases_and_serially_per_lease` | 4-partition container with 4-party `Barrier(4)` + `max_item_count = 1` | Barrier releases (true parallelism) while per-lease batches stay strictly ordered and serial (`<= 1`/lease). |
| `MW-PAR-02` | `slow_callbacks_apply_backpressure_and_bound_ram_to_k_pages` | 20 hot partitions with blocked callbacks | Active callback atomic counter saturates at `K`, zero additional source polls occur while all `K` `BatchAckHandle` permits are held (proving active + buffered `<= K` with zero host semaphore), peak concurrency `<= K`, drains all 120 items on release. |
| `MW-PAR-03` | `callback_panic_or_error_isolates_faulted_lease_without_stalling_peers` | Sync panic, async panic, and `Err` on 1 partition across 4 partitions | Peers deliver concurrently before faulted lease recovers; `error_handler` receives all 3 fault notifications; faulted lease replays and succeeds with 0 permit leaks. |
| `MW-PAR-04` | `mid_callback_lease_steal_noops_ack_without_affecting_peer_callbacks` | External steal on 1 blocked partition while 3 peers run | Victim's `ack()` hits `412` -> fires `lease_released_handler` cleanly without overwriting thief's ETag; 3 peers continue unaffected. |
| `MW-PAR-05` | `stop_cancels_and_joins_all_in_flight_parallel_callbacks_before_release` | `stop()` while 4 callbacks are blocked forever | All 4 callback futures dropped before `stop().await` returns, `!is_started()`, 0 post-stop calls, all 24 cancelled items replay on restart. |

---

## 5. Tier 2 — Multi-Worker Seeded Deterministic Simulation Testing (DST)

`MultiWorkerSim` drives `W` in `2..=5` real `DriverProcessorRuntime` instances
over one `FakeClock`, one `FaultInjectingLeaseStore` (with per-worker
`CrashSimFaultStore` for `SIGKILL`), one `SimulatedPartitionedSource` (LV +
AVAD, live 2-way/4-way splits and merges), and seeded RNG.

### 5.1 Chaos Palette and the 6 Global Invariants

Each seed randomly interleaves `WorkerJoin`, `WorkerGracefulStop`,
`WorkerCrash` (`SIGKILL`), `WorkerRestartSameName` (fresh `owner_instance_id`),
duplicate `worker_name`, live splits and merges under active stealing, `429`
bursts, `412` contention, committed-but-dropped `Unknown` writes, provider
panics, UTC wall-clock jumps, and decode/handler failures while continuously
asserting:

1. **Coverage Safety:** Active lease ranges tile `["", "FF")` at every step.
2. **Monotonic Progress Safety:** No lease or post-split child ever commits a
   continuation older than any previously durable checkpoint.
3. **Fenced Commit Safety:** No stale-ETag store mutation and no expired poll
   or checkpoint ever succeeds.
4. **Per-Partition Sequential Delivery:** Within every worker, at most 1
   callback is active per lease; no partition skips an LSN.
5. **Zero Missing Changes (LV and AVAD):** Every committed post-start item is
   delivered to at least one worker with zero AVAD pre-start leaks.
6. **Balanced Quiescence and Zero Leaks:** After faults pause, `owned_total == active_ranges`,
   `max - min <= 1`, **0** steals occur across 20 quiescent scan cycles,
   `lag == 0` after full fleet `stop()`, and zero consumer tasks leak.

### 5.2 Seed Corpus and Replay

- **PR gate:** Fixed 7-seed regression corpus (including promoted seed `20019`:
  `split -> pre-split fence -> merge-back -> SIGKILL -> same-name restart -> expired fence clear`)
  plus `100` rotating seeds (`dst_multi_worker_seeded_100_runs`).
- **Instant replay:** `CFP_MW_SIM_SEED=<u64 or 0xHEX>` replays any failing seed
  identically; `CFP_MW_SIM_SEEDS=<N>` scales nightly soak batches.

---

## 6. Tier 3 — Black-Box Behavioral Specs (`cosspec`)

All 14 specs live in `cosspec` (`change_feed_processor` spec module) and run on
`inmemory` (`SingleRegion`, `MultiRead`, `MultiWrite`) and `live`:

| ID | Spec Name | Profile / Capabilities | Observable Contract |
| --- | --- | --- | --- |
| `E-MW-01` | `multi_worker_latest_version_rebalances_and_delivers_all_changes_across_scale_out_and_scale_in` | `#[profile(multi_partition)]` (`ranges >= 4`) | 1 -> 3 scale-out and 3 -> 2 graceful scale-in balance within `±1` and deliver exact final versions across 36 items with zero missing changes. |
| `E-MW-02` | `multi_worker_all_versions_and_deletes_delivers_every_event_across_rebalance` | `#[profile(multi_partition)]` + `#[requires(FullFidelityChangeFeed)]` | `HttpTap` confirms `A-IM: Full-Fidelity Feed`; union of worker streams delivers every Create, Replace, and Delete in order across scale-out and scale-in. |
| `E-MW-03` | `multi_worker_crash_takeover_recovers_orphaned_leases_without_data_loss` | `#[profile(empty)]` | Worker 1 drops with writes cut off (`owner` stays set); Worker 2 takes over after `lease_expiration_interval` and delivers all post-crash writes. |
| `E-MW-04` | `multi_worker_max_scale_count_caps_ownership_and_surfaces_unowned_leases` | `#[profile(multi_partition)]` | 2 capped workers (`max_scale_count = 1`) own `1` each via lifecycle hooks and `ChangeFeedProcessorMonitor::leases()` shows `ranges - 2` unowned leases; joining an uncapped worker claims all remaining leases and drains all writes. |
| `E-MW-05` | `multi_worker_duplicate_worker_name_is_fenced_and_reported` | `#[profile(multi_partition)]` | 2 live twins sharing one `worker_name` balance within `±1` via lifecycle hooks, both notify `with_error_handler` with `409 Conflict` `duplicate_worker_name` (`lease_token: None`), and deliver all writes. |
| `E-MW-06` | `multi_worker_partition_split_fences_parent_and_distributes_children` | `#[profile(empty)]` + `#[requires(SimpleSplitMerge)]` | `HttpTap` proves Stage 2 Pre-Split CAS Fence (`splitting: true`) precedes child `CreateItem`s and parent `DeleteItem`; 2 workers balance `[1, 1]` with zero missing writes. |
| `E-MW-07` | `multi_worker_split_respects_max_scale_count_until_second_worker_joins` | `#[profile(empty)]` + `#[requires(SimpleSplitMerge)]` | Worker 1 (`max_scale_count = 1`) stays capped at `1` child after `1 -> 2` split with `1` unowned until Worker 2 joins and acquires child #2. |
| `E-MW-08` | `multi_worker_physical_merge_preserves_independent_logical_leases` | `#[profile(empty)]` + `#[requires(SimpleSplitMerge)]` | 2 workers keep independent `[1, 1]` logical leases across physical merge and deliver all post-merge writes. |
| `E-MW-09` | `single_worker_executes_distinct_partition_callbacks_in_parallel_and_preserves_per_partition_order` | `#[profile(multi_partition)]` | 4-party async barrier passes (true parallel callbacks) while per-lease batches arrive strictly ordered and serial. |
| `E-MW-10` | `parallel_callbacks_isolate_panic_and_drain_cleanly_on_stop` | `#[profile(multi_partition)]` | Sync/async panic replays only the faulted lease; `stop()` cancels and joins all `>= 4` blocked parallel callbacks and replays cancelled batches on restart. |
| `E-MW-11` | `concurrent_workloads_share_client_and_lease_container_with_full_isolation` | `#[profile(empty)]` + `#[requires(FullFidelityChangeFeed)]` | LV + AVAD workloads sharing 1 client, 1 monitored container, and 1 `/id` lease container isolate lifecycle (`stop()` on LV leaves AVAD running) and filter queries by `workloadKey`. |
| `E-MW-12` | `shared_lease_container_429_burst_does_not_cascade_across_workloads` | `#[profile(empty)]` | Fault-injected `429`s on Workload A's Deferred lease replaces never cause Workload B to lose ownership or miss items. |
| `E-MW-13` | `recreated_source_container_only_affects_its_workload_on_shared_lease_container` | `ExclusiveDatabase` | Deleting and recreating Source A isolates Workload A under a new container RID while Workload B on Source B continues untouched. |
| `E-MW-14` | `monitor_leases_and_lag_reflect_multi_worker_ownership_during_rebalance` | `#[profile(multi_partition)]` | `monitor.leases()` shows both active worker owners with `0` source HTTP reads and `estimate_lag()` reports `0` when caught up. |

---

## 7. Tier 4 — Live-Account Scale, Chaos, and Soak Qualification

Executed against provisioned Continuous-Backup multi-partition Cosmos DB
accounts (`SingleRegion` and `MultiWrite`):

| ID | Scenario | Pass Criteria |
| --- | --- | --- |
| `L-MW-01` | Live multi-worker LV and AVAD scale-out/in (`E-MW-01`, `E-MW-02`, `E-MW-04`, `E-MW-05`, `E-MW-09`, `E-MW-10`, `E-MW-11..14`) | Zero missing changes, balanced ownership (`±1`), zero unexpected `ERROR` logs, clean teardown. |
| `L-MW-02` | Live multi-worker physical split under active stealing (gated on shared driver split fix `Azure/azure-sdk-for-rust#5400`) | Zero missing changes, zero child continuation rewind, parent deleted cleanly. |
| `L-MW-03` | `MultiWrite` satellite region read and preferred-region switchover mid-stream | Zero missing writes across primary/secondary switchover; stable lease ownership. |
| `L-MW-04` | Shared `/id` lease container RU benchmark (default indexing vs. `/payload/*` excluded) | Measured `RequestCharge` validates Section 6.2 sizing guidance. |
| `L-MW-05` | Multi-hour AKS pod `SIGKILL` and rolling-restart soak | Bounded memory (`<= K` pages), zero stranded leases, zero missing changes, lag converges to `0`. |

---

## 8. Anti-Flake and Completeness Rules

1. **Zero real-time sleeps in Tiers 1–2:** Timing tests advance `FakeClock`
   explicitly; every multi-worker race reproduces via `CFP_MW_SIM_SEED`.
2. **Multi-region readiness barriers in Tier 3–4:** Live multi-region container
   creations pass through metadata and per-region data-plane readiness checks.
3. **Exact completeness assertions:** Delivery tests verify exact per-ID
   version/event sets rather than weak count thresholds.
4. **Control-plane `429/3200` awareness on live accounts:** Run live `cosspec`
   suites with `--test-threads 1` to stay within Cosmos DB control-plane
   metadata budgets.
5. **TLA+ mutation gates are mandatory:** Both `M-SPL-01` and `M-BAL-01` must
   fail with expected counterexamples before trusting green TLC runs on Models
   A and B.
