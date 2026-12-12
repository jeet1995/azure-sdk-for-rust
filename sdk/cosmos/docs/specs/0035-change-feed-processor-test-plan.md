# Change Feed Processor Test Plan

**Status:** Draft  
**Date:** 2026-12-09  
**Crates:** `azure_data_cosmos`, `azure_data_cosmos_driver`  
**Governing Spec:** `0034-change-feed-processor.md`  
**Feature Gate:** `unstable_change_feed_processor`

## Table of Contents

- [1. Purpose and Verification Philosophy](#1-purpose-and-verification-philosophy)
- [2. Verification Tiers](#2-verification-tiers)
- [3. Tier 1 — Deterministic Driver Unit Tests (`FakeClock`)](#3-tier-1--deterministic-driver-unit-tests-fakeclock)
- [4. Tier 2 — Seeded Deterministic Simulation Testing (DST)](#4-tier-2--seeded-deterministic-simulation-testing-dst)
- [5. Tier 3 — Behavioral and Fault-Recovery Specs (`cosspec`)](#5-tier-3--behavioral-and-fault-recovery-specs-cosspec)
- [6. Tier 4 — Live-Account Qualification](#6-tier-4--live-account-qualification)
- [7. Optional Formal Model Checking (TLA+ / Stateright)](#7-optional-formal-model-checking-tla--stateright)
- [8. Verification Discipline and Anti-Flake Rules](#8-verification-discipline-and-anti-flake-rules)

---

## 1. Purpose and Verification Philosophy

This test plan validates every contract, safety invariant, liveness loop, wire
guarantee, and failure mode defined in `0034-change-feed-processor.md`.

Rather than relying on manual enumeration of distributed edge cases or slow
wall-clock sleeps, verification stacks **four complementary tiers**:

1. **Deterministic boundary unit tests (`FakeClock`)** prove exact millisecond
   timing boundaries, configuration validation, and error classification with
   zero real-time flakes.
2. **Seeded Deterministic Simulation Testing (DST)** drives the **real**
   `SupervisorActor`, `LeaseActor`, and `PollQueue` runtime across thousands of
   randomized fault schedules and checks four global invariants after every step
   with instant deterministic seed replay.
3. **Executable behavioral specs (`cosspec` `#[spec_test]` + `HttpTap`)**
   validate public `azure_data_cosmos` behavior and wire-level guarantees across
   the hosted in-memory emulator, legacy emulator, and live accounts (following
   `0033-cosmos-spec-tests.md` and `0028-functional-e2e-testing.md`).
4. **Live-account qualification** covers service-only features (`AVAD`
   delete/TTL metadata, `If-Modified-Since` timestamp start, physical service
   splits).

---

## 2. Verification Tiers

| Tier | Harness / Backend | Primary Evidence | Speed | Intended Execution |
| --- | --- | --- | --- | --- |
| **1 — Unit** | Driver tests with `FakeClock` & in-memory store | Exact boundary transitions, monotonic math, panic isolation | Milliseconds | Every PR / local loop |
| **2 — DST** | Seeded RNG + `FakeClock` + fault-injecting `ChangeFeedLeaseStore` on real runtime | 4 global invariants across randomized fault & topology interleavings | Seconds (PR seed batch); minutes (nightly fuzz) | Every PR (fixed + rotating seeds) & nightly |
| **3 — `cosspec` E2E** | `#[spec_test]` + `HttpTap` + `FaultInjectionRule` over hosted emulator / legacy emulator / live | Public API behavior, wire request counts, recovery liveness, diagnostics | Seconds | Every PR & CI matrix |
| **4 — Live-Only** | Provisioned Azure Cosmos DB account | Real `AVAD` metadata, `If-Modified-Since`, real physical partition splits | Minutes | Opt-in / nightly live pipeline |

---

## 3. Tier 1 — Deterministic Driver Unit Tests (`FakeClock`)

All tests use injectable `FakeClock` (independent monotonic `Instant` and UTC
wall-clock controls) with zero real sleeps.

### 3.1 Configuration & Schema Validation

| ID | Scenario | Expected Assertion |
| --- | --- | --- |
| `U-CFG-01` | Blank or invalid `workload_name` (leading/trailing whitespace, control chars, `/`, `\`, `?`, `#`, `:`, or `> 512` bytes), blank `worker_name`, `Beginning`/`PointInTime` with `AVAD`, or zero/negative Deferred `max_interval` | `build()` returns `400 BadRequest` locally (zero I/O). |
| `U-CFG-02` | `lease_renew_interval < 1s`, or `lease_expiration_interval < 2 * lease_renew_interval` | `build()` returns `400 BadRequest`. Valid custom intervals (e.g., `30s` / `180s`) succeed. |
| `U-CFG-03` | Canonical lease IDs (`to_canonical_hex()`) for padded vs. trimmed EPK bounds (`"80"` vs. `"8000"`) | Produce identical canonical IDs; never create duplicate overlapping leases. |
| `U-CFG-04` | Unknown JSON fields in `.info`, `.lock`, `<min>-<max>` vs. unknown `record_type`, blank `concurrency_token`, malformed RFC 3339 timestamp | Unknown extra fields ignored (rolling-upgrade safe); unknown `record_type`, blank token, or malformed timestamp fail closed with `400 BadRequest` (zero panics). |

### 3.2 Clock-Skew Immunity & Monotonic Timing Boundaries

| ID | Scenario | Expected Assertion |
| --- | --- | --- |
| `U-CLK-01` | Wall-clock UTC jumps forward `+2h` and backward `-2h` while a lease is owned | Heartbeat, `300s` Deferred flush, self-authority cap, and foreign takeover remain completely unaffected (100% monotonic). |
| `U-CLK-02` | Foreign-owned lease observed with unchanged `concurrency_token` at exact `lease_expiration_interval` vs. `+ 1ns` | Not eligible at exact boundary; eligible at boundary `+ 1ns`. Token change resets observation timer. |
| `U-CLK-03` | Bootstrap `.lock` observed unchanged at exact `60s` vs. `60s + 1ns`; owner renews every `15s` | Waiter resets timer on each `15s` renewal; steals via conditional `replace` only after `60s + 1ns` unchanged. Renewal `412`/`404` aborts new creates cleanly. |
| `U-CLK-04` | Pre-RPC expiry anchor (Gray & Cheriton): heartbeat `replace` starts at `t=0`, response delayed `20s`, returns `Applied` at `t=20s` | `last_heartbeat_monotonic` is `t=0` (not `t=20s`), capping local authority at `t=0 + lease_expiration_interval`. |
| `U-CLK-05` | Checkpoint heartbeat piggyback: `Applied` Eager/Deferred `Ack` succeeds at `t=9s` | Stamps `last_heartbeat_at` and resets `last_heartbeat_monotonic` + `next_renewal` to `t+renew_interval` (no redundant heartbeat at `t=10s`). |
| `U-CLK-06` | Heartbeat `NotApplied` exhaustion while `< expiry` | Emits `Error`, preserves `doc`/`concurrency_token`, advances `next_renewal = min(now + renew_interval, expiry)` (no hot retry spin). |

### 3.3 Retry, Error Classification, & Safety Boundaries

| ID | Scenario | Expected Assertion |
| --- | --- | --- |
| `U-ERR-01` | Store retry backoff sleep hits `30s` deadline after confirmed `NotApplied` error | Helper returns `NotApplied` (never `Unknown`) and preserves valid ownership. |
| `U-ERR-02` | Custom store returns `LeaseStoreError::transient(err).with_retry_after(d)` | Retry waits `min(d, remaining_budget)` instead of default `100..1600ms`. |
| `U-ERR-03` | Source read `6s` timeout & `Retry-After` matrix (`429`, `5xx`, zero, missing, `400`) | Retries up to 6 invocations only on `429`/`5xx` with positive `Retry-After`; respects full header delay. |
| `U-ERR-04` | Custom `ChangeFeedLeaseStore` panics during `read`, `list`, `create`, `replace`, or `delete` | Caught via `catch_unwind` → `LeaseStoreError::permanent` (`Unknown`); no `Mutex` poisoned; processor `Drop` never panics. |
| `U-ERR-05` | Overlapping `start()` while `Starting` / `Stopping`; failed `start()` immediate retry | Overlap returns `500 InternalServerError`; failed `start()` settles to `Stopped` **before** returning `Err`, so immediate retry starts cleanly. |
| `U-ERR-06` | `PollQueue` deduplication & reserve-before-poll cap (`K`) under 1,000 leases | At most `K` concurrent `GET /docs` calls and `<= K` buffered pages in RAM; duplicate wakeups never grow queue past `N` leases; round-robin FIFO fairness preserved. |

---

## 4. Tier 2 — Seeded Deterministic Simulation Testing (DST)

To discover multi-step distributed interleavings without manual guesswork, a
seeded simulation harness runs the **production** `SupervisorActor`,
`LeaseActor`, `Bootstrapper`, and `PollQueue` over `FakeClock`, a simulated
partitioned source feed (supporting live splits and merges), and a
fault-injecting `ChangeFeedLeaseStore`.

### 4.1 Injected Fault & Event Palette (Seed-Driven)

Each simulation seed randomly interleaves:

- **Store faults:** `429` (`NotApplied` + `retry_after`), pre-send drops
  (`NotApplied`), **committed-but-dropped `Unknown` writes** (store mutates
  state and advances `concurrency_token`, then returns `LeaseStoreError::transient`
  with `write_not_applied = false`), **uncommitted `Unknown` writes** (store
  does *not* mutate state, returns `Unknown`), `ConcurrencyMismatch`, `NotFound`,
  store latency jitter, and occasional provider panics.
- **Source & host faults:** `304`, empty `200`, multi-page `200`, `410` splits
  (2-way and 4-way, including nested/interrupted splits), `410` physical merges,
  `429`/`5xx` range-refresh errors, decode failures, handler `Err`s/panics, and
  slow callbacks exceeding `lease_renew_interval`.
- **Lifecycle & clock chaos:** Random `stop()` / `start()` restarts mid-bootstrap,
  mid-split, and mid-Deferred-window, plus random `+2h` / `-2h` UTC wall-clock
  jumps.

### 4.2 The 4 Global Invariants (Asserted Continuously per Seed)

| Invariant | Assertion |
| --- | --- |
| **1. Coverage Safety** | At every step after `.info` creation, the union of lease ranges in storage tiles `["", "FF")` with **zero coverage gap** (even across partial split crashes). |
| **2. Monotonic Progress Safety** | No child lease (from a split) and no re-acquired lease ever rewinds `continuation_token` past a durably confirmed checkpoint; every committed source item is delivered to the handler at least once. |
| **3. Single-Owner Safety** | No two active actors commit conflicting mutations on valid authority; any actor whose `last_heartbeat_monotonic + lease_expiration_interval` elapses cancels polling before a peer can legally take over; no lease ever receives two concurrent in-flight callbacks. |
| **4. Liveness (Quiescence Convergence)** | When fault injection pauses at the end of a seed and `FakeClock` advances, every partition range is eventually owned (`owned_lease_count == active_ranges`), zero leases remain wedged/stranded, and all partitions catch up to the latest source LSN (`estimated_lag == 0`). |

### 4.3 Seed Policy & Reproducibility

- Every PR runs a fast fixed regression corpus plus a deterministic batch of
  `>= 100` simulation seeds (total runtime `< 5s`).
- Any failing seed prints its exact `u64` seed and minimal event log so running
  `CFP_SIM_SEED=<seed>` reproduces the failure deterministically in milliseconds.
- Every discovered regression seed is promoted into the permanent regression
  corpus.

---

## 5. Tier 3 — Behavioral and Fault-Recovery Specs (`cosspec`)

Executable, implementation-independent `#[spec_test]` scenarios targeting only
the public `azure_data_cosmos` API over hosted emulator, legacy emulator, and
live accounts using `ExclusiveContainer`, `FaultInjectionRule`,
`#[requires(SimpleSplitMerge)]`, and `HttpTap` wire evidence.

### 5.1 Core Processing & Lifecycle

| ID | Scenario | Observable Expected Result |
| --- | --- | --- |
| `E-CORE-01` | Multi-wave ingestion under `Eager` **and** default `Deferred` | Every written item delivered at least once; `stop()` atomically flushes dirty Deferred checkpoint + clears `owner = null`; restart delivers only post-stop items (zero replay). |
| `E-CORE-02` | Recreated source container (before `start()` vs. while running) | Before `start()`: bootstrap retains refreshed `ContainerReference` and polls/splits cleanly past Poll 1. While running: old checkpoints never bleed onto new RID; restart bootstraps new workload cleanly. |
| `E-CORE-03` | Handler error & panic replay (at-least-once) | Failing or panicking callback does not advance checkpoint; subsequent retry delivers exact batch and advances once handler returns `Ok(())`. |
| `E-CORE-04` | Concurrent / repeated `start()` & `stop()`, dropped futures | Repeated `start()` when `Running` is no-op; concurrent `stop()` shares one outcome; clean release confirmed via `owner == null`. |

### 5.2 Fault-Recovery Liveness Matrix

| ID | Injected Fault | Observable Recovery Assertion |
| --- | --- | --- |
| `E-REC-01` | Heartbeat `Unknown` write drop / `412` | Lease exits (`LeaseLost`), `SupervisorActor` re-arms scan, re-acquires after `lease_expiration_interval`, and resumes processing new items. |
| `E-REC-02` | `6× 429` exhausting Deferred checkpoint retries | Lease stays active (never wedges), keeps processing items, persists on next eligible turn and on `stop()` flush. |
| `E-REC-03` | `410` split paired with transient `503`/`429` on `pkranges` | Transient error propagates & retries cleanly; split completes, parent deleted, children acquired and drain all post-split writes. |
| `E-REC-04` | Interrupted partial split (some children created + progressed before parent deleted), including `lease_verification_enabled_on_restart = true` | Restart completes remaining split idempotently without overwriting or rewinding progressed children; zero data loss. |
| `E-REC-05` | Physical partition merge (`410` with 1 overlapping range) | Logical bounds & cursor preserved without widening; polling continues smoothly. |
| `E-REC-06` | Partial failure during multi-lease acquisition scan | Earlier acquired leases start immediately; remaining leases are acquired on the next scan. |

### 5.3 `CosmosDbLeaseStore` Wire Evidence (`HttpTap`)

| ID | Scenario | Wire / Behavioral Assertion |
| --- | --- | --- |
| `E-WIRE-01` | Single-page `CosmosDbLeaseStore::list` | Exactly **1** query HTTP request (no second `list()` / `resolve_query_plan` round-trip when query plan drains). |
| `E-WIRE-02` | Post-send dropped write (`408` / `500` / TCP reset after commit) on `create`/`replace`/`delete` | Driver does **not** issue a silent second attempt (`HttpTap` confirms 1 attempt); surfaces `LeaseStoreError::transient` (`write_not_applied = false`), never a fake `AlreadyExists`/`ConcurrencyMismatch`/`NotFound`. |
| `E-WIRE-03` | `429` / service `503` on lease mutation | Driver retries normally; if exhausted, surfaces `LeaseStoreError::transient().with_write_not_applied()`. |
| `E-WIRE-04` | Lease container with positive `defaultTtl` or non-`/id` PK, plus custom store validation | `LeaseStoreOptions::CosmosDb` rejects positive `defaultTtl` and non-`/id` PKs via `validate()`; `LeaseStoreOptions::Custom` invokes the custom store's `validate()` hook during bootstrap and monitoring. |
| `E-WIRE-05` | `DiagnosticsHandler` registered on both monitored and lease `CosmosClient`s | Monitored handler receives source feed completions; lease handler receives lease store completions. |
| `E-WIRE-06` | `stop()` with dirty Deferred progress (`!is_splitting`) | `HttpTap` confirms **1** conditional `replace` per lease (atomic Flush + Release), not 2. |
| `E-WIRE-07` | Readable Cosmos lease documents, fail-fast ID validation, & binary fallback | CFP records persist with direct validated readable IDs (`cfp:<workload_key>:<id>`) and nested JSON `payload` (queryable via SQL in Data Explorer); invalid characters (`/`, `\`, `?`, `#`, `:`, controls) or `> 1,023`-byte IDs fail fast with permanent `NotApplied` `400 BadRequest`; arbitrary non-JSON binary payloads round-trip cleanly via `payload_b64` fallback. |

### 5.4 `ChangeFeedProcessorMonitor` & Stuck-Worker Observability

| ID | Scenario | Observable Expected Result |
| --- | --- | --- |
| `E-MON-01` | `ChangeFeedProcessorMonitor::leases()` across active, unowned, and uninitialized workloads | Executes **0** source-container HTTP requests (`HttpTap` confirmed); uninitialized → `[]`; returns `lease_token`, `owner`, `last_heartbeat_at`, `processed_at`, `has_checkpoint`; logs `WARN` if coverage gap/unexpected overlap exists. |
| `E-MON-02` | `ChangeFeedProcessorMonitor::estimate_lag()` across `LatestVersion` & `AVAD` (empty container, `continuation == null`, `304`, pending items, empty `200` pages, LSN `> u32::MAX`) | Uninitialized → `0`; `null` continuation → sentinel `1`; `304` → `0`; empty `200` re-polls (never premature `0`); non-empty `200` compares `u64` GLSN (`SessionTokenSegment::global_lsn()`) and clamps to `>= 1` under LSN skew. |
| `E-MON-03` | Separate `ChangeFeedProcessorMonitor` encounters `410` after an external split | Refreshes overlapping ranges once and retries instead of staying pinned at lag `1`. |
| `E-OBS-01` | 3-hop drill-down (`ChangeFeedProcessorMonitor` → `processor.status()` → `cfp.*` logs) across all 5 stuck-worker modes | `leases()`/`estimate_lag()` points to offending `owner` + stale `processed_at` + `lag > 0`; worker `status()` exposes `config`, `container_rid`, `WaitingOnHostCallback` with growing `activity_duration` & `time_since_last_checkpoint` while `time_since_last_heartbeat` stays recent; idle container shows `Idle` + `total_estimated_lag == 0`; repeated error shows `consecutive_errors > 0` + `last_error` (`activity_id`) + compact single-line `WARN` `cfp.failure` + `cfp.lease_store_op` + `cfp.batch_completed` (`callback_duration_ms`). |

---

## 6. Tier 4 — Live-Account Qualification

Run against a provisioned Azure Cosmos DB account (opt-in / nightly) for
behaviors the in-memory emulator cannot reproduce identically:

- Real `AllVersionsAndDeletes` metadata (`Create`, `Replace`, `Delete`,
  `time_to_live_expired`, `previous_image_lsn`, delete `id`/`partition_key`).
- `PointInTime` (`If-Modified-Since`) start semantics.
- Physical service partition splits via `force_split_and_wait_with_target`.
- Large-partition scale smoke check (verifying `PartitionKeyRangeCache`
  incremental paging, `K`-bounded poller memory ceiling, and configurable
  `lease_renew_interval` / `lease_expiration_interval` RU reduction).

**Post-v1 Custom Store Conformance Helper:** Providing a reusable contract-test
helper (`verify_lease_store(&store)`) so customers can validate external custom
stores (Blob, DynamoDB, Spanner, SQL, Redis) against CFP's OCC/ABA/paging rules
is tracked in `Azure/azure-sdk-for-rust#5757`.

---

## 7. Optional Formal Model Checking (TLA+ / Stateright)

Before multi-worker rebalancing lands (and optionally during single-worker
implementation), the ~120-line abstract lease protocol (`acquire`, `heartbeat`,
`checkpoint`, `split_create_children`, `split_delete_parent`, `stop`, `crash`,
and `Unknown` commit-or-drop) maps directly onto a small-scope **TLA+ (TLC)** or
Rust **Stateright** model checking the exact same 4 global invariants from §4.2
across 2 workers and 1 split. Any counterexample trace discovered by model
checking is immediately added as a permanent Tier 1 / Tier 2 regression case.

---

## 8. Verification Discipline and Anti-Flake Rules

- **Bounded waits everywhere:** Every test barrier or channel await uses an
  explicit timeout so regressions fail fast instead of hanging CI.
- **Zero real-time latency assertions:** Never assert wall-clock upper bounds
  (such as `< 8s`) in unit or emulator tests; verify timing deterministically
  via `FakeClock`.
- **Mutation-check critical tests:** Before merging, intentionally break each
  high-risk invariant once locally (e.g., skip re-arming `SupervisorActor` scan
  on `LeaseLost`, rewind a progressed child during partial split, or omit the
  `CosmosDbLeaseStore` ambiguous-retry opt-out) and verify the corresponding
  Tier 2 / Tier 3 test fails immediately.
- **No silent skips:** Blocked environment cells or prerequisites are reported
  explicitly, never skipped and counted as passes.
