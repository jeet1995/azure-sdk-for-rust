# Azure Cosmos DB Change Feed Processor

**Status**: Draft  
**Date**: 2026-12-08  
**Feature gate**: `unstable_change_feed_processor` (off by default)  
**Target crates**: `azure_data_cosmos`, `azure_data_cosmos_driver`

## Table of Contents

- [1. Overview, Goals, and Scope](#1-overview-goals-and-scope)
- [2. How It Works: One Lease End-to-End](#2-how-it-works-one-lease-end-to-end)
- [3. Public API and Workload Monitor (`ChangeFeedProcessorMonitor`)](#3-public-api-and-workload-monitor-changefeedprocessormonitor)
- [4. Lease Storage and Coordination Records](#4-lease-storage-and-coordination-records)
- [5. Workload Bootstrap](#5-workload-bootstrap)
- [6. Runtime Architecture: `SupervisorActor`, `LeaseActor`, and Ready-Lease `PollQueue`](#6-runtime-architecture-supervisoractor-leaseactor-and-ready-lease-pollqueue)
- [7. Polling, Checkpointing, and Failure Recovery](#7-polling-checkpointing-and-failure-recovery)
- [8. Partition Splits and Physical Merges](#8-partition-splits-and-physical-merges)
- [9. Shutdown and Restart](#9-shutdown-and-restart)
- [10. Diagnostics and Stuck-Worker Observability](#10-diagnostics-and-stuck-worker-observability)
- [11. Testing and Verification](#11-testing-and-verification)
- [12. Key Decisions and Rationale](#12-key-decisions-and-rationale)

---

## 1. Overview, Goals, and Scope

The Azure Cosmos DB Change Feed Processor (CFP) lets applications continuously
process inserts, updates, and (in All Versions and Deletes mode) deletes from a
monitored Cosmos DB container, automatically tracking progress per physical
partition, recovering from crashes, and adapting when partitions split or merge.

### What this phase delivers (and what is deferred)

This specification covers the **single-worker** CFP runtime and the read-only
`ChangeFeedProcessorMonitor`, gated behind the off-by-default Cargo feature
`unstable_change_feed_processor`. We will **not** release CFP to GA without
multi-worker capability; single-worker is the first vertical slice designed so
multi-worker load balancing, per-worker parallelism, and native/FFI bindings
drop in cleanly without rewriting lease ownership or checkpointing.

| Area | Included in this phase | Deferred to later phases |
| --- | --- | --- |
| Workers & ownership | One worker processes all leases for a workload, including crash recovery via expired-lease takeover. | Multi-worker load balancing, active (non-expired) lease stealing, `min_scale_count` / `max_scale_count`. |
| Callback concurrency | Serial dispatch across leases (1 batch at a time via a host 1-permit gate); handler bounds already require `Send + Sync + 'static`. | Parallel per-lease callback dispatch (`max_concurrent_handlers > 1`). |
| Checkpointing | `Eager` and `Deferred` (default 5-minute threshold) with shutdown flush and persisted-only split inheritance. | Exactly-once / transactional coupling with user side effects (never promised). |
| Topology | 3-step partition splits (create children from persisted parent progress, then delete parent) and logical-range preservation across physical merges. | — |
| Workload monitoring | Stateless read-only `ChangeFeedProcessorMonitor` (`leases()` with 0 source RUs and `estimate_lag()`). | — |
| Diagnostics & FFI | Uniform store-agnostic diagnostics, Cosmos `DiagnosticsHandler` on both clients, `processor.status()`, structured `cfp.*` logs, and an FFI-ready driver event channel. | Public Rust SDK `.with_error_handler(...)` builder hooks and native C ABI bindings in `azure_data_cosmos_driver_native`. |

### Feature-gating rule

With `unstable_change_feed_processor` disabled, there are **zero** public API or
behavioral changes to `azure_data_cosmos` or `azure_data_cosmos_driver`. In
particular, `azure_data_cosmos::options::ChangeFeedMode` remains an SDK-owned
enum, and `azure_data_cosmos_driver_native` carries no CFP C ABI surface until a
native processor exists.

---

## 2. How It Works: One Lease End-to-End

Before diving into individual rules, picture a source container `orders` with
two physical partitions (`""` to `80`, and `80` to `FF`) and an empty Cosmos DB
lease container. You build a `ChangeFeedProcessor` with `workload_name = "billing"`,
`worker_name = "worker-01"`, and the default 5-minute `Deferred` checkpoint policy.

1. **You call `processor.start().await`.**  
   Nothing happened during `build()`. Now the processor calls the lease store's
   `validate()` hook (for `CosmosDbLeaseStore`, checking `/id` partitioning and no
   positive TTL; custom non-Cosmos stores can leave it as a no-op or run their
   own checks), refreshes `orders` to obtain its current container RID, and
   computes a unique `workload_key`:
   `billing_<account-id>_<db-rid>_<container-rid>`.
2. **Bootstrap sets up initial leases once.**  
   Because no `.info` marker exists yet, the worker creates a short-lived `.lock`
   (60s expiry, renewed every 15s while creating leases), discovers the two
   source ranges, creates two unowned lease documents (`-80` and `80-FF`), writes
   the `.info` completion marker, and deletes `.lock`. Future restarts see `.info`
   in a single read and skip straight to Step 3.
3. **`SupervisorActor` acquires both leases.**  
   For each unowned (or expired) lease, `SupervisorActor` runs a conditional
   `replace` (`If-Match` on its ETag) setting `owner = "worker-01"` and
   `last_heartbeat_at = now`. As soon as a lease is acquired, `SupervisorActor`
   spawns one **`LeaseActor`** for it (exclusively owning the lease document,
   ETag, heartbeat timer, checkpoints, split writes, and release) and registers
   the lease in the deduplicated **Ready-Lease `PollQueue`**.
4. **Changes arrive and are processed.**  
   One of the driver's `K` bounded pollers reserves a slot in the Ready-Batch
   buffer, checks out lease `-80` from `PollQueue`, polls Cosmos DB, and
   receives 10 new orders (`200 OK`). It delivers the batch to the Rust SDK host
   loop (`next_batch()`). The host deserializes `Vec<ChangeFeedItem<Order>>`,
   runs your async handler (catching any error or panic), sends `Ack` to
   `LeaseActor` `-80`, and returns `-80` to the back of `PollQueue` (ensuring
   strict per-partition ordering and round-robin fairness).
   - Under **Eager**, `LeaseActor` `-80` immediately writes the new continuation
     and timestamp to the lease store before the host moves on.
   - Under **Deferred** (default), `LeaseActor` `-80` updates its in-memory
     progress immediately and only writes to storage when `processed_at` was
     previously `null` (first checkpoint) or at least 5 minutes have elapsed on
     its monotonic clock since the last persisted checkpoint.
5. **A partition splits.**  
   Later, Cosmos DB splits `""-80` into `""-40` and `40-80` and answers the next
   poll with `410/1002`. The poller sends `RecoverTopology` to `LeaseActor` `-80`.
   The actor refreshes overlapping ranges, creates child leases `-40` and
   `40-80` from its *persisted* continuation, conditionally deletes `-80`, and
   tells `SupervisorActor` `SplitDeleted`. `SupervisorActor` immediately acquires
   `-40` and `40-80` and registers them in `PollQueue`.
6. **You call `processor.stop().await`.**  
   `SupervisorActor` stops scanning, cancels the `K` driver pollers cooperatively
   (dropping any untouched buffered batches without `Ack`), tells every
   `LeaseActor` to atomically flush any dirty Deferred progress and clear
   `owner = null` in a single conditional `replace`, awaits all tasks, and
   returns.

---

## 3. Public API and Workload Monitor (`ChangeFeedProcessorMonitor`)

### Public SDK types

All public SDK types are owned by `azure_data_cosmos` (following `sdk/cosmos/AGENTS.md`'s
no-model-sharing rule). `build()` performs local validation only and returns
`400 BadRequest` on invalid configuration—never I/O or panics.

| Type | Kind & Traits | Key Members / Variants | Role |
| --- | --- | --- | --- |
| `ChangeFeedProcessorBuilder<T>` | Builder (`T: DeserializeOwned + Send + 'static`) | `mode`, `monitored_container`, `lease_store`, `workload_name`, `worker_name`, handler `Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<T>>) -> Fut + Send + Sync + 'static` (`Fut: Future<Output = Result<()>> + Send + 'static`), `build()` | Validates config locally and constructs a processor with type-erased `F`/`Fut`. |
| `ChangeFeedProcessor<T>` | Struct | `start().await`, `stop().await`, `is_started()`, `status()`, `Drop` | Owns processor lifecycle and read-only per-worker health snapshot (`status()`). |
| `ChangeFeedProcessorContext` | Owned, `Clone`, `SafeDebug` | `lease_token() -> &str`, `diagnostics() -> &DiagnosticsContext` | Per-batch callback context (source-read diagnostics only; no ownership/checkpoint authority). |
| `ChangeFeedCheckpointPolicy` | `#[non_exhaustive]` enum | `Eager`, `Deferred { max_interval }` *(default: `300s`)* | Controls when checkpoints flush to the lease store. |
| `LeaseStoreOptions` | `#[non_exhaustive]`, `Clone`, `SafeDebug` | `CosmosDb { lease_container }`, `Custom(Arc<dyn ChangeFeedLeaseStore>)` | Selects built-in Cosmos lease store (any account/credential) or an SDK-owned custom store adapted internally to the driver trait (keeps `CosmosClient`/`DriverOptions` clean, no `From<Arc<CosmosDriver>>`, supports multiple processors per `CosmosClient`). |
| `ChangeFeedProcessorMonitor` | Struct | Constructed with `monitored_container`, `lease_store: LeaseStoreOptions`, `workload_name`, `mode`; exposes `leases().await -> Result<Vec<ChangeFeedLeaseState>>` and `estimate_lag().await -> Result<ChangeFeedLagEstimate>` | Whole-workload read-only monitoring handle (Hop 1 of live-site drill-down). Only calls read-only lease-store ops (`validate`, `read`, `list`), so monitoring/KEDA pods work with read-only RBAC. |
| `ChangeFeedLeaseState` | Struct | `lease_token() -> &str`, `owner() -> Option<&str>`, `last_heartbeat_at() -> Option<OffsetDateTime>`, `processed_at() -> Option<OffsetDateTime>`, `has_checkpoint() -> bool` | Zero-source-RU per-lease ownership & freshness snapshot returned by `leases()` and embedded in `ChangeFeedPartitionLag`. |
| `ChangeFeedLagEstimate` / `ChangeFeedPartitionLag` | Structs | `total_estimated_lag() -> u64`, `partitions() -> &[ChangeFeedPartitionLag]` (each exposing `lease() -> &ChangeFeedLeaseState` + `estimated_lag() -> u64`) | Per-partition and saturating aggregate lag snapshot returned by `estimate_lag()`. |

### Configuration defaults and validation

| Option | Default | Validation (`build()` → `400 BadRequest`) |
| --- | --- | --- |
| `workload_name`, `worker_name` | Required | Non-blank (`!trim().is_empty()`). `workload_name` must also have no leading/trailing whitespace, no control characters, none of `/`, `\`, `?`, `#`, `:`, and length `<= 512` bytes (`build()` returns `400 BadRequest`). Document that `worker_name` should uniquely identify the running process/pod (e.g., Kubernetes pod name or hostname) so Hop 1 (`owner()`) maps 1:1 to a worker instance. |
| `change_feed_mode` | Required | SDK-owned `LatestVersion` or `AllVersionsAndDeletes`. |
| Initial start position | `Now` | `Beginning` and `PointInTime` are valid for `LatestVersion` only. Last setter wins. Never overrides a saved continuation. |
| `checkpoint_policy` | `Deferred { 300s }` | Explicit Deferred interval must be positive and representable. |
| `max_item_count` | `Limit(100)` | Any `MaxItemCountHint` (hint only, not a hard memory cap). |
| `feed_poll_delay` | `5s` | Zero allowed; must be representable on the monotonic clock. |
| `lease_renew_interval` | `10s` | Must be `>= 1s`, representable on the monotonic clock, and `<= lease_expiration_interval / 2` (protects the lease store from accidental sub-second storms while letting large-partition workloads raise the interval to reduce RU load). |
| `lease_expiration_interval` | `90s` | Must be `>= 2 * lease_renew_interval` and representable on the monotonic clock. All workers sharing one workload must configure compatible intervals so a peer's expiration window exceeds every worker's renewal interval. |
| `lease_verification_enabled_on_restart` | `false` | When `true`, re-verifies full coverage on restart even if `.info` exists. |

### Lifecycle contract

| Call / Event | Current State | Outcome & Invariant |
| --- | --- | --- |
| `start().await` | `Stopped` | Transitions to `Starting` → `Running`. If startup fails, settles back to `Stopped` **before** returning `Err` so an immediate retry never races into `"already starting"`. |
| `start().await` | `Running` | No-op (`Ok(())`). |
| `start().await` | `Starting` or `Stopping` | Returns `500 InternalServerError` (never overlaps transitions). |
| `stop().await` | `Stopped` | No-op (`Ok(())`). |
| `stop().await` | `Starting` / `Running` / `Stopping` | Transitions to `Stopping` → `Stopped`. Concurrent and repeated `stop()` calls share the same completion future without duplicating writes. |
| Drop `start().await` future | `Starting` | Requests cancellation while keeping cleanup tracked. |
| Drop `stop().await` future | `Stopping` | Leaves background cleanup running. |
| `Drop` on processor | Any | Requests best-effort non-blocking cancellation; no blocking I/O; never panics even if a prior lease-store call panicked. |

### `ChangeFeedProcessorMonitor` behavior

`ChangeFeedProcessorMonitor` never acquires leases or mutates storage (it only
invokes `validate()`, `read()`, and `list()` on `LeaseStoreOptions`, allowing
monitoring and KEDA autoscaler pods to run with read-only RBAC):

- **`leases().await` (0 source container RUs):** Validates the lease store,
  resolves workload identity from the refreshed `ContainerReference`, lists all
  leases under `workload_key`, logs a `WARN` if range coverage gaps or unexpected
  overlaps are detected against `["", "FF")`, and returns
  `Vec<ChangeFeedLeaseState>` (`[]` if uninitialized). Safe to run even during
  a source-container `429` storm.
- **`estimate_lag().await`:** Lists leases via the same path, then reads 1 item
  (`max_item_count = 1`) per checkpointed lease with bounded concurrency and an
  enclosing timeout to compute per-partition `estimated_lag` and saturating
  `total_estimated_lag` (`0` if uninitialized). Under `Deferred { max_interval }`,
  `processed_at` and `estimated_lag` reflect the last *persisted* checkpoint—the
  live-stall signal is `estimated_lag > 0 && age(processed_at) > max_interval`
  (whereas `estimated_lag == 0` with an old `processed_at` is a healthy idle
  partition).

| Lease / Source Read Outcome | Estimated Lag | Action / Notes |
| --- | --- | --- |
| `continuation_token == null` | `1` | Sentinel lag (matching .NET `#5847`) so autoscalers wake up until a baseline checkpoint exists. |
| `304 Not Modified` | `0` | Partition caught up. |
| Empty `200 OK` (`Documents: []`) | Re-poll → `0` / computed / `1` | Advances continuation and re-polls up to a small bounded cap (e.g., 5 pages) until `304` (`0`), an item arrives, or cap is hit (`1`)—never prematurely reports `0`. |
| Non-empty `200 OK` | `(latest_glsn.saturating_sub(first_item_glsn - 1)).max(1)` | Compares **`u64` GLSN** (never per-region LLSN, never 32-bit int): parses `global_lsn` (V1/V2) from `x-ms-session-token` via the driver's typed `SessionTokenSegment` parser and first item's `_lsn` / `metadata.lsn` / `current._lsn` (`LatestVersion` & `AVAD`). Clamped to `>= 1` under LSN skew. |
| `410/1002`, `410/1007`, or `410/1008` | Retry once, else `1` | Force-refreshes overlapping partition ranges once and retries before returning sentinel lag `1` (matching .NET `#4285` for dormant splits without staying pinned at `1` after an external split). |

---

## 4. Lease Storage and Coordination Records

### Pluggable storage boundary (`ChangeFeedLeaseStore`)

The driver owns one public, object-safe async trait, `ChangeFeedLeaseStore`
(mirrored by an SDK-owned trait on `azure_data_cosmos` for strict SemVer
isolation), keeping the driver independent of Cosmos-specific storage
assumptions and allowing external Rust providers (Blob, SQL, Redis, in-memory)
directly — and allowing future FFI hosts (e.g., GoV2 Azure Redis, tracked in
`Azure/azure-sdk-for-rust#5755`) to bridge host-language stores through the
completion-queue request/reply pattern without blocking Tokio threads.

| Method | Parameters | `Ok` Return | Contract & Guarantees |
| --- | --- | --- | --- |
| `validate` *(default no-op)* | `(ctx)` | `()` | Optional safety precheck invoked by bootstrap and `ChangeFeedProcessorMonitor` on **both** `CosmosDb` and `Custom` paths. |
| `read` | `(ctx, workload_key, id)` | `Option<LeaseStoreRecord>` | Returns `Some(record)` or confirmed absence `None`. Operational errors must never map to `None`. |
| `list` | `(ctx, workload_key, continuation, limit)` | `LeaseStoreListPage` | `30s` budget applies **per page**. `limit` is an upper bound only: providers (e.g., Blob `ListBlobs` + `GetBlob`) may return fewer than `limit` records with `continuation: Some(...)`. `None` ends listing. |
| `create` | `(ctx, workload_key, id, payload)` | `CreateOutcome`: `Applied(concurrency_token)` \| `AlreadyExists` | Atomic create-if-absent. Invalid states (`NotFound`, `ConcurrencyMismatch`) are unrepresentable at compile time. `AlreadyExists` guarantees this call did **not** mutate storage. |
| `replace` | `(ctx, workload_key, id, expected_concurrency_token, payload)` | `ConditionalOutcome<String>`: `Applied(concurrency_token)` \| `ConcurrencyMismatch` \| `NotFound` | Atomic CAS. Never refreshes a stale token to overwrite. `ConcurrencyMismatch`/`NotFound` guarantee this call did **not** mutate storage. |
| `delete` | `(ctx, workload_key, id, expected_concurrency_token)` | `ConditionalOutcome<()>`: `Applied(())` \| `ConcurrencyMismatch` \| `NotFound` | Atomic conditional delete. Must distinguish `NotFound` from `ConcurrencyMismatch` (e.g., SQL via transaction/existence check) because split parent delete treats `NotFound` as `SplitDeleted` vs. mismatch as lost authority. |

**Forward-compatible request context (`LeaseStoreContext`):** Every method
receives a `#[non_exhaustive]` `LeaseStoreContext` carrying the driver's
remaining operation deadline hint and cancellation signal (enabling cooperative
cancellation for non-drop-cancellable FFI/SQL drivers and future trace-context
propagation without breaking custom trait implementations).

#### `LeaseStoreError` API and runtime handling

Each method returns `Result<_, LeaseStoreError>` directly (no separate
`classify_error` callback and no requirement for non-Cosmos backends to wrap
errors in `CosmosError`). `LeaseStoreError` exposes `is_transient() -> bool`,
`is_write_not_applied() -> bool`, `retry_after() -> Option<Duration>` (set via
optional `.with_retry_after(Duration)` so custom stores like Blob/Redis/SQL can
surface server throttle delays, clamped to the remaining operation budget), and
`std::error::Error::source()`. It aligns with `CosmosStatus::is_transient()` and
is **fail-safe by default** (assuming a failed write may have committed unless
explicitly proven otherwise):

| Constructor / Outcome | `is_transient()` | `is_write_not_applied()` | Driver / Actor Action | Typical Causes |
| --- | --- | --- | --- | --- |
| `LeaseStoreError::transient(source)` | `true` | `false` *(unknown)* | Retries `read`/`list`; treats mutations as **unknown write outcome** (no blind retry; reconciles or relinquishes ownership). | Post-send `408`, `500`/`502`/`504`, socket drop after send, ambiguous timeout. |
| `LeaseStoreError::transient(source).with_write_not_applied()` | `true` | `true` *(proven)* | Safe to retry mutations and preserves valid local ownership. | `429` throttle, `449`, `410`, Cosmos service `503`, pre-send connection failure, rolled-back SQL deadlock. |
| `LeaseStoreError::permanent(source)` | `false` | `false` *(unknown)* | Never retried; treated as unknown write outcome (reconciles or drops lease). | Unclassified non-transient failure, provider panic (`catch_unwind`). |
| `LeaseStoreError::permanent(source).with_write_not_applied()` | `false` | `true` *(proven)* | Never retried; confirms storage was not mutated by this call. | `400` bad request, `401`/`403` RBAC, `413` payload too large, missing table/container (`404/1003`). |

**Provider invariants:** Providers must never reuse a `concurrency_token` string
for the same `(workload_key, id)` across updates, identical replacements, or
delete-then-recreate (preventing ABA bugs), and must never override the supplied
client's consistency, region routing, or write mode. The driver isolates any
provider panic with `catch_unwind` (never polling a provider future while
holding a `std::sync::Mutex`), turning panics into
`LeaseStoreError::permanent(...)` (unknown write outcome).

### Built-in `CosmosDbLeaseStore`

`CosmosDbLeaseStore` is an internal built-in driver implementation and is **not
publicly exported by `azure_data_cosmos`**. SDK callers select it exclusively
via `LeaseStoreOptions::cosmos_db(lease_container)`—preventing wrapper or
decorator pollution of `NotApplied` vs. `Unknown` outcomes, physical IDs, or
container validation, while `CosmosClient`'s `DiagnosticsHandler` and
`FaultInjectionRule` cover observability and fault injection. SDK callers
implement `ChangeFeedLeaseStore` only for custom non-Cosmos backends passed via
`LeaseStoreOptions::custom(...)`; `azure_data_cosmos_driver` retains
`CosmosDbLeaseStore` for driver and native consumers.

`CosmosDbLeaseStore` stores each record in a `/id`-partitioned container using
Cosmos `_etag` as the opaque `concurrency_token`, designed for direct
live-site readability in Azure Portal Data Explorer without breaking storage
opacity:

- **Readable fail-fast physical IDs:** Direct `cfp:<workload_key>:<record_id>`
  with zero silent escaping or hashing. Both `workload_key` and `record_id` must
  be non-empty, have no leading/trailing whitespace, contain no control
  characters or `/`, `\`, `?`, `#`, `:`, and keep the combined ID `<= 1,023`
  bytes (Cosmos DB's item ID limit); invalid inputs fail fast with
  `LeaseStoreError::permanent(400 BadRequest).with_write_not_applied()` (and
  `ChangeFeedProcessorBuilder::build()` enforces the matching `workload_name`
  rules locally with zero I/O).
- **Readable nested JSON payloads:** When `payload` is valid UTF-8 JSON (as for
  all CFP coordination records), `CosmosDbLeaseStore` stores it directly as a
  nested JSON object (`payload: { ... }`) so operators can run ad-hoc Portal
  queries such as `SELECT c.recordId, c.payload.owner, c.payload.last_heartbeat_at FROM c`.
  Non-JSON binary payloads fall back transparently to base64 (`payload_b64`),
  keeping `ChangeFeedLeaseStore` schema-blind.

#### Error and retry handling matrix

By default (`0006`), `CosmosDriver` retries `Create`, `Replace`, and `Delete` on
ambiguous post-send failures (`408`, `500`/`502`/`504`, sent/unknown transport
drops). If attempt 1 committed and attempt 2 receives `409`/`412`/`404`, mapping
that response to `AlreadyExists`/`ConcurrencyMismatch`/`NotFound` would break
the contract that failed conditions never mutated storage. `CosmosDbLeaseStore`
mutations therefore **opt out of ambiguous-outcome retries** on their
`CosmosOperation` (using the same gate as stored procedures and unsafe
server-side `PATCH`):

| Cosmos / Transport Outcome | Driver Retries? | Mapped `ChangeFeedLeaseStore` Result | Write Proven Not Applied? | Notes |
| --- | --- | --- | --- | --- |
| `200` / `201` / `204` | — | `Ok(Some / Applied(etag))` | — | Success; `_etag` returned as `concurrency_token`. |
| `404` (substatus `0` / absent) on `read` | No | `Ok(None)` | — | Confirmed item absence. |
| `404` (substatus `0` / absent) on `replace` / `delete` | No | `Ok(NotFound)` | Yes | Definite: cannot follow an ambiguous write retry. |
| `409 Conflict` on `create` | No | `Ok(AlreadyExists)` | Yes | Definite: cannot follow an ambiguous write retry. |
| `412 Precondition Failed` on `replace` / `delete` | No | `Ok(ConcurrencyMismatch)` | Yes | Definite: cannot follow an ambiguous write retry. |
| `429` (Throttled), `449` (RetryWith), `410` (Gone), service `503` (ServiceUnavailable) | **Yes** *(standard driver policy)* | `Err(transient(err).with_write_not_applied())` if exhausted | **Yes** | Proven unprocessed by Cosmos DB (verified across all attempts in diagnostics). |
| Pre-send transport error (`RequestSentStatus::NotSent`) | **Yes** *(standard driver policy)* | `Err(transient(err).with_write_not_applied())` if exhausted | **Yes** | Request never left the client. |
| `408` (RequestTimeout), `500` / `502` / `504` | **No** *(opted out)* | `Err(transient(err))` | **No (unknown)** | Aborts immediately; no silent retry that could synthesize a false `409`/`412`/`404`. |
| Post-send / unknown transport drop (`Sent` / `Unknown`) | **No** *(opted out)* | `Err(transient(err))` | **No (unknown)** | Aborts immediately; actor reconciles or relinquishes ownership. |
| `400`, `401`, `403`, `413`, `404` with non-zero substatus (e.g., missing container) | No | `Err(permanent(err).with_write_not_applied())` | **Yes** | Rejected before item mutation; never confused with item-absent `404/0`. |
| Other non-transient Cosmos / serialization errors | No | `Err(permanent(err))` | **No (unknown)** | Fail-safe default. |

#### Additional `CosmosDbLeaseStore` rules

- **No wasted extra round-trip on `list`:** When the query plan drains on the
  final page, `list` returns `continuation: None` immediately instead of
  minting a drained continuation token that forces a second `list()` +
  `resolve_query_plan` call.
- **Container validation:** `validate()` runs on `LeaseStoreOptions::CosmosDb`
  (enforcing `/id` partitioning and **no positive `defaultTtl`**—accepting
  absent, `null`, or `-1`, and rejecting positive TTLs that would silently
  expire leases) and on `LeaseStoreOptions::Custom` (invoking the caller's
  optional `validate()` hook).

### Persisted coordination schema

All records for a workload share one `workload_key`
(`workload_name_account_id_feed_database_rid_feed_container_rid`, with lowercase
`AccountProperties.id` and no silent escaping—neither `AccountProperties.id` nor
canonical Cosmos RIDs contain `_`, `/`, `\`, `?`, `#`, or `:`) and one tagged
snake_case JSON schema:

| `record_type` | Document ID | Fields |
| --- | --- | --- |
| `info` | `.info` | `id`, `record_type`, `workload_identity`, `feed_mode`. |
| `initialization_claim` | `.lock` | Same 4 fields + `worker_name`, `last_heartbeat_at` (RFC 3339 UTC, informational). |
| `lease` | `<min>-<max>` | Same 4 fields + `feed_range` (driver canonical `FeedRange` JSON), `owner`, `continuation_token`, `last_heartbeat_at`, `processed_at` (last 4 nullable; `last_heartbeat_at` required when `owner` is non-null). |

- **Canonical lease IDs:** `<min>-<max>` strips trailing `00` padding bytes
  using `EffectivePartitionKey::to_canonical_hex()` (matching the driver's
  canonical EPK equality and query-fingerprinting logic) so padded vs. trimmed
  boundaries (`"80"` vs. `"8000"`) never create duplicate overlapping leases.
- **Clock-skew immunity (100% monotonic decisions):** All scheduling, timeout,
  Deferred interval (`300s`), self-authority cap (`90s`), stale-lease takeover
  (`90s`), and bootstrap `.lock` takeover (`60s`) decisions use each worker's
  **local monotonic `Clock::now()` (`Instant`)**—never wall-clock UTC math and
  never server timestamps. Persisted RFC 3339 UTC fields (`last_heartbeat_at`,
  `processed_at`) are syntax-validated on read (`400 BadRequest` if malformed)
  and exist strictly for human diagnostics and auditing.
- **Forward compatibility:** Before GA (when multi-worker ships), records ignore
  unknown JSON fields on read so rolling upgrades can add fields safely, while
  still failing closed on unknown `record_type` values, blank concurrency tokens, or
  mismatched `workload_identity`/`feed_mode`.
- **`processed_at` single source of truth:** Updated to callback-completion UTC
  on non-empty batch acknowledgment, and to `clock.utc_now()` on an empty page
  (`304` or empty `200`) whenever `continuation_token` advances. Unchanged empty
  pages, heartbeats, acquisition, and failed reads/decodes/callbacks never
  modify `processed_at`.

---

## 5. Workload Bootstrap

Bootstrap prepares initial unowned leases for a workload so runtime processing
can begin safely, even on containers with **100,000+ physical partitions** and
across **any** `ChangeFeedLeaseStore` (including stores without native TTL or
with Eventual consistency).

```mermaid
flowchart LR
    S["1. Validate store &<br/>refresh ContainerRef"] --> Info{"2. Read .info"}
    Info -->|"Valid & no re-verify"| Done["Done → Start SupervisorActor"]
    Info -->|"Absent (or re-verify)"| Lock["3. Create .lock<br/>(+ 15s background renewal)"]
    Lock --> ReInfo["4. Re-read .info & fetch<br/>PartitionKeyRangeCache"]
    ReInfo --> Fill["5. List existing leases &<br/>create only missing ranges"]
    Fill --> Pub["6. Verify coverage in memory<br/>→ Create .info"]
    Pub --> Del["7. Delete .lock (latest token)<br/>→ Start SupervisorActor"]
```

### Step-by-step protocol

1. **Resolve identity & detect container recreation:** Refresh the source
   container if recreated (`refresh_container_if_recreated`). A deleted and
   recreated container with the same name has a new RID and is a **brand-new
   workload**:
   - Recreated *before* `start()` → bootstrap computes the new `workload_key` and
     **retains the refreshed `ContainerReference`** for all subsequent polling,
     splits, and monitor calls.
   - Recreated *while already running* → the running processor never carries old
     checkpoints onto the new container; source reads fail with `404/1003` / RID
     mismatch until a restart (`stop()` → `start()`) bootstraps the new workload.
2. **Fast path:** Read `.info`. If present and valid and
   `lease_verification_enabled_on_restart == false`, bootstrap finishes in one
   point read.
3. **Acquire and renew `.lock` (60s monotonic expiry, 15s renewal):**
   - Create `.lock` (with `worker_name` and informational `last_heartbeat_at`).
     While bootstrap is running, a small background loop **renews `.lock` every
     `15s` (monotonic)** via conditional `replace`, advancing `.lock`'s
     `concurrency_token` on each renewal.
   - If another worker already holds `.lock`, waiting workers record
     `(lock_token, first_seen: Instant)` on their own local monotonic clock and
     poll with exponential backoff (e.g., `1s` → `5s` cap). Whenever
     `lock_token` changes, `first_seen` resets. Only if `lock_token` remains
     unchanged for **`> 60s`** locally (indicating the holder died or froze)
     does the waiter take over via conditional `replace(expected = lock_token)`.
   - **No per-create remote `.lock` reads:** Lease creates do *not* issue a
     remote `read(".lock")` before each create (which would hammer one Cosmos
     partition 100,000 times). Only if `.lock` renewal observes `ConcurrencyMismatch`
     or `NotFound` does bootstrap stop admitting new creates and fail cleanly.
   - This gives both fast `60s` crash recovery (working even when Cosmos TTL is
     disabled) and unbounded steady-state duration for 100,000-partition
     containers without multi-worker cold-start storms. There is **no** total
     `bootstrap_timeout` knob (putting an `O(1)` wall-clock cap on `O(N)` lease
     creates breaks healthy 100K-partition startups); instead, every individual
     store call is bounded by `30s` (`LEASE_OPERATION_TIMEOUT`), and callers
     wanting an overall startup cap wrap `processor.start()` in
     `tokio::time::timeout(...)`.
4. **Re-check `.info`, discover topology, and fill uncovered ranges:**
   - Re-read `.info` after acquiring `.lock`.
   - Fetch source partition key ranges using the driver's shared incremental
     `PartitionKeyRangeCache` (`a-im: Incremental feed`, server-decides page
     size—avoiding a 100-item page cap that would force 1,000 metadata calls on
     100K partitions) via an **error-propagating** lookup (never flattening
     transient `429`/`5xx` into `400`).
   - List existing leases and compute missing intervals via forward-only linear
     matching (`O(partitions log partitions + leases log leases)`):
     - **Before `.info` exists:** Reject any distinct overlapping leases or
       partial overlaps without mutating storage. A retained parent covering
       discovered children is preserved unchanged.
     - **After `.info` exists (`verify_lease_coverage == true`):** Permit
       **nested** parent-contains-children overlap (the exact state left by an
       interrupted 3-step split) while still rejecting partial overlaps and
       gaps. If coverage is already complete and `.info` exists, finish
       immediately without re-listing or re-creating `.info`.
     - Missing coverage when `.info` exists or surviving leases carry progress
       fails closed (never silently resets to `Now`).
   - Create only missing intervals with bounded concurrency using atomic
     create-if-absent. On `AlreadyExists` or a `transient` error with unknown
     write outcome, read back and validate the compatible lease.
5. **Verify coverage in memory and publish `.info`:**
   - Once every missing range is individually confirmed durable (`Applied` or
     read-back validated), verify the union of initial leases + confirmed
     creates covers `["", "FF")` in memory—avoiding a redundant 100K-document
     cross-partition re-list (which is also unreliable under Eventual
     consistency).
   - Create `.info` (create-only; validate on `AlreadyExists` or a `transient`
     error with unknown write outcome).
6. **Release `.lock`:** After all issued creates settle (on success or failure),
   conditionally delete `.lock` using the **latest renewed ETag** under a
   separate `30s` cleanup budget, preserving both primary and cleanup errors.

---

## 6. Runtime Architecture: `SupervisorActor`, `LeaseActor`, and Ready-Lease `PollQueue`

To eliminate cross-task lock races, mutex poisoning, 40 GB fetch storms at
10,000-partition scale, and silent liveness dead ends, the runtime separates
concurrency into **two actor types (`SupervisorActor` and `LeaseActor`) and a
bounded demand-gated `PollQueue`**:

```mermaid
flowchart TB
  subgraph Driver["azure_data_cosmos_driver (CFP Runtime)"]
    Sup["SupervisorActor<br/>(active_leases map, scan timer,<br/>refreshed ContainerRef, status())"]
    LA["LeaseActor × N (1 per owned lease)<br/>(sole owner of doc, ETag, heartbeat,<br/>Deferred progress, split writes, release)"]
    PQ["Deduplicated Ready-Lease PollQueue<br/>(ready FIFO VecDeque + feed_poll_delay heap)"]
    Poller["K Bounded Driver Pollers (e.g. K = 4–16)<br/>(reserve buffer slot BEFORE GET /docs)"]
    BQ["Bounded Ready-Batch Channel<br/>(cap = K; max K pages ever in RAM)"]
    NQ["Bounded Notification Ring Buffer<br/>(drop-oldest + dropped_notifications)"]

    Sup -->|"spawn / Stop"| LA
    Sup -->|"register / remove"| PQ
    LA -->|"LeaseExit (Lost / SplitDeleted / Released)"| Sup
    LA -.->|"per-lease cancel"| Poller
    PQ -->|"check out 1 ready lease"| Poller
    Poller -->|"304 Ack / 410 RecoverTopology"| LA
    Poller -->|"200 OK Batch + AckHandle"| BQ
    Sup -->|"LeaseAcquired / LeaseLost / Error / Stopped"| NQ
    LA -->|"Error"| NQ
  end

  subgraph Host["Host SDK (Rust SDK today; Python/Go/Java/.NET over FFI later)"]
    Disp["Lightweight Host Loop<br/>(1 sequential next_batch() loop in v1, or P parallel loops)"]
    BQ -->|"next_batch()"| Disp
    NQ -->|"drain on host thread"| Obs["Logs / Metrics / Future .NET Handlers"]
    Disp -->|"decode + catch_unwind"| Handler["User Async Handler"]
    Handler -->|"Ack / Abandon"| LA
    LA -.->|"re-enqueue lease at back of FIFO"| PQ
  end
```

### Why this split works

- **`LeaseActor` (1 task per owned lease):** Exclusively owns `LeaseDocument`,
  current `concurrency_token`, `next_renewal` (`lease_renew_interval`),
  `last_heartbeat_monotonic`, Deferred progress (`acknowledged`, `durable_seq`),
  and `is_splitting`. It runs a single `select!` loop over its heartbeat timer
  and incoming commands (`Ack`, `RecoverTopology`, `Stop`), routing all
  ETag-conditional writes through one shared internal `commit_mutation` helper.
  Because only this task mutates lease state, **heartbeat, checkpoint, split
  delete, and release can never overlap**, and zero `Mutex`es or `AtomicU8`
  state machines guard lease state.
- **Deduplicated Ready-Lease `PollQueue` + `K` Bounded Driver Pollers:**
  Instead of spawning 10,000 per-lease polling loops that would simultaneously
  fire 10,000 `GET /docs` calls and buffer 40 GB of pages in RAM, a single
  deduplicated FIFO (`VecDeque` + `HashSet`, eliminating unbounded wake-channel
  growth) plus a `feed_poll_delay` timer heap feeds **`K` bounded driver pollers**
  (e.g., `K = 4–16`):
  - **Reserve-before-poll:** A poller reserves a slot in the `cap = K`
    Ready-Batch Channel **before** calling Cosmos `GET /docs`—bounding in-memory
    pages strictly to `<= K` at all times.
  - **Driver-side I/O fan-out for lightweight SDKs:** Even when a host SDK
    (sync Python, lightweight Rust v1) runs a single sequential `next_batch()`
    loop, the `K` pollers scan idle `304` partitions **`K`× faster** in parallel
    and prefetch up to `K` batches from distinct partitions while the SDK runs
    the current user callback (0ms RTT gap on the next `next_batch()`).
  - **Strict per-partition ordering & fairness:** A lease stays checked out of
    `PollQueue` until its `Ack` / `Abandon` completes (so the driver never
    prefetches two pages for the same partition) and returns to the **back** of
    the FIFO for round-robin fairness.
  - **Host-controlled callback parallelism:** Rust v1 consumes 1 batch at a time
    (serial); future Rust v2, Python `asyncio`, Go, Java, and .NET hosts scale
    callback concurrency simply by keeping `P` concurrent `next_batch()` pulls
    in flight with zero driver changes.
- **`SupervisorActor` (1 task per worker):** Exclusively owns the
  `active_leases` map, the refreshed `ContainerReference`, the acquisition scan
  timer, and shutdown coordination. Whenever any `LeaseActor` exits, it reports
  `LeaseExit` to `SupervisorActor` through a single path—making it structurally
  impossible to forget to re-arm acquisition—and removes the lease from
  `PollQueue`.
- **Two decoupled driver-to-host channels:**
  - The **Ready-Batch Channel (`cap = K`)** delivers non-empty `200 OK` batches
    with backpressure and zero dropped data (on `stop()`, untouched buffered
    batches are dropped without `Ack` and replay safely on restart).
  - The **Notification Ring Buffer** is fixed-capacity (`256` default) and
    **non-blocking** (drop-oldest + `dropped_notifications` counter), so an
    unconsumed notification stream can never stall heartbeats or data delivery.
    Future FFI hosts can bridge both channels straight onto
    `azure_data_cosmos_driver_native`'s `cosmos_completion_queue_t` with zero
    reverse callbacks.

### `SupervisorActor` actions and acquisition rules

```mermaid
flowchart LR
    T["Scan Timer<br/>(or LeaseExit)"] --> L["List leases (per-page 30s)"]
    L --> C{"Unowned OR token<br/>unchanged > expiry?"}
    C -->|"Yes"| A["store.replace(owner=me)"]
    C -->|"No (active peer)"| W["Update observed_tokens<br/>Schedule next_scan_at"]
    A -->|"Applied(token)"| Spawn["Spawn LeaseActor +<br/>enqueue in PollQueue"]
```

| Action / Input | What `SupervisorActor` does |
| --- | --- |
| **Scan Timer (`acquire_available`)** | Page through `list`; acquire eligible leases immediately (never discarding earlier acquisitions if a later lease fails); treat `409`/`412` as contention and keep scanning; pause timer (`None`) only when 100% of listed leases are active. |
| **`LeaseExit` (from any `LeaseActor`)** | Remove lease from `active_leases` and `PollQueue`. On `SplitDeleted` → `next_scan_at = Some(now)`. On `Lost` → emit `LeaseLost`, re-arm `next_scan_at` (within `ACQUIRE_INTERVAL = 10s` or earliest expiry `+ 1ns`). |
| **`Stop` (from processor)** | Stop scans; cancel `K` pollers (dropping untouched buffered batches without `Ack`); send `Stop` concurrently to all active `LeaseActor`s; await all joins; emit `Stopped`; share one combined result across concurrent callers. |

- `SupervisorActor` tracks `(concurrency_token, first_seen: Instant)` per
  non-owned lease on its own **local monotonic clock** (resetting `first_seen`
  whenever `concurrency_token` changes). A lease is eligible for acquisition
  when `owner == null` (instant `0s` takeover after graceful `stop()`) **or**
  its `concurrency_token` has remained unchanged for strictly more than
  `lease_expiration_interval` (default `90s`) locally (`now - first_seen > lease_expiration_interval`; exact boundary is still valid). This makes
  lease takeover immune to cross-host clock skew and NTP jumps across every
  store backend without requiring server timestamps.

---

## 7. Polling, Checkpointing, and Failure Recovery

### Timing and retry constants (single source of truth)

| Operation | Budget | Retry Policy |
| --- | --- | --- |
| Any lease-store op (`read`, **per-page** `list`, `acquire`, `heartbeat`, `checkpoint`, `split stage`, `release`, `.lock` cleanup) | `30s` monotonic (`LEASE_OPERATION_TIMEOUT`), capped by `last_heartbeat_monotonic + lease_expiration_interval` (default `90s`) on owned mutations | Up to **6 attempts** (honoring `error.retry_after()` when set, else `100, 200, 400, 800, 1600 ms`, clamped to remaining budget via injectable `Clock`). Only `is_transient()` reads/lists and `is_transient() && is_write_not_applied()` writes. |
| Source change feed read | `6s` monotonic per attempt (`SOURCE_IO_TIMEOUT` via `Clock`) | After driver retries, up to **6 invocations** total—**only** on `429` or `5xx` with a positive `Retry-After` header (waiting the full header delay). |
| Per-lease idle/error backoff | `feed_poll_delay` (default `5s`, `0` yields once) | Per-lease only; never blocks peer leases. |

If a lease-store retry's **backoff sleep** hits the `30s` deadline after a
confirmed `NotApplied` failure, the unified retry helper returns the `NotApplied`
error (not `"an issued write may have committed"`) and preserves valid ownership.

### Heartbeat renewal rules

```mermaid
flowchart LR
    T["next_renewal reached<br/>(reset on Applied heartbeat OR checkpoint)"] --> S["Capture attempt_started = clock.now()"]
    S --> W["store.replace(token, doc + last_heartbeat_at=utc_now)<br/>budget = min(30s, expiry - now)"]
    W -->|"Applied(new_token)"| Ok["doc = updated, token = new_token<br/>last_hb_mono = attempt_started<br/>next_renewal = now + renew_interval"]
```

- **Durable-only write:** Heartbeats clone `self.doc` only (never leaking
  unpersisted Deferred progress), stamp informational `last_heartbeat_at`, and
  bump `concurrency_token`.
- **Pre-RPC expiry anchor (Gray & Cheriton):** Capture `attempt_started = clock.now()`
  **before** calling `store.replace`. On `Applied(new_token)`, set
  `last_heartbeat_monotonic = attempt_started` (never reply time) so a slow
  response never extends local authority past when a peer can legally take over.
- **Checkpoint piggyback:** Every `Applied` Eager or Deferred checkpoint **also**
  stamps `last_heartbeat_at` and resets `last_heartbeat_monotonic` and
  `next_renewal = now + lease_renew_interval`, eliminating redundant heartbeat
  writes on active partitions.
- **No tight spin on `NotApplied`:** If a heartbeat exhausts retries with
  confirmed `NotApplied` while still before `last_heartbeat_monotonic + lease_expiration_interval`,
  emit `Error` and advance `next_renewal = min(now + lease_renew_interval, expiry)`
  rather than retrying continuously in a hot loop.

### Eager vs. Deferred checkpointing

```mermaid
flowchart LR
    H["Host Handler Ok"] --> LA["LeaseActor Ack(cont, ts)"]
    LA -->|"Eager"| W["store.replace(token)"]
    LA -->|"Deferred: < max_interval"| Skip["Update in-memory only → Ok"]
    LA -->|"Deferred: first or >= max_interval"| W
    W -->|"Applied(new_token)"| Ok["Update doc + token (+ reset heartbeat) → Ok"]
```

- **`Eager`:** `LeaseActor` writes `continuation_token` and `processed_at`
  immediately via conditional `replace` before acknowledging completion and
  returning the lease to `PollQueue`. On `304` or empty `200` with an unchanged
  continuation, the write is skipped.
- **`Deferred { max_interval }` (default `300s`):** `LeaseActor` updates its
  in-memory `(continuation, processed_at, sequence)` immediately (no background
  task spawned per batch) and persists only when `durable_sequence < sequence`
  **and** either persisted `processed_at == null` (first baseline checkpoint) or
  `clock.now().duration_since(last_checkpoint_monotonic) >= max_interval`
  (pure monotonic elapsed time—immune to wall-clock jumps and cross-host skew).
  - Heartbeats only write the last *confirmed* document (never leaking pending
    in-memory progress).
  - If a Deferred write fails with confirmed **`NotApplied`** (e.g., 6× `429`)
    while authority remains valid, the actor records the error, **keeps pending
    progress dirty**, keeps the lease active (never permanently wedging it), and
    retries persistence on the next eligible turn and during shutdown flush.

### Callback errors, panics, and `AllVersionsAndDeletes`

- `304 Not Modified` and empty `200 OK` pages never invoke the user handler.
- Non-empty `200 OK` pages decode `Vec<ChangeFeedItem<T>>` (freeing the raw
  buffer before invoking the handler) and run the handler inside `catch_unwind`
  (covering both synchronous and async unwind panics).
- Decode errors, handler errors, and panics abandon the batch without advancing
  progress (at-least-once delivery; poison-pill documents are never silently
  skipped), wait `feed_poll_delay`, and replay.
- In `AllVersionsAndDeletes` mode, `ChangeFeedMetadata` preserves service
  `operation_type()` (`Create`/`Replace`/`Delete`), per-partition monotonic
  `lsn()`, `conflict_resolution_timestamp()`, `previous_image_lsn()`,
  `time_to_live_expired()`, and delete `id()` / raw-object `partition_key()`.

### Authoritative Safety + Liveness table

Every failure mode has both a **Safety** action (what stops) and a **Liveness**
action (how processing recovers):

| Event / Failure | Safety (What Stops / Preserved) | Liveness (How It Recovers) |
| --- | --- | --- |
| Heartbeat `NotApplied` (exhausted, still `< expiry`) | Keep `doc`/`concurrency_token` & valid ownership; emit `Error`. | Advance `next_renewal = min(now + lease_renew_interval, expiry)`; keep running. |
| Heartbeat `Unknown` / `412` / `404` / `>= expiry` | Cancel lease polling & remove from `PollQueue`; skip release; emit `Error` + `LeaseLost`. | `SupervisorActor` re-arms scan; re-acquires once unowned or unchanged `> lease_expiration_interval`. |
| Source read fails / times out (`6s` × 6) | Keep cursor & ownership; emit `Error`. | Re-enqueue after `feed_poll_delay`; retry. |
| Decode error or handler `Err` / panic | Abandon batch; keep cursor & ownership. | Re-enqueue after `feed_poll_delay`; replay batch. |
| Eager checkpoint `NotApplied` (exhausted) | Keep saved progress & valid ownership; emit `Error`. | Re-enqueue after `feed_poll_delay`; replay batch. |
| Deferred checkpoint `NotApplied` (exhausted, valid authority) | Keep pending progress dirty; emit `Error`; **do not wedge lease**. | Stay active; retry persistence on next eligible turn and on `stop()`. |
| Any checkpoint `Unknown` / `412` / `404` / expiry | Cancel lease polling & remove from `PollQueue`; skip release; emit `Error` + `LeaseLost`. | `SupervisorActor` re-arms scan; re-acquires after expiry (unsaved work replays). |
| Split stage fails (`NotApplied`, valid authority) | Keep parent & created children; emit `Error`. | Re-enqueue after `feed_poll_delay`; next `410` retries 3-step split idempotently. |
| Split parent delete `Applied` / `NotFound` | Remove parent from `PollQueue`; skip release; exit `Ok(())`. | `SupervisorActor` scans immediately (`now`) and acquires children. |
| Split parent delete `Unknown` / `412` / expiry | Remove parent from `PollQueue`; skip release; keep children. | `SupervisorActor` re-arms scan; acquires children (+ expired parent if retained). |
| Partial failure in `acquire_available` | Keep & run every lease already acquired in that scan. | Re-scan remaining leases after `10s`. |

---

## 8. Partition Splits and Physical Merges

CFP preserves `410/1002`, `410/1007`, `410/1008`, and planning-time multi-range
fan-out directly for CFP recovery instead of letting pull-reader logic silently
swap request nodes. No separate split journal or retirement-fence documents are
written—the lease store stays `O(active partitions)`.

### 3-step split protocol (inside `LeaseActor`)

```mermaid
flowchart LR
    P["Poller hits 410"] -->|"RecoverTopology"| S1["Stage 1: Refresh & clip online ranges<br/>(30s budget)"]
    S1 -->|"1 range (merge/remap)"| M["Keep lease & bounds → Ok(Merged)"]
    S1 -->|"2+ ranges (split)"| S2["Stage 2: is_splitting = true<br/>Create all unowned children from doc<br/>(30s budget)"]
    S2 -->|"All children durable"| S3["Stage 3: Conditional delete parent<br/>(30s capped by expiry)"]
    S3 -->|"Applied / NotFound"| Done["LeaseExit::SplitDeleted<br/>SupervisorActor scans immediately"]
```

1. **Refresh & validate overlapping ranges (30s budget):** Fetch online physical
   partition ranges overlapping `[parent_min, parent_max)` using an
   **error-propagating** topology lookup (retrying real `429`/`5xx` and
   non-online convergence—never flattening transient errors into `409`). Clip to
   the parent range and confirm contiguous tiling.
   - **1 intersection (physical merge or migration remap):** Keep the lease's
     logical bounds, continuation, and ownership unchanged (never widen requests
     or combine independent continuations). Resume polling—applying
     `feed_poll_delay` backoff if consecutive `410` remaps occur without a
     successful page.
2. **Create all child leases (`2+` intersections, 30s budget):** Once child
   creation is admitted, mark `is_splitting = true` (children inherit **only
   persisted** parent `continuation_token` and `processed_at`; unsaved Deferred
   parent progress is abandoned for safe replay). Create each unowned child with
   canonical bounds ID, clipped `feed_range`, child-scoped continuation
   (`for_cfp_range`), inherited `processed_at`, and null `owner`/`last_heartbeat_at`.
   - On `AlreadyExists` or a `transient` error with unknown write outcome, read
     back and validate the existing child **without overwriting or rewinding**
     any progress it has already made.
3. **Conditionally delete parent (30s budget capped by `last_heartbeat_monotonic + lease_expiration_interval`):**
   Only after **every** child is durably confirmed, delete the parent with its
   latest confirmed ETag. On `Applied` or `NotFound`, the parent actor exits
   `Ok(())` (`LeaseExit::SplitDeleted`, never triggering renewal/release errors)
   and `SupervisorActor` immediately acquires the new children.

- **Stage-boundary hygiene:** Before starting Stage 2, each unissued child
  create, and Stage 3, `LeaseActor` checks `stop_requested` (stopping new
  admissions promptly on `stop()` while letting any already-issued write settle)
  and executes a due heartbeat renewal if `clock.now() >= next_renewal` so slow,
  throttled splits do not drift near `lease_expiration_interval`.

Because the parent is never deleted until all children are durable, crashes at
any point leave either the parent or all children present; on restart, polling a
retained parent hits `410/1002` and idempotently finishes the split without
rewinding already-progressed children.

---

## 9. Shutdown and Restart

```mermaid
flowchart LR
    Sup["SupervisorActor sends Stop"] --> C["Cancel pollers & drop untouched<br/>buffered batches without Ack"]
    C --> D{"Dirty Deferred &<br/>!is_splitting?"}
    D -->|"Yes"| W1["1 atomic store.replace(token)<br/>checkpoint + owner = null (30s capped by expiry)"]
    D -->|"No"| W2["store.replace(token)<br/>owner = null (30s capped by expiry)"]
    W1 -->|"Applied"| Done["Reply Ok(()) → LeaseExit::Released → Exit"]
    W2 -->|"Applied"| Done
```

Shutdown obeys **four core invariants**:

1. **Close admission:** `stop()` stops new scans, polls, callbacks, splits, and
   normal checkpoints, cooperatively canceling pending reads, sleeps, and
   callbacks without advancing progress.
2. **Settle issued writes:** Any store write already issued inside a
   `LeaseActor`, `SupervisorActor` scan, or `Bootstrapper` settles within its
   existing `30s` budget; uncertain outcomes never authorize guessed-token
   releases.
3. **Atomic Flush + Release & full join:** Every still-valid owned lease—including
   any lease acquired by an in-flight periodic or split scan—executes **one**
   atomic conditional `replace` concurrently under a fresh `30s` budget (capped
   by `lease_expiration_interval`):
   - **Dirty Deferred & `!is_splitting`:** writes the latest accepted checkpoint
     and `owner = null` in a single `replace` (cutting shutdown RUs/latency in
     half during large SIGTERM shutdowns and eliminating the flush-then-zombie
     window). `412`/`404` reports `Err` because the flush did not commit.
   - **Clean or `is_splitting`:** writes `owner = null` only (preserving the
     persisted parent continuation children inherited). `412`/`404` emits
     `LeaseLost` and settles `Ok(())` because ownership is already gone.
4. **Full join & single outcome:** Split-deleted parents settle as `Ok(())`.
   `stop()` awaits all tasks, shares one outcome across concurrent callers, and
   reports flush/cleanup/`Unknown` failures as `Err`.

| Activity | On `stop()` | On `Unknown` / Timeout | Budget |
| --- | --- | --- | --- |
| Bootstrap | Cancel unissued creates; settle issued; delete `.lock` with latest renewed ETag. | Preserve partial records; fail stop. | `30s` per store op + `30s` cleanup |
| Periodic / split acquire | Settle issued `replace`; if confirmed, release it before returning. | Grant no authority; fail stop. | `30s` |
| Source read / callback | Cancel cooperatively; discard late page. | No progress advanced (not an error). | — |
| Eager checkpoint | Admit no new ack; settle issued write. | End lease; skip release; fail stop. | `30s` |
| Split recovery | Admit no new stage or unissued child create; settle issued stage write; release parent (`owner = null` only) if undeleted. | Preserve children/parent; fail stop. | `30s` per stage |
| Atomic Flush + Release | Single `replace` writing dirty Deferred snapshot (unless `is_splitting`) + `owner = null` once prior mutations settle and authority remains valid. | Locally stopped; skip guessed-token retry; report `Err`. | `30s` per lease (capped by expiry) |

Restart creates fresh runtime state and resumes from each lease's persisted
continuation (or configured start when `continuation_token == null`).

---

## 10. Diagnostics and Stuck-Worker Observability

Diagnostics are designed to **meet or exceed Java and .NET Cosmos CFP** for
live-site debugging across **every** `ChangeFeedLeaseStore` backend (not just
Cosmos DB), supporting a clean **3-hop drill-down** from the whole logical
workload down to the exact failing task or HTTP request without reverse FFI
callbacks or `thread_local!` coupling to `DiagnosticsContext`:

```mermaid
flowchart LR
    H1["Hop 1: Whole Logical CFP<br/>ChangeFeedProcessorMonitor<br/>(leases() / estimate_lag())"] -->|"Identifies offending worker & lease<br/>(owner, lag, last_heartbeat_at, processed_at)"| H2["Hop 2: Offending Worker<br/>worker::status()"]
    H2 -->|"Pinpoints exact stuck task<br/>(activity, activity_duration,<br/>time_since_last_checkpoint, last_error)"| H3["Hop 3: Exact I/O & Kusto<br/>cfp.* logs (activity_id) +<br/>DiagnosticsHandler + Portal JSON"]
```

### Four layered observability signals

1. **Uniform basic lease-store diagnostics (works for *every* store backend):**
   Around every `ChangeFeedLeaseStore` call (`validate`, `read`, `list`,
   `create`, `replace`, `delete`), the driver records uniform operational
   telemetry—operation kind, record ID, monotonic duration, attempt count, and
   outcome (`Applied`, `AlreadyExists`, `ConcurrencyMismatch`, `NotFound`,
   `NotApplied` error, `Unknown` error, `Timeout`)—emitted via structured
   `tracing` events (`cfp.lease_store_op`) and reflected in failure notifications
   and `status()`. Custom SQL/Blob/Redis/DynamoDB/Spanner stores get this for
   free.
2. **Cosmos-specific `DiagnosticsHandler` on *both* clients:**
   - Source reads continue firing any `DiagnosticsHandler` registered on the
     monitored container's `CosmosClient`.
   - `CosmosDbLeaseStore` also invokes any `DiagnosticsHandler` registered on the
     lease container's `CosmosClient`, giving Cosmos users full RU, latency, and
     regional request breakdowns on lease I/O too.
3. **Non-blocking `processor.status()` snapshot (SDK-owned, zero I/O):**
   Backed by a nanosecond short-lock `StatusRegistry` (never awaits
   `SupervisorActor`'s mailbox or any store I/O, so `/healthz` probes never hang
   even when the lease store or a user callback is wedged):

   | Scope | Field | Type | What It Diagnoses |
   | --- | --- | --- | --- |
   | **Processor** | `workload_name`, `worker_name`, `container_rid`, `state` | `&str`, `&str`, `Option<&str>`, `Stopped \| Starting \| Running \| Stopping` | Identifies workload, spots recreated-container RID mismatches, detects stuck startup/shutdown. |
   | **Processor** | `config` summary | `feed_mode`, `checkpoint_policy`, `lease_renew_interval`, `lease_expiration_interval`, `feed_poll_delay`, `max_item_count`, `lease_store_kind` | Eliminates follow-up config questions during live-site triage (also emitted once in `INFO cfp.run_started`). |
   | **Processor** | `owned_lease_count` / `total_leases_seen` | `usize` / `usize` | Immediately spots stranded or foreign-held leases (e.g., `0 / 8`). |
   | **Processor** | `buffered_batches` | `usize` *(0..=`K`)* | Exposes host-side backpressure against the driver's `K` pollers. |
   | **Processor** | `dropped_notifications` | `u64` | Detects stalled notification consumers. |
   | **Per Lease** | `lease_token`, `activity` | `&str`, `Idle \| PollingSource \| BufferedForHost \| WaitingOnHostCallback \| Checkpointing \| RecoveringSplit \| Releasing` | Pinpoints exact phase for each owned lease. |
   | **Per Lease** | `activity_duration` | `Duration` *(monotonic)* | Directly exposes hung callbacks (`WaitingOnHostCallback` for `14m`) or hung store writes (`Checkpointing` for `25s`) for Prometheus/JSON dashboards. |
   | **Per Lease** | `time_since_last_poll` / `time_since_last_heartbeat` / `time_since_last_checkpoint` | `Option<Duration>` | Proves heartbeats are healthy while a callback is stuck, and catches poison-pill replay loops where `last_poll` resets every `5s` while `last_checkpoint` keeps growing. |
   | **Per Lease** | `has_dirty_deferred` | `bool` | Shows unsaved Deferred progress waiting to flush. |
   | **Per Lease** | `consecutive_errors`, `last_error` | `u64`, `Option<LeaseFailureSummary>` | Bounded summary `{ phase, status_code, sub_status, activity_id, is_transient, message, occurred_ago }` (never retains `Box<dyn Error>` chains). |

4. **Bounded Notification Ring Buffer + Java/.NET-parity structured `cfp.*` tracing logs:**
   The driver emits non-blocking per-occurrence notifications (`LeaseAcquired`,
   `LeaseLost`, `LeaseReleased`, `Error`, `Stopped`; default capacity `256`,
   drop-oldest + `dropped_notifications`) alongside structured `cfp.*` events
   carrying machine-parseable fields (`workload_name`, `worker_name`,
   `container_rid`, `lease_token`, `phase`, `attempt`, `duration_ms`,
   `status_code`, `sub_status`, `activity_id`, `is_transient`,
   `write_not_applied`, `outcome`):

   | Level | Events | Error / Cause Detail |
   | --- | --- | --- |
   | **`INFO`** | `cfp.run_started` *(includes config summary & `container_rid`)*, `cfp.bootstrap_completed`, `cfp.lease_acquired`, `cfp.lease_released`, `cfp.split_completed`, `cfp.stop_requested`, `cfp.run_stopped` | Low-frequency lifecycle & ownership transitions (safe at 1,000+ leases). |
   | **`WARN`** | `cfp.lease_lost`, `cfp.failure` *(recoverable)*, `cfp.notification_dropped` | Strictly **compact single-line** `error = %err` + concise `Error::source()` chain + `activity_id` (enabling direct Kusto lookup without multi-MB diagnostics JSON dumps, preventing Java `#49320`). |
   | **`ERROR`** | `cfp.failure` *(terminal / permanent / unconfirmed shutdown flush)*, `cfp.store_panic` | Full cause chain, bounded diagnostic summary, and captured backtrace (when `RUST_BACKTRACE=1`), or caught panic payload + backtrace on `catch_unwind`. |
   | **`DEBUG`** | `cfp.lease_store_op`, `cfp.batch_completed` (`items`, `callback_duration_ms`), `cfp.retry_scheduled` (`delay_ms`, `attempt`), `cfp.batch_abandoned` | Uniform store timing/outcome across all custom backends, user callback latency (AWS KCL parity), retry waits, decode/handler errors. |
   | **`TRACE`** | `cfp.poll_empty`, `cfp.checkpoint_skipped`, `cfp.poll_queue_event` | High-volume `304` polls, Deferred skips, and `PollQueue` scheduling. |

   Public Rust SDK builder notification hooks (`.with_error_handler(...)`,
   `.with_lease_acquired_handler(...)`, `.with_lease_released_handler(...)`) and
   native C ABI bridging onto `cosmos_completion_queue_t` are deferred to
   follow-up PRs.

### How this catches all 5 stuck-worker modes

| Why the worker looks stuck | What you observe immediately |
| --- | --- |
| **1. Repeated errors** (RBAC revoked, lease container 429/deleted, failing split) | Per-lease `Error` notifications + `cfp.lease_store_op` / `cfp.failure` logs (with `activity_id` + cause chain) + `consecutive_errors > 0` in `status()`. |
| **2. Lost / unowned leases** (network blip or crashed peer holding lock) | `LeaseLost` notification + `owned_lease_count < total_leases_seen` (e.g., `0 / 8`) in `status()` (and `owner == None` / stale `last_heartbeat_at` in `ChangeFeedProcessorMonitor::leases()`). |
| **3. Hung user callback** *(zero errors!)* | Lease stays in `activity = WaitingOnHostCallback` with growing `activity_duration` & `time_since_last_checkpoint` while `time_since_last_heartbeat` stays recent. |
| **4. Hung store I/O or stalled FFI consumer** | Lease stays in `Checkpointing`/`RecoveringSplit` with growing `activity_duration`, `buffered_batches == K`, `cfp.lease_store_op` latency spikes, or `dropped_notifications > 0`. |
| **5. False alarm — idle container** | `activity = Idle`, recent `time_since_last_poll`, `owned_lease_count == total_leases_seen`, and `total_estimated_lag() == 0` via `ChangeFeedProcessorMonitor::estimate_lag()`. |

**Privacy boundary:** Application logs, notifications, and `status()` **never**
include credentials, authorization headers, item document bodies, partition-key
values, or raw continuation/session tokens. Application logs (`tracing`) **do**
preserve full error messages, `Error::source()` chains, `activity_id`, and
captured backtraces so debugging never falls below Java/.NET parity; retained
in-memory `status().last_error` entries keep bounded summaries only.

---

## 11. Testing and Verification

Full verification plans, acceptance matrices, anti-flake rules, and seed
policies live in the companion test plan,
**`0035-change-feed-processor-test-plan.md`** (following the
`0031-query-routing.md` / `0032-query-routing-e2e-test-plan.md` split and
`0033-cosmos-spec-tests.md`). Verification spans four tiers:

1. **Tier 1 — Deterministic driver unit tests (`FakeClock`):** Exact monotonic
   timing boundaries, configuration validation, panic isolation, and retry rules.
2. **Tier 2 — Seeded Deterministic Simulation Testing (DST):** Runs the real
   `SupervisorActor`, `LeaseActor`, `Bootstrapper`, and `PollQueue` over
   `FakeClock` + fault-injecting storage across randomized fault schedules,
   asserting Coverage Safety, Monotonic Progress, Single-Owner Safety, and
   Liveness on every step.
3. **Tier 3 — Executable behavioral specs (`cosspec` `#[spec_test]` + `HttpTap`):**
   Public-API E2E and wire checks over hosted emulator, legacy emulator, and
   live accounts.
4. **Tier 4 — Live-account qualification:** Real `AVAD` metadata,
   `If-Modified-Since` start, and physical service splits (plus post-v1 custom
   store conformance helper tracked in `Azure/azure-sdk-for-rust#5757`).

---

## 12. Key Decisions and Rationale

| Decision | Choice | Rationale |
| --- | --- | --- |
| Runtime concurrency | **`SupervisorActor` + `LeaseActor` + Deduplicated Ready-Lease `PollQueue` with `K` bounded pollers (Actor + CSP hybrid)** | Eliminates shared-lock races, mutex poisoning, 40 GB fetch storms at 10K-partition scale, and silent dead-end states; cuts runtime code ~70%; fans out `304` scanning & prefetch I/O inside the driver even for lightweight sequential SDKs (Python/Rust v1) while supporting `P`-way parallel SDK callbacks. *(Rejected alternatives: shared `Arc<Mutex>`/`AtomicU8`, per-lease unthrottled loops, single event loop, pure Sans-IO, Reactive Streams.)* |
| Lease renewal & expiration intervals | **Configurable `lease_renew_interval` (default `10s`, min `1s`) & `lease_expiration_interval` (default `90s`, min `2 * renew`)** | Protects Cosmos DB / custom lease stores on 10K–100K partition workloads (letting callers tune heartbeat RU down) while preventing accidental sub-second storms or zero-margin misconfigurations (`build()` returns `400`). |
| Clock-skew immunity | **100% monotonic `Instant` (`Clock::now()`) for all timers, intervals, expiry, and takeover** | Deferred `300s`, self-authority `lease_expiration_interval`, stale-lease takeover (unchanged `concurrency_token` past `lease_expiration_interval`), and `.lock` takeover (`60s` unchanged token) never compare wall-clock UTC or need server timestamps. Eliminates NTP-jump and cross-host skew split-brain across all store backends; UTC fields stay informational only. |
| v1 callback concurrency | **Serial (1-permit host gate)** | Keeps single-worker v1 simple while preserving `Send + Sync + 'static` handler bounds so raising permits later adds parallelism with zero API break. |
| Driver-to-host boundary | **Reserve-before-poll Ready-Batch Channel (`cap = K`) + drop-oldest Notification Ring Buffer** | Caps buffered RAM to `<= K` pages, keeps SDKs lightweight (`next_batch()`), never stalls heartbeats/notifications, and bridges directly to `cosmos_completion_queue_t` for future FFI hosts with zero reverse callbacks. |
| `ChangeFeedLeaseStore`, `CosmosDbLeaseStore` & `LeaseStoreError` | **Type-safe `CreateOutcome`/`ConditionalOutcome<T>`, `LeaseStoreContext`, per-page `list` timeout, `LeaseStoreError` (`transient`/`permanent` + `.with_write_not_applied()` + `.with_retry_after()`), and `CosmosDbLeaseStore` opting out of ambiguous-outcome write retries** | Makes invalid OCC states unrepresentable, keeps the trait SemVer-extensible (deadline/cancellation hints for FFI/SQL), supports Blob partial-page `list()` and custom-store `Retry-After` delays, aligns errors with `CosmosStatus::is_transient()`, and prevents `CosmosDriver` from turning a committed lost-response write into a fake `409`/`412`/`404`. |
| Bootstrap `.lock` & timeout | **`60s` software expiry + `15s` renewal, no per-create reads, no total `bootstrap_timeout`** | Fast `60s` crash recovery (even without Cosmos TTL); scales to 100,000+ leases without an `O(1)` wall-clock cap killing healthy progress; `30s` per store op still fails fast on hung stores; callers use `tokio::time::timeout` if they want an outer cap. |
| Partition range discovery | **Reuse driver incremental `PartitionKeyRangeCache` (server-decides page size)** | Avoids 1,000 sequential metadata calls on 100K-partition containers; subsequent refreshes are incremental via `If-None-Match`. |
| Lease IDs | **Canonical hex (`to_canonical_hex()`)** | Matches `EffectivePartitionKey` equality and the driver's query-fingerprinting logic; prevents padded vs. trimmed boundaries from creating duplicate leases. |
| Recreated container | **Treated as a new workload** | Bootstrap retains the refreshed `ContainerReference` before `start()`; a running processor never bleeds old checkpoints onto a recreated container. |
| Workload monitor API | **`ChangeFeedProcessorMonitor` with `leases()` (0 source RUs) + `estimate_lag()` exposing `owner`, `last_heartbeat_at`, `processed_at`, and `u64` GLSN lag** | Clearer than `ChangeFeedEstimator`, read-only RBAC friendly (`validate`/`read`/`list` only), safe to inspect owners/heartbeats during source `429` storms, and serves as Hop 1 of the 3-hop drill-down into an offending worker's `status()` and `cfp.*` logs. |
| Diagnostics & debuggability | **3-hop drill-down (`ChangeFeedProcessorMonitor` → non-blocking `StatusRegistry` `status()` → `cfp.*` logs/Kusto), readable Cosmos JSON + direct fail-fast IDs (`cfp:<workload_key>:<record_id>`), both Cosmos `DiagnosticsHandler`s, uniform `cfp.lease_store_op`, and Java/.NET-parity `cfp.*` logs** | Makes leases directly queryable in Cosmos Portal Data Explorer, never blocks `/healthz` probes, keeps `WARN` compact single-line (Java `#49320`), exposes config/`container_rid`/`time_since_last_checkpoint`/`callback_duration_ms`, catches all 5 stuck-worker modes across all store backends, and omits secrets and document payloads. |
| Cosmos lease physical IDs & scope naming | **Fail-fast validation (`cfp:<workload_key>:<record_id>`) using `workload_key` instead of `namespace` or silent escaping** | Canonical Cosmos RIDs already substitute `-` for `/` and never contain illegal item ID characters, so only caller-supplied `workload_name` (or direct `CosmosDbLeaseStore` callers) can introduce `/`, `\`, `?`, `#`, `:`, controls, or `> 1,023` bytes. Failing fast in `ChangeFeedProcessorBuilder::build()` and `CosmosDbLeaseStore` avoids silent escaping, removes the `percent-encoding` dependency, keeps Portal IDs readable, and names the shared workload partition key `workload_key` explicitly rather than the ambiguous `namespace`. |
| Overlapping `start()` error | **`500 InternalServerError`** | Preserves existing PR #5689 contract while ensuring failed `start()` settles to `Stopped` before returning `Err`. |
| Custom lease store setup & internal SDK `CosmosDbLeaseStore` | **`LeaseStoreOptions::cosmos_db(lease_container)` (internal built-in `CosmosDbLeaseStore`) & `LeaseStoreOptions::custom(Arc<dyn ChangeFeedLeaseStore>)`** | Per-processor selection is compile-time safe, lets one singleton `CosmosClient` run multiple stores, keeps `CosmosClient`/`DriverOptions` clean, drops `DriverConfigured` and `From<Arc<CosmosDriver>>`, and maps cleanly to each language SDK's own `LeaseStoreOptions` over FFI. Keeping `CosmosDbLeaseStore` internal on `azure_data_cosmos` (not publicly exported, while remaining intact in `azure_data_cosmos_driver` for driver/native consumers) prevents wrapper or decorator code from polluting `NotApplied` vs. `Unknown` classification, physical IDs, or container validation, since `CosmosClient`'s `DiagnosticsHandler` and `FaultInjectionRule` already cover observability and fault injection. |
| GA protection & C ABI | **SDK-owned `ChangeFeedMode`; defer native C ABI & SDK notification builder hooks** | Zero ungated GA diff; avoids freezing premature C ABI structs before a native processor exists. |
