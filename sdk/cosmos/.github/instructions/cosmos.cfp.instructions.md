---
applyTo: "sdk/cosmos/**/change_feed/**/*"
---

# Cosmos DB Change Feed Processor (CFP) Instructions

- **Governing specifications:** Treat `sdk/cosmos/docs/specs/0034-change-feed-processor.md`
  (architecture & contracts) and `sdk/cosmos/docs/specs/0035-change-feed-processor-test-plan.md`
  (verification tiers & acceptance matrices) as the single source of truth for
  all CFP work.
- **Never silently drift specs to fit broken code:** If implementation or
  prototyping exposes a real constraint in `0034` or `0035`, stop and surface
  the trade-off to the user before modifying a spec requirement or relaxing a
  test assertion. Record approved changes and empirical rationale in `0034` §12.
- **Respect locked §12 architecture (no paradigm thrashing):**
  - Runtime uses **`SupervisorActor`** + **`LeaseActor`** + **Deduplicated Ready-Lease `PollQueue`**
    with `K` reserve-before-poll bounded driver pollers. Do not reintroduce
    shared `Arc<Mutex<OwnedLease>>`, `AtomicU8` lifecycle state machines,
    per-batch spawned Deferred tasks, or unthrottled per-lease polling loops.
  - Keep `SupervisorActor` and `LeaseActor` mutations serialized via `&mut self`
    with zero mutexes held across `.await` and zero foreign `ChangeFeedLeaseStore`
    futures polled inside `std::sync::Mutex`.
- **100% monotonic clock decisions (zero clock-skew math):**
  - All timeouts, retry waits, `lease_renew_interval`, `lease_expiration_interval`
    self-authority caps (captured *before* RPC per Gray & Cheriton), Deferred
    `max_interval`, stale-lease takeover (`concurrency_token` unchanged
    `> lease_expiration_interval`), and bootstrap `.lock` takeover (`> 60s`
    unchanged) must use monotonic `Clock::now()` (`Instant`).
  - Never perform expiry, interval, or scheduling arithmetic on wall-clock UTC
    (`Clock::utc_now()` / `OffsetDateTime`). Persisted RFC 3339 UTC fields
    (`last_heartbeat_at`, `processed_at`) are informational/audit fields only.
- **Zero ungated GA blast radius:**
  - Keep all CFP types, modules, and driver seams strictly behind
    `#[cfg(feature = "unstable_change_feed_processor")]`.
  - Keep `azure_data_cosmos::options::ChangeFeedMode` SDK-owned (never re-export
    the driver enum onto the GA surface).
  - Do not add CFP C ABI exports to `azure_data_cosmos_driver_native` until a
    native processor consumes the completion queue.
- **Lease store & OCC invariants:**
  - Use type-safe `CreateOutcome` (`Applied(token) | AlreadyExists`) and
    `ConditionalOutcome<T>` (`Applied(T) | ConcurrencyMismatch | NotFound`),
    `LeaseStoreContext`, and `LeaseStoreError` (`transient`/`permanent` +
    `.with_write_not_applied()` + `.with_retry_after()`).
  - `CosmosDbLeaseStore` mutations must opt out of ambiguous-outcome write
    retries on `CosmosOperation` (`408`, `500`/`502`/`504`, post-send drops),
    return `continuation: None` immediately when a query plan drains, run
    `validate()` on both `CosmosDb` and `Custom` paths, and store readable
    fail-fast validated IDs (`cfp:<workload_key>:<record_id>`) + nested JSON
    payloads (`payload_b64` binary fallback).
  - Wrap every `ChangeFeedLeaseStore` invocation in `catch_unwind`.
- **Diagnostics & logging discipline:**
  - Keep `processor.status()` backed by a non-blocking `StatusRegistry` (never
    awaiting `SupervisorActor`'s mailbox or store I/O).
  - Keep `WARN` `cfp.*` logs compact single-line (no multi-MB diagnostics JSON
    dumps); preserve `workload_name`, `worker_name`, `container_rid`,
    `lease_token`, `phase`, `attempt`, `duration_ms`, `status_code`,
    `sub_status`, `activity_id`, and `Error::source()` chains. Never log
    credentials, auth headers, document bodies, PK values, or raw tokens.
- **Spec-first tests per slice:**
  - Implement tests from `0035-change-feed-processor-test-plan.md` before or
    alongside each code slice (`FakeClock` unit tests, Seeded DST asserting all
    4 global invariants, and `cosspec` `#[spec_test]` + `HttpTap` wire checks).
  - Every test barrier/channel await must have an explicit timeout; never add
    wall-clock `< Ns` upper-bound assertions in unit or emulator tests.
  - Before committing or requesting review, run `cfp-pre-commit-check.ps1`
    (fmt, clippy, default-feature GA build, monotonic guard, and Tier 1 + Tier 2
    DST tests).
- **Commit & push discipline (single PR):**
  - **One slice = one green commit (~200–500 LOC):** Never bundle unrelated
    cleanup, refactor, and new behavior in one commit. Every commit must pass
    `cfp-pre-commit-check.ps1` so reviewers can walk the PR commit-by-commit
    and `git bisect` stays clean.
  - **Separate spec deltas from code commits:** Land approved `0034`/`0035`
    updates in their own small commit, never buried inside a code commit.
  - **Commit locally, push only at reviewed milestones:** Commit each slice
    locally and pause for human `git diff HEAD~1` review before pushing to the
    draft PR (no unreviewed auto-pushes or noisy CI loops).
  - **Append-only once peer review starts:** Never force-push after human
    reviewers begin commenting; append focused fix commits so inline GitHub
    review threads stay anchored (squash on merge).
