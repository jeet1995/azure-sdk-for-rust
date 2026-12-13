# Azure Cosmos DB Change Feed Processor — Multi-Worker Scaling and Concurrent Workloads

**Status**: Implemented (behind `unstable_change_feed_processor`)  
**Date**: 2026-12-11  
**Feature gate**: `unstable_change_feed_processor` (off by default)  
**Target crates**: `azure_data_cosmos`, `azure_data_cosmos_driver`, `cosspec`  
**Predecessors**: `specs/0034-change-feed-processor.md`, `specs/0035-change-feed-processor-test-plan.md`  
**Companion Test Plan**: `specs/0037-change-feed-processor-multi-worker-test-plan.md`

## Table of Contents

- [1. Motivation, Goals, and Non-Goals](#1-motivation-goals-and-non-goals)
- [2. End-to-End Topology and Integration Boundaries](#2-end-to-end-topology-and-integration-boundaries)
- [3. Multi-Worker Lease Ownership, Fencing, and Balancing](#3-multi-worker-lease-ownership-fencing-and-balancing)
- [4. Multi-Worker Split and Merge Safety (Pre-Split CAS Fence)](#4-multi-worker-split-and-merge-safety-pre-split-cas-fence)
- [5. Per-Worker Parallel Callback Execution (Internal K-Bounded)](#5-per-worker-parallel-callback-execution-internal-k-bounded)
- [6. Concurrent Workloads (Same Process and Shared Lease Container)](#6-concurrent-workloads-same-process-and-shared-lease-container)
- [7. Public API, Wire Schema Evolution, and Diagnostics](#7-public-api-wire-schema-evolution-and-diagnostics)
- [8. Formal Verification and Test Summary](#8-formal-verification-and-test-summary)
- [9. Key Decisions, Alternatives, and Risks](#9-key-decisions-alternatives-and-risks)

---

## 1. Motivation, Goals, and Non-Goals

The single-worker Change Feed Processor baseline (`specs/0034-change-feed-processor.md`)
established `SupervisorActor`, `LeaseActor`, `PollQueue`, `CosmosDbLeaseStore`,
and `ChangeFeedProcessorMonitor`. Production workloads require three additional
capabilities built directly on top of that architecture as one unified Change
Feed Processor:

1. **Horizontal multi-worker scaling:** Multiple worker pods or processes
   sharing one `workload_name` automatically divide and rebalance partitions on
   scale-out, scale-in, rolling deployments, and crashes without steal
   flapping, thundering herds, duplicate `worker_name` split-brain, or
   split-time checkpoint rewinds.
2. **Per-worker parallel callback execution:** A single worker owning many
   partitions with I/O-bound handlers runs callbacks concurrently across
   distinct partitions rather than serializing all batches behind a 1-at-a-time
   host loop, while preserving strict per-partition ordering and bounded RAM.
3. **Concurrent workloads:** Applications run multiple distinct `workload_name`
   processors inside one process (sharing `CosmosClient` and `CosmosRuntime`)
   and/or share one `/id`-partitioned Cosmos DB lease container with strict
   isolation, predictable RU budgets, and contained `429` blast radius.

### Goals

- **Zero-registry, backend-agnostic balancing:** Multi-worker load balancing
  works identically across `CosmosDbLeaseStore` and any custom
  `ChangeFeedLeaseStore` using only existing `list` and conditional `replace`
  primitives plus local monotonic clocks (zero UTC wall-clock math and zero
  fleet-membership tables).
- **Flap-free Java-parity balancing:** Adopt the Cosmos DB Java SDK
  `EqualPartitionsBalancingStrategy` (`target = ceil(L / W)`, non-greedy
  multi-worker acquisition, at most **1** active steal per scan with
  `donor_count > target - (needed > 1 ? 1 : 0)`), keeping monotonic expiry and
  adding `owner_instance_id` duplicate-name fencing, `splitting` steal
  exclusion, and randomized candidate/victim selection.
- **Provably monotonic splits under active stealing:** Close the active-steal
  vs. split race with a 4-step Pre-Split CAS Fence (`splitting: true`),
  exhaustively model-checked in TLA+ before implementation.
- **Zero-config, bounded-RAM per-worker parallelism:** Run callbacks
  concurrently across distinct partitions bounded internally by `K`
  (`DEFAULT_POLLER_COUNT = 8`), exposing zero public concurrency knobs.
- **Safe concurrent workloads:** Guarantee strict lifecycle, state, and
  diagnostic isolation when multiple workloads share a process or a `/id` lease
  container.

### Non-Goals

- **Native / C ABI (`azure_data_cosmos_driver_native`) bindings:** Out of scope
  here; tracked separately under GoV2 CFP (`Azure/azure-sdk-for-rust#5646`).
- **Exactly-once delivery:** Delivery remains **at-least-once** per partition;
  active steals and crashes can replay pending batches.
- **Pluggable custom load-balancing traits:** Only `EqualPartitions` with
  `min`/`max` scale caps and per-cycle acquire caps is exposed.
- **Cross-partition global ordering:** Ordering holds strictly within each
  physical partition (and across parent-to-child splits), never across distinct
  partitions.
- **Non-`/id` lease container partition keys:** Lease containers remain `/id`
  partitioned for compatibility with existing Cosmos DB CFP lease containers.

---

## 2. End-to-End Topology and Integration Boundaries

```mermaid
flowchart TB
  subgraph ProcessA["Process / Pod A (shared CosmosClient + CosmosRuntime)"]
    subgraph W1["Workload 'billing' — Worker A1"]
      SupA1["SupervisorActor<br/>(EqualPartitions balancer,<br/>owner_instance_id, jittered scan)"]
      LAA1["LeaseActor × N1<br/>(4-step fenced split)"]
      PQA1["PollQueue + K pollers<br/>(internal buffer & drain)"]
      HostA1["SDK Callback Dispatcher (internal K bound)<br/>Concurrent callbacks across distinct leases"]
      SupA1 --> LAA1
      SupA1 --> PQA1
      PQA1 -->|"next_batch() × K"| HostA1
      HostA1 -->|"Ack / Abandon"| LAA1
    end
    subgraph W2["Workload 'audit' — Worker A-audit"]
      SupA2["Independent Runtime<br/>(isolated workload_key, CancellationSignal, PollQueue)"]
    end
  end

  subgraph ProcessB["Process / Pod B"]
    subgraph W1B["Workload 'billing' — Worker B1"]
      SupB1["SupervisorActor<br/>(EqualPartitions balancer)"]
      LAB1["LeaseActor × N2"]
      PQB1["PollQueue + K pollers"]
      HostB1["SDK Callback Dispatcher (internal K bound)"]
      SupB1 --> LAB1
      SupB1 --> PQB1
      PQB1 -->|"next_batch() × K"| HostB1
      HostB1 -->|"Ack / Abandon"| LAB1
    end
  end

  subgraph Cosmos["Cosmos DB (or Custom ChangeFeedLeaseStore)"]
    Src["Monitored Container<br/>(shared PartitionKeyRangeCache per client)"]
    LeaseC["Shared Lease Container (/id PK)<br/>cfp:<workload_key_billing>:<record_id><br/>cfp:<workload_key_audit>:<record_id>"]
  end

  PQA1 & PQB1 & SupA2 -->|"GET /docs"| Src
  SupA1 & LAA1 & SupB1 & LAB1 -->|"WHERE workloadKey = billing"| LeaseC
  SupA2 -->|"WHERE workloadKey = audit"| LeaseC
```

### Component Boundary Summary

| Component | Crate | Scope |
| --- | --- | --- |
| `ChangeFeedLeaseStore` trait | `azure_data_cosmos_driver` | Unchanged; existing `validate`/`read`/`list`/`create`/`replace`/`delete` suffice. |
| `LeaseDocument` wire schema | `azure_data_cosmos_driver` | Strictly additive serde-default fields: `owner_instance_id: Option<String>` and `splitting: bool`. |
| `balancer` module | `azure_data_cosmos_driver` | Pure, deterministic `EqualPartitions` balancing strategy + SplitMix64 `BalancerRng` (`±15%` scan jitter, shuffling, random tie-breaking). |
| `ChangeFeedProcessorConfig` | `azure_data_cosmos_driver` | Additive Java-parity fields: `lease_acquire_interval`, `min_scale_count`, `max_scale_count`, `max_leases_to_acquire_per_cycle`. |
| `SupervisorActor` | `azure_data_cosmos_driver` | Per-`start()` UUIDv4 `owner_instance_id`, single-pass monotonic classification, `EqualPartitions` balancing, fixed `±15%` jittered scans, duplicate `worker_name` detection, and `splitting == true` interrupted-parent recovery. |
| `LeaseActor` | `azure_data_cosmos_driver` | Stage 2 Pre-Split CAS Fence (`splitting: true`), continuation freeze while splitting, merge-back fence-clear guard, and clearing `owner_instance_id` on release. |
| `PollQueue` / `BatchAckHandle` | `azure_data_cosmos_driver` | Unchanged ordering protocol; adds RAII `ActiveHandlerGuard` updating `active_handler_count` in `StatusRegistry`. |
| `ChangeFeedProcessor<T>` | `azure_data_cosmos` | Concurrent callback dispatcher (spawns tracked tasks owning `BatchAckHandle`, zero host semaphore), join-before-`runtime.stop()` shutdown, lifecycle notification loop (`LeaseStolen` -> `lease_acquired_handler`, `DuplicateWorkerName` -> `error_handler`), and Java-parity builder options. |

---

## 3. Multi-Worker Lease Ownership, Fencing, and Balancing

### 3.1 Zero-Registry Lease Classification (Single Pass per Scan)

Each worker generates a fresh random UUIDv4 **`owner_instance_id`** on every
`start()` call (re-generated on every `stop()` to `start()` cycle). On every
scan, `SupervisorActor` pages through `list(workload_key)` and classifies every
listed lease using **local monotonic time only**:

| Classification | Condition | Eligible to Acquire / Steal? | Counts Toward Active Fleet `W`? |
| --- | --- | --- | --- |
| **Interrupted split parent (with children)** | Strictly narrower child sub-leases exist in the same `list()` snapshot | Never stolen while active; finished via `try_finish_interrupted_parent` when unowned or expired (`> lease_expiration_interval`). | Excluded from `L` (does not inflate target share). |
| **Mine (Active)** | `active_leases.contains_key(&lease.id)` | Already owned locally. | Yes (`self` is always included in `W`). |
| **Available — Unowned** | `lease.owner.is_none()` (and not `splitting`) | Yes, immediately (`0s`, Priority 1). | No. |
| **Available — Expired** | `lease.owner.is_some()` (and not `splitting`) AND `observed_tokens[id]` has identical `concurrency_token` for `now - first_seen > lease_expiration_interval` | Yes, immediately (Priority 1, alongside Unowned). | No (owner is dead or partitioned). |
| **Active Foreign (Splitting)** | Active peer (`<= lease_expiration_interval`) AND `lease.splitting == true` (no children in snapshot yet) | Never stolen (prevents split interference; see Section 4). | Yes (counted in donor's active total for fairness, excluded from stealable victims). |
| **Active Foreign (Stealable)** | Active peer (`<= lease_expiration_interval`) AND `!lease.splitting` | Stealable only when balancing deficit and donor surplus threshold hold (Priority 2). | Yes, keyed by `(owner, owner_instance_id)`. |

### 3.2 Duplicate `worker_name` Detection and Fencing

`worker_name` remains required on `ChangeFeedProcessorBuilder::new` (matching
Java and .NET). When a deployment mistakenly configures a static `worker_name`
across multiple live replicas:

1. Every lease acquisition, heartbeat, checkpoint, and pre-split fence stamps
   `owner: Some(worker_name)` and `owner_instance_id: Some(self.instance_id)`.
2. A clean crash-restart reusing the same pod name (`StatefulSet` pod-0) leaves
   the old lease with an unchanging ETag under the old `owner_instance_id`; it
   is never flagged as a duplicate and expires cleanly after
   `lease_expiration_interval`.
3. When two live workers share `worker_name`, a worker detects a live twin when
   either (a) a foreign lease with `owner == self.worker_name` and
   `owner_instance_id != self.instance_id` changes its `concurrency_token`
   across scans, or (b) a lease still in `self.active_leases` appears in
   `list()` owned by `self.worker_name` with a different `owner_instance_id`.
4. Observable reaction:
   - Active fleet counts key by `(owner, owner_instance_id)` so balancing does
     not collapse `W` to `1` or thrash.
   - Emit a rate-limited `ERROR` log (`cfp.duplicate_worker_name_detected`, at
     most once per `60s` monotonic) with `workload_name`, `worker_name`,
     `self_instance_id`, `peer_instance_id`, `container_rid`, and `lease_token`.
   - Push `ProcessorNotification::DuplicateWorkerName { peer_instance_id }`,
     which invokes the SDK `with_error_handler` callback (`lease_token: None`,
     `409 Conflict` `CosmosError` naming `worker_name` and `peer_instance_id`),
     and record `duplicate_worker_name_detected = true` on the driver's
     internal `StatusRegistry`.
5. Leases without `owner_instance_id` deserialize with `owner_instance_id: None`
   and remain distinct from `Some(self.instance_id)` in fleet keys.

### 3.3 `EqualPartitions` Balancing Algorithm (Java SDK Parity)

This specification adopts the Cosmos DB Java SDK
`EqualPartitionsBalancingStrategy` with four Rust safety properties: local
monotonic expiry, `(owner, owner_instance_id)` worker keys, `splitting == true`
exclusion, and randomized candidate/victim selection.

Let:

- `L` = count of live (non-superseded-parent) leases in the workload.
- `W` = distinct active `(owner, owner_instance_id)` keys owning `>= 1` active
  foreign lease, plus `self` (`W >= 1`).
- `my_count` = leases actively owned locally.
- `min_scale_count` (default `0`), `max_scale_count` (default `None`),
  `max_leases_to_acquire_per_cycle` (default `None`).

#### Step 1 — Target Calculation

```text
target = max(1, ceil(L / W))
if max_scale_count is Some(max) and target > max { target = max }
if min_scale_count > 0 and target < min_scale_count { target = min_scale_count }
needed = target - my_count   // signed
```

#### Step 2 — Acquire Available (Unowned or Expired) Leases First

If `available` is non-empty:

1. Start with `to_acquire = max(0, needed)`.
2. If `max_scale_count` is `None` and `to_acquire == 0`, set `to_acquire = 1`
   so an unowned or expired lease is never stranded when capacity is uncapped.
3. Clamp `to_acquire` by remaining `max_scale_count` headroom (`max - my_count`).
4. Apply per-cycle pacing:
   - If `max_leases_to_acquire_per_cycle` is `Some(cap)`:
     `to_acquire = min(to_acquire, cap)`.
   - Else if `to_acquire > 1 && W > 1`: `to_acquire = 1` (conservative
     non-greedy multi-worker clamp; a lone worker `W == 1` acquires all
     available leases immediately).
5. Shuffle `available` with the injectable RNG and attempt `try_acquire_lease`
   on the first `min(to_acquire, available.len())` leases, continuing through
   remaining candidates if an individual acquisition fails. Never steal an
   active lease during a scan that found available leases.

#### Step 3 — Otherwise, Steal at Most 1 Active Foreign Lease (Immediate CAS)

If `available` is empty, `needed > 0`, and `my_count < max_scale_count`:

1. Find the foreign worker(s) with the highest active lease count `donor_count`
   that own at least one stealable (`!splitting`) lease (tie-break randomly).
2. Apply Java's exact anti-flapping threshold:

   ```text
   threshold = target - (if needed > 1 { 1 } else { 0 })
   if donor_count > threshold {
       steal 1 random non-splitting lease from donor via immediate conditional CAS replace
   }
   ```

3. Otherwise take no action on this scan.

#### Why Java's Threshold Eliminates Flapping at `±1`

Trace `L = 5, W = 2` (`target = ceil(5 / 2) = 3`):

- `{5, 0}`: `needed = 3 > 1` -> `threshold = 2` -> `5 > 2` -> steal 1 -> `{4, 1}`.
- `{4, 1}`: `needed = 2 > 1` -> `threshold = 2` -> `4 > 2` -> steal 1 -> `{3, 2}`.
- `{3, 2}`: `needed = 1` (not `> 1`) -> `threshold = 3` -> `3 > 3` is false ->
  **0 steals, zero ping-pong**.

Under uniform caps, every executed steal has `donor_count >= my_count + 2`, so
the fleet's sum-of-squares imbalance score (`sum(count_w^2)`) strictly
decreases by at least `2` per steal and terminates at `max - min <= 1`.

#### Decision Table: `min_scale_count` and `max_scale_count` Interactions

| `min_scale_count` | `max_scale_count` | Validation at `build()` | Runtime Behavior |
| --- | --- | --- | --- |
| `0` (default) | `None` (default) | Valid | Equal split across active workers (`±1`); never strands unowned leases. |
| `m > 0` | `None` | Valid | Clamps `target >= m`. |
| `0` | `Some(M)` (`M >= 1`) | Valid | Worker never owns past `M`. If `W * M < L`, excess leases remain unowned in `ChangeFeedProcessorMonitor::leases()`; emits rate-limited `WARN` `cfp.leases_unowned_due_to_max_cap` and tracks the count in the driver's internal `StatusRegistry`. |
| `m > 0` | `Some(M)` | `m > M` -> `400 BadRequest` | Clamps `target` into `[m, M]` and never exceeds `M`. |

### 3.4 Scan Scheduling, Jitter, and Scale-In / Rolling Deployments

- **Fixed jittered periodic scans (no scan backoff):** `SupervisorActor` keeps
  periodic scans running at `effective_lease_acquire_interval * uniform(0.85, 1.15)`
  (deterministic under seeded RNG), waking earlier for `earliest_takeover` or
  immediately on `LeaseExitReason::SplitDeleted`. Steady-state scan backoff is
  intentionally omitted to keep scale-out and release discovery predictable;
  callers wanting fewer scan queries increase `with_lease_acquire_interval(...)`.
- **Graceful scale-in (`0s` handoff):** On `stop()`, `LeaseActor` executes a
  1-write atomic Flush+Release clearing `owner = None` and
  `owner_instance_id = None` (preserving `splitting = true` if already fenced).
  Surviving peers acquire released leases on their next scan with zero expiry
  wait and zero replay.
- **Ungraceful crash (`SIGKILL`):** Surviving workers observe unchanged
  `concurrency_token` across scans and take over once
  `now - first_seen > lease_expiration_interval` (strict monotonic `>`).
- **Immediate CAS steal trade-off:** Steals use 1 immediate conditional
  `replace` (Java/.NET parity). The victim discovers loss on its next store
  write (`<= lease_renew_interval`, or immediate `Eager` checkpoint); capping
  steals at **1** per scan bounds Deferred replay blast radius cleanly without
  multi-phase handoff complexity.

---

## 4. Multi-Worker Split and Merge Safety (Pre-Split CAS Fence)

### 4.1 The Stale-Child-Rewind Hazard Under Active Stealing

Under active stealing, a worker that lost ownership of parent lease `P` may not
have attempted a heartbeat yet when it receives `410/1002` (split):

1. Worker B holds `P` at ETag `e1`, durable `LSN = 5`.
2. Worker A steals `P` (`e1 -> e2`) and commits a checkpoint (`e2 -> e3, LSN = 6`).
3. Stale Worker B receives `410/1002`. Without a pre-split CAS fence, Worker B
   would call create-if-absent `store.create(child_L, LSN = 5)` — which cannot
   check `P`'s ETag — durably creating `child_L` at **`LSN = 5` (rewinding past
   `LSN = 6`!)** before Worker B's later conditional `delete(P, e1)` fails with
   `412`.

### 4.2 The 4-Step Fenced Split Protocol

```mermaid
flowchart LR
  P["Poller hits 410"] -->|"RecoverTopology"| S1["Stage 1: Refresh & clip online ranges<br/>(30s budget)"]
  S1 -->|"1 range (merge/remap)"| M["Keep lease & bounds -> Ok(Merged)"]
  S1 -->|"2+ ranges (split)"| S2["Stage 2: Pre-Split CAS Fence<br/>store.replace(P, expected=token, splitting=true)<br/>(freezes durable continuation)"]
  S2 -->|"ConcurrencyMismatch / NotFound / Unknown"| Lost["Zero children created!<br/>LeaseExit::Lost"]
  S2 -->|"Applied(new_token)"| S3["Stage 3: Create all unowned children<br/>from frozen durable doc (30s budget)"]
  S3 -->|"All children durable"| S4["Stage 4: Conditional delete P<br/>(expected=new_token, 30s capped by expiry)"]
  S4 -->|"Applied / NotFound"| Done["LeaseExit::SplitDeleted<br/>SupervisorActor scans immediately"]
```

1. **Stage 2 Pre-Split CAS Fence:** Before creating any child lease,
   `LeaseActor` conditionally replaces parent `P` (`expected_token = self.concurrency_token`)
   setting `splitting: true` while writing **only** `self.doc` (last durably
   confirmed continuation — never unsaved Deferred progress) and refreshing
   `last_heartbeat_at`.
   - On `ConcurrencyMismatch`, `NotFound`, `Unknown`, or expiry: **zero
     children are created** and the actor exits `LeaseExitReason::Lost`.
   - On `NotApplied` while authority remains valid: returns `RetryLater` with
     zero children created.
2. **Steal exclusion:** `SupervisorActor` never steals any active foreign lease
   with `splitting == true`.
3. **Continuation freeze & crash recovery:** Once `splitting == true`, no
   further checkpoints may advance `P`. If the owner stops gracefully or
   crashes between Stage 2 and Stage 4, a surviving worker observing `P` as
   unowned or expired (`> lease_expiration_interval`) finishes any missing
   children from `P`'s frozen durable continuation (re-resolving overlapping
   online ranges if zero children were created yet) and conditionally deletes
   `P`. If the underlying partition merged back to `P`'s exact range before any
   child was created, the worker conditionally clears the split fence (`splitting = false`)
   instead of deleting it, preserving `CoverageSafety`.
4. **Cost:** Exactly 1 extra conditional `replace` per physical partition split
   and 0 extra writes during steady-state polling or physical merges.

### 4.3 Physical Merges Under Multi-Worker Ownership

Logical leases (`[min, max)`) are never merged or deleted during a physical
partition merge: two workers owning adjacent logical leases `[00, 80)` and
`[80, FF)` both remap `410` onto the merged physical partition using EPK-scoped
change feed reads and remain independent units of balancing.

---

## 5. Per-Worker Parallel Callback Execution (Internal `K`-Bounded)

`PollQueue` marks a lease `checked_out = true` when a poller pops it and does
not return it until `BatchAckHandle::ack()` or `abandon()` completes. Thus at
most one batch per physical partition is ever prefetched or executing at a time.

```mermaid
flowchart LR
  PQ["PollQueue (N leases)<br/>checked_out enforces <=1 batch/lease"] -->|"K internal pollers<br/>(reserve 1 of K permits BEFORE GET)"| BQ["Ready-Batch Channel<br/>(each batch carries its permit)"]
  BQ -->|"next_batch()"| Pull["SDK Callback Dispatcher<br/>(no host semaphore needed)"]
  Pull -->|"spawn tracked task owning BatchAckHandle"| T1["Task 1: Lease L1<br/>decode -> drop raw -> catch_unwind(handler) -> ack"]
  Pull -->|"spawn tracked task owning BatchAckHandle"| TK["Task K: Lease LK<br/>decode -> drop raw -> catch_unwind(handler) -> ack"]
  T1 & TK -->|"ack / abandon / Drop releases driver permit"| PQ
```

| Property | Contract |
| --- | --- |
| **Public configuration** | None. No `with_max_concurrent_handlers` or `poller_count` knob is exposed; concurrency is bounded internally by `K` (`DEFAULT_POLLER_COUNT = 8`). |
| **Backpressure & RAM ceiling** | Enforced 100% by the driver: each poller acquires one of `K` semaphore permits **before** calling `GET /docs`, transfers that `SemaphoreGuardArc` onto `BatchAckHandle`, and holds it until `ack()`, `abandon()`, or `Drop`. The SDK dispatcher needs **no** host-side semaphore — once `K` batches are buffered or in flight, all `K` pollers pause automatically and `next_batch()` blocks until a callback completes. Total buffered + in-flight pages is strictly bounded to `<= K` (with raw `Vec<Bytes>` dropped before invoking `handler`). |
| **Error & panic isolation** | Each spawned wrapper decodes and runs `catch_unwind(AssertUnwindSafe(...))` independently; decode errors, handler `Err`, and sync/async panics abandon only that lease without stalling peer leases or leaking permits. |
| **Lease-loss isolation & minimal context** | `ChangeFeedProcessorContext` stays minimal (`lease_token()` and `diagnostics()` only). If a lease is stolen or expires mid-callback, its eventual `ack()` sees the closed `LeaseActor` channel (or `412` on Eager checkpoint) and completes as a clean no-op without mutating the thief's lease or affecting peer callbacks. |
| **Cooperative `stop()` sequencing** | On `stop()`: (1) signal `cancel_shared` to close dispatcher admission and cancel all `<= K` in-flight callback wrappers (dropping their `BatchAckHandle`s without calling `ack()`); (2) **await full join of all `<= K` callback tasks first**; (3) run `runtime.stop()` (close `PollQueue`, join `K` pollers, 1-write atomic Flush+Release for all owned leases). Zero callbacks remain executing when `stop().await` returns. |

---

## 6. Concurrent Workloads (Same Process and Shared Lease Container)

### 6.1 Multiple Processors in One Process (Shared `CosmosClient` / `CosmosRuntime`)

- **`CosmosClient` / `CosmosDriver` / `CosmosRuntime`:** Safely shared across
  multiple processors; reuses one HTTP connection pool and account topology
  cache.
- **`PartitionKeyRangeCache`:** Safely shared per container RID across
  workloads monitoring the same source container.
- **Lifecycle & state isolation:** Each processor owns its own
  `DriverProcessorRuntime`, `CancellationSource`, `PollQueue`, `StatusRegistry`,
  and `NotificationRingBuffer`. Calling `stop()` or `drop()` on Workload A
  never interrupts Workload B.
- **CPU / blocking handlers:** Offload blocking or CPU-heavy callback work onto
  `tokio::task::spawn_blocking` so `LeaseActor` heartbeat timers on the shared
  async runtime are not starved.

### 6.2 Multiple Workloads Sharing One `/id` Cosmos DB Lease Container

All records in a shared `/id` lease container use physical ID
`cfp:<workload_key>:<record_id>` and attribute `workloadKey = "<workload_key>"`.

- **Strict isolation:** Every `list()` filters by `WHERE c.workloadKey = @workloadKey`,
  every point op addresses `cfp:<workload_key>:<record_id>`, and every parsed
  record validates `WorkloadIdentity` and `feed_mode`. Deleting and recreating
  Source Container A changes `workload_key_A` (new container RID) without
  affecting Workload B.
- **Noisy-neighbor `429` containment:** `LeaseActor` retries `NotApplied`
  mutations honoring `Retry-After` up to `lease_expiration_interval` without
  spinning, and `±15%` scan jitter staggers peer scans.
- **Steady-state RU sizing model:**
  - Heartbeat writes/sec: `sum_i (L_i / lease_renew_interval_i)` (with
    `ContentResponseOnWrite::Disabled`, ~10–12 RU default or ~6–8 RU when
    `/payload/*` is excluded from indexing).
  - Balancing scan queries/sec: `sum_i (W_i / lease_acquire_interval_i)`
    (cross-partition `WHERE c.workloadKey = @workloadKey` across lease
    container physical partitions).

| Shared Lease Container Scenario | Total Leases (`sum L_i`) | Total Workers (`sum W_i`) | Heartbeats/sec (`10s` renew) | `list()` Scans/sec (`10s` acquire) | Operational Guidance |
| --- | --- | --- | --- | --- | --- |
| Small (3 workloads × 20 partitions × 2 workers) | 60 | 6 | 6/s (~60 RU/s) | 0.6/s (~5 RU/s) | Fits comfortably on 1 shared 400 RU/s lease container. |
| Medium (10 workloads × 100 partitions × 10 workers) | 1,000 | 100 | 100/s (~1,000 RU/s) | 10/s (~300–600 RU/s) | Shared autoscale lease container (4,000 RU/s) + exclude `/payload/*` and `/payload_b64/?` from indexing while keeping `/workloadKey/?` indexed. |
| Large (10 workloads × 1,000 partitions × 20 workers) | 10,000 | 200 | 1,000/s (~10,000 RU/s) | 20/s (~5,000+ RU/s) | Use dedicated lease containers per high-partition workload and raise `lease_renew_interval` (`30s`), `lease_expiration_interval` (`120s`), and `lease_acquire_interval` (`30s`). |

---

## 7. Public API, Wire Schema Evolution, and Diagnostics

### 7.1 Public Builder Additions (`azure_data_cosmos` — Java Parity)

| Builder Method | Java Counterpart | Default | Validation (`build()` -> `400 BadRequest`) |
| --- | --- | --- | --- |
| `with_lease_acquire_interval(interval: Duration)` | `setLeaseAcquireInterval` | `min(10s, lease_expiration_interval / 2)` (at least `1s`) | When set: `>= 1s`, monotonic-representable, `<= lease_expiration_interval / 2`. |
| `with_min_scale_count(min: usize)` | `setMinScaleCount` | `0` | If `max_scale_count` is set, `min <= max`. |
| `with_max_scale_count(max: NonZeroUsize)` | `setMaxScaleCount` | `None` (unlimited) | Type-safe `NonZeroUsize`; if `min_scale_count` is set, `min <= max`. |
| `with_max_leases_to_acquire_per_cycle(max: NonZeroUsize)` | `setMaxLeasesToAcquirePerCycle` | `None` (Java non-greedy `1`/cycle when `W > 1`) | Type-safe `NonZeroUsize`. |

### 7.2 Additive Lease Document Fields

```json
{
  "id": "-FF",
  "record_type": "lease",
  "workload_identity": { "...": "..." },
  "feed_mode": "latest_version",
  "feed_range": { "min": "", "max": "FF" },
  "owner": "worker-01",
  "owner_instance_id": "9d8a5f2b-4c3e-4b1a-8e2f-6a1b9c3d4e5f",
  "splitting": false,
  "continuation_token": "\"123\"",
  "last_heartbeat_at": "2026-12-11T21:00:00Z",
  "processed_at": "2026-12-11T20:59:55Z"
}
```

Both `owner_instance_id` (`#[serde(default, skip_serializing_if = "Option::is_none")]`)
and `splitting` (`#[serde(default, skip_serializing_if = "std::ops::Not::not")]`)
are strictly additive; lease records omitting either field deserialize with
`owner_instance_id = None, splitting = false`.

### 7.3 Diagnostics and Lifecycle Callback Extensions

The public SDK (`azure_data_cosmos`) exposes zero status-snapshot structs or
enums; multi-worker observability builds directly on `ChangeFeedProcessorMonitor`,
the three lightweight lease lifecycle callbacks on `ChangeFeedProcessorBuilder`,
and `cfp.*` structured logs:

| Surface | Additions | Purpose |
| --- | --- | --- |
| SDK `with_lease_acquired_handler` | Fires on both `LeaseAcquired` and `LeaseStolen` (exact 1:1 balance with `with_lease_released_handler`, which fires on `LeaseReleased` and `LeaseLost`). | Tracks active partition ownership per worker across scale-out, active stealing, splits, and scale-in inside `catch_unwind`. |
| SDK `with_error_handler` | Fires on `ProcessorNotification::Error` and `ProcessorNotification::DuplicateWorkerName` (`lease_token: None`, `409 Conflict` `CosmosError` with `worker_name` and `peer_instance_id`). | Surfaces operational faults and duplicate `worker_name` misconfigurations without polling or exposing a public status tree. |
| `ChangeFeedProcessorMonitor` | `leases()` (0 source RUs) and `estimate_lag()` | Observes fleet-wide lease ownership distribution, unowned leases under `max_scale_count`, and catch-up lag. |
| Driver `ProcessorNotification` | `LeaseStolen { lease_token, from_owner }`, `DuplicateWorkerName { peer_instance_id }` | Driver notification variants consumed by the SDK notification loop and driver tests (`StatusRegistry` remains driver-internal for unit/DST diagnostics). |
| `cfp.*` structured logs (`target: "azure_data_cosmos::change_feed"`) | `INFO` `cfp.rebalance_cycle` (`total_leases`, `leases_to_take`, covering both available acquisitions and steals), `INFO` `cfp.lease_stolen`, `INFO` `cfp.pre_split_fenced`, `WARN` `cfp.leases_unowned_due_to_max_cap` (60s rate-limited), `ERROR` `cfp.duplicate_worker_name_detected` (60s rate-limited) | Compact single-line events tagged with `workload_name`, `worker_name`, `instance_id`, `container_rid`, and `lease_token`. |

---

## 8. Formal Verification and Test Summary

Detailed test matrices and procedures live in `specs/0037-change-feed-processor-multi-worker-test-plan.md`:

- **Tier 0 — Exhaustive TLA+ Verification (TLC 2.19):**
  - `ChangeFeedSplitUnderSteal.tla`: **2,031,962 distinct states** (`11,455,937` generated, depth `29`), **0 violations** across `TypeOK`, `CoverageSafety`, `MonotonicProgressSafety`, `BoundedOverlapFencing`, and `EventualConvergence`. Mandatory negative mutation `M-SPL-01` (unfenced 3-step split under active stealing) halted at depth `7` with the exact stale-child-rewind counterexample.
  - `ChangeFeedRebalance.tla`: **63,012 distinct states** uncapped (`607,933` generated, depth `13`) + **5,286 distinct states** capped (`MaxScale = 1`, depth `8`), **0 violations** across `TypeOK`, `MaxScaleSafety`, `ImbalanceStrictlyDecreases`, `BalancedQuiescence`, and `ZeroSteadyStateFlapping`. Mandatory negative mutation `M-BAL-01` (naive `target - 1` threshold on `L = 5, W = 2`) halted at depth `4` with the `{3, 2} -> {2, 3}` ping-pong counterexample.
- **Tier 1 — Deterministic Unit & `FakeClock` Tests:** Pure `EqualPartitions` strategy matrix (`MW-U-01..13`), multi-worker actor lifecycle / duplicate-name / split-fence tests (`MW-ACT-01..10`), and internal `K`-bounded parallel callback tests (`MW-PAR-01..05`).
- **Tier 2 — Multi-Worker Seeded DST:** `MultiWorkerSim` (`W` in `2..=5` real `DriverProcessorRuntime`s on `FakeClock`) asserting all 6 global invariants across a permanent fixed regression corpus + `100` rotating seeds (`CFP_MW_SIM_SEED` replay).
- **Tier 3 — `cosspec` Black-Box Specs:** 14 behavioral specs (`E-MW-01..14`) using `#[profile(multi_partition)]` (`>= 4` partitions) verified across `inmemory` (`SingleRegion`, `MultiRead`, `MultiWrite`) and live Cosmos DB accounts.

---

## 9. Key Decisions, Alternatives, and Risks

### Locked Decisions

1. **Immediate CAS steal (Java/.NET parity):** Active steals execute a single
   conditional `replace` (capped at 1/scan) rather than a 2-phase cooperative
   `steal_requested_by` handoff, avoiding extra protocol states and writes.
2. **Fixed jittered periodic scan (`±15%`), no steady-state scan backoff:**
   Keeps scale-out and graceful release discovery latency predictable without
   adding another timing knob; callers needing fewer scan queries raise
   `with_lease_acquire_interval(...)`.
3. **Minimal `ChangeFeedProcessorContext`:** Keeps only `lease_token()` and
   `diagnostics()`; callbacks on stolen or stopped leases no-op cleanly on
   `ack()`.
4. **Required `worker_name` + internal `owner_instance_id` fencing:** Matches
   Java/.NET builder ergonomics while preventing silent split-brain if static
   names are reused across pods.
5. **Zero public callback-concurrency knob:** Parallelism across distinct
   partitions is bounded automatically by internal `K = 8`.
6. **Internal built-in Cosmos DB lease store:** `CosmosDbLeaseStore` stays
   internal to the driver/SDK (not publicly exported by `azure_data_cosmos`);
   callers select Cosmos DB exclusively via `LeaseStoreOptions::cosmos_db(container)`
   and implement `ChangeFeedLeaseStore` only for non-Cosmos backends via
   `LeaseStoreOptions::custom(...)`.

### Alternatives Rejected

- **Dedicated fleet-membership table / worker heartbeat documents:** Adds
  another record lifecycle to expire and clean up across custom stores and
  introduces split-brain between membership liveness and actual lease ownership.
- **`/workloadKey`-partitioned lease containers as default:** Caps any single
  workload's lease container at 1 physical partition and breaks compatibility
  with existing `/id` Cosmos DB lease containers.
