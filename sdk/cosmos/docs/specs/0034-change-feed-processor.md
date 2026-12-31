# Azure Cosmos DB Change Feed Processor: Single-Worker Detailed Design

<a id="azure-cosmos-db-change-feed-processor"></a>

**Status**: Draft\
**Date**: 2026-12-08\
**Feature gate**: `unstable_change_feed_processor` (off by default)\
**Crates**: `azure_data_cosmos`, `azure_data_cosmos_driver`\
**Test plan**: [0035](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0035-change-feed-processor-test-plan.md)

## Table of Contents

- [1. Purpose and Scope](#1-purpose-and-scope)
  - [1.1 Scope](#11-scope)
  - [1.2 Non-goals](#12-non-goals)
  - [1.3 Compatibility](#13-compatibility)
- [2. Requirements](#2-requirements)
  - [2.1 Functional requirements](#21-functional-requirements)
  - [2.2 Non-functional requirements and guarantees](#22-non-functional-requirements-and-guarantees)
- [3. Conceptual Design](#3-conceptual-design)
- [4. Workload Initialization](#4-workload-initialization)
  - [4.1 Workload Identity](#41-workload-identity)
  - [4.2 Initializing a New Workload](#42-initializing-a-new-workload)
  - [4.3 Resuming an Existing Workload](#43-resuming-an-existing-workload)
  - [4.4 Interrupted Initialization](#44-interrupted-initialization)
- [5. Lease Management](#5-lease-management)
  - [5.1 Discovery](#51-discovery)
  - [5.2 Acquisition and Stealing](#52-acquisition-and-stealing)
  - [5.3 Heartbeating](#53-heartbeating)
  - [5.4 Checkpointing](#54-checkpointing)
  - [5.5 Release](#55-release)
  - [5.6 Lease Ownership Loss](#56-lease-ownership-loss)
  - [5.7 Retirement](#57-retirement)
- [6. Change Feed Processing](#6-change-feed-processing)
  - [6.1 Determining the Read Position](#61-determining-the-read-position)
  - [6.2 Reading Changes](#62-reading-changes)
  - [6.3 Delivering a Batch](#63-delivering-a-batch)
  - [6.4 Acknowledgement and Abandonment](#64-acknowledgement-and-abandonment)
  - [6.5 Checkpoint Policies](#65-checkpoint-policies)
  - [6.6 Feed Replay](#66-feed-replay)
- [7. Scheduling and Backpressure](#7-scheduling-and-backpressure)
  - [7.1 Polling Eligibility](#71-polling-eligibility)
  - [7.2 Fairness](#72-fairness)
  - [7.3 Backpressure](#73-backpressure)
- [8. Topology Changes](#8-topology-changes)
  - [8.1 Detecting Topology Changes](#81-detecting-topology-changes)
  - [8.2 Partition Splits](#82-partition-splits)
  - [8.3 Partition Merges](#83-partition-merges)
  - [8.4 Interrupted Split Recovery](#84-interrupted-split-recovery)
- [9. Shutdown and Recovery](#9-shutdown-and-recovery)
  - [9.1 Graceful Shutdown](#91-graceful-shutdown)
  - [9.2 Operations in Progress During Shutdown](#92-operations-in-progress-during-shutdown)
  - [9.3 Shutdown Outcomes](#93-shutdown-outcomes)
  - [9.4 Restart and Crash Recovery](#94-restart-and-crash-recovery)
- [10. Monitoring and Diagnostics](#10-monitoring-and-diagnostics)
  - [10.1 Workload Monitoring](#101-workload-monitoring)
  - [10.2 Processor Alerts](#102-processor-alerts)
  - [10.3 Diagnostics](#103-diagnostics)
- [11. Domain Model](#11-domain-model)
  - [11.1 Workload Identity](#111-workload-identity)
  - [11.2 Lease](#112-lease)
  - [11.3 Lease Ownership](#113-lease-ownership)
  - [11.4 Processing Progress](#114-processing-progress)
  - [11.5 Batch](#115-batch)
  - [11.6 State Ownership and Lifetime](#116-state-ownership-and-lifetime)
- [12. Component Responsibilities](#12-component-responsibilities)
  - [12.1 Driver and Host SDK](#121-driver-and-host-sdk)
  - [12.2 Bootstrap](#122-bootstrap)
  - [12.3 Supervisor](#123-supervisor)
  - [12.4 LeaseActor](#124-leaseactor)
  - [12.5 PartitionProcessor](#125-partitionprocessor)
  - [12.6 TopologyCoordinator](#126-topologycoordinator)
- [13. Component Contracts and Interactions](#13-component-contracts-and-interactions)
  - [13.1 Bootstrap → Supervisor](#131-bootstrap--supervisor)
  - [13.2 Supervisor → LeaseActor](#132-supervisor--leaseactor)
  - [13.3 LeaseActor → PartitionProcessor](#133-leaseactor--partitionprocessor)
  - [13.4 PartitionProcessor → LeaseActor](#134-partitionprocessor--leaseactor)
  - [13.5 PartitionProcessor ↔ Host SDK](#135-partitionprocessor--host-sdk)
  - [13.6 PartitionProcessor → TopologyCoordinator](#136-partitionprocessor--topologycoordinator)
  - [13.7 TopologyCoordinator → LeaseActor](#137-topologycoordinator--leaseactor)
- [14. Lease Store Contract](#14-lease-store-contract)
  - [14.1 Responsibilities](#141-responsibilities)
  - [14.2 Storage Guarantees](#142-storage-guarantees)
  - [14.3 Lease Store Interface](#143-lease-store-interface)
  - [14.4 Operation Outcomes](#144-operation-outcomes)
  - [14.5 Error Classification](#145-error-classification)
  - [14.6 Persisted Records](#146-persisted-records)
  - [14.7 Cosmos DB Provider](#147-cosmos-db-provider)
- [15. Concurrency and Synchronization](#15-concurrency-and-synchronization)
  - [15.1 Execution Model](#151-execution-model)
  - [15.2 Lease Mutation Serialization](#152-lease-mutation-serialization)
  - [15.3 Lease Ownership Publication](#153-lease-ownership-publication)
  - [15.4 Request Coordination](#154-request-coordination)
  - [15.5 Polling Capacity](#155-polling-capacity)
  - [15.6 Cancellation and Task Completion](#156-cancellation-and-task-completion)
- [16. Timing and Retry Policies](#16-timing-and-retry-policies)
  - [16.1 Clock Selection](#161-clock-selection)
  - [16.2 Lease Store Operation Timeouts and Retries](#162-lease-store-operation-timeouts-and-retries)
  - [16.3 Change Feed Read Timeouts and Retries](#163-change-feed-read-timeouts-and-retries)
  - [16.4 OCC Conflict Resolution](#164-occ-conflict-resolution)
  - [16.5 Scheduling Intervals and Replay Delays](#165-scheduling-intervals-and-replay-delays)

---

## 1. Purpose and Scope

This document specifies the single-worker design of the Azure Cosmos DB
Change Feed Processor (CFP) for the Rust SDK and its underlying driver.
One worker processes all feed ranges of a workload, which can span multiple
leases and physical partitions.

It defines the domain model, component responsibilities, behavioral contracts,
interactions, and recovery guarantees required to implement the processor.
The companion Architecture Decision Record (ADR) covers the architectural
decisions, public SDK and driver APIs, and customer-facing configuration.

### 1.1 Scope

This specification covers single-worker change feed processing, including:

- Workload initialization and pluggable lease storage.
- Lease discovery, acquisition, maintenance, and release.
- Change feed processing in Latest Version and All Versions and Deletes modes.
- Eager and Deferred checkpointing.
- Scheduling, fairness, and bounded resource consumption.
- Partition splits and merges.
- Graceful shutdown, restart, and failure recovery.
- Workload monitoring and diagnostics.

### 1.2 Non-goals

#### Out of scope for 0034

- Load balancing across cooperating workers, a CFP goal covered by the
  multi-worker extension (spec 0036).
- Parallel change feed batch callbacks.
- Native C ABI bindings.

#### Product non-goals

- Exactly-once execution of application side effects or committing them
  in the same transaction as a checkpoint.
- Cross-SDK lease migration.

### 1.3 Compatibility

The processor is available behind the `unstable_change_feed_processor` feature
gate, disabled by default. Disabling the feature introduces no public API or
behavioral changes to the existing SDK or driver. `ChangeFeedMode` remains
an SDK-owned type.

---

## 2. Requirements

### 2.1 Functional requirements

| Customer need | Expected behavior |
| --- | --- |
| Configure a workload | The application selects the source container, feed mode, starting position, checkpoint policy, and change handler. |
| Start a new workload or resume an existing one | The processor determines the [read position](#61-determining-the-read-position) separately for each feed range. |
| Follow changes across the container | The processor continuously reads eligible changes from all feed ranges, including ranges that become active after an idle period. |
| Process changes in batches | The processor delivers nonempty batches to the application's handler. Empty results do not invoke it. |
| Save progress | The processor saves the position reached after successful processing according to the checkpoint policy. It never advances past a failed batch. |
| Recover after an interruption | The processor resumes from durable progress without skipping eligible changes, subject to the [delivery guarantees](#22-non-functional-requirements-and-guarantees). |
| Adapt to partition changes | Processing continues across partition splits and merges without application intervention. |
| Stop gracefully | The processor stops taking new work, requests cancellation and [confirms local termination](#93-shutdown-outcomes) without releasing processing leases. |
| Monitor a workload | The application can observe processor health, identify failures, and estimate how far processing lags behind the source. |

### 2.2 Non-functional requirements and guarantees

- **At-least-once delivery.** The handler receives each eligible change at
  least once, subject to the feed mode, starting position, and service
  retention. Applications must tolerate duplicates. Before the first
  checkpoint, restarting from [`Now`](#61-determining-the-read-position) can
  miss changes between the original start and the restart.
- **Ordering.** Changes for the same partition key arrive in feed order.
  There is no ordering guarantee across keys.
- **Workload independence.** Workloads on the same container track their
  progress independently. Advancing one does not advance another.
- **Failure isolation.** A failure confined to one feed range does not stop
  processing on other healthy ranges.
- **Fairness.** Each range that remains ready gets opportunities to process
  changes as capacity becomes available. Throughput need not be equal.
- **Bounded resource use.** Concurrent reads and outstanding batches share a
  configured limit that does not grow with the number of feed ranges. When
  the application falls behind, the processor slows reads rather than
  dropping changes.
- **Safe cancellation and restart.** Cancellation never marks unfinished
  work as successful. A restart uses saved progress, not progress held only
  in memory.

---

## 3. Conceptual Design

`billing` and `inventory` independently consume changes from the same
`orders` container. Each independent use of the change feed is a **workload**.

A **feed range** is a contiguous interval of effective partition keys
(EPKs) in the `orders` container. The processor initially derives one feed
range from each partition key range. Each change feed read targets one
partition key range, even if it reads only part of that range.

A **lease** is a workload's durable record for one feed range. For the same
feed range, `billing` and `inventory` have separate leases.

In this design, one **worker** (a running processor instance) manages all
the leases for a workload. Each lease can hold a **checkpoint**, the durable
position from which to resume reading that range. When `billing` restarts,
it resumes each range from its own saved checkpoint without changing
`inventory`'s progress.

---

## 4. Workload Initialization

<a id="5-workload-bootstrap"></a>

Before `billing` can process changes from `orders`, it needs a durable lease
for every feed range. Initialization establishes that coverage once. It does
not give the worker ownership of any processing lease.

### 4.1 Workload Identity

<a id="51-business-rules"></a>

The workload name, source account ID, and resource IDs of the source database
and container identify a workload. `billing` and `inventory` therefore use
separate records even when they share both `orders` and the same lease store.

On each start, the worker validates the lease store before reading workload
records. For a Cosmos DB lease container, it checks for partitioning on `/id`
and no positive default time to live. The first `start()`, not construction,
resolves the current source identity before selecting records. Later starts
of the same processor reuse that identity. Recreating `orders` under the
same name gives it a new resource ID. The old processor's reads fail without
a guaranteed error code. Use a new processor for the new container; it does
not inherit the old checkpoints.

### 4.2 Initializing a New Workload

The worker reads the workload's initialization marker, `.info`. A valid
marker means the workload was initialized. A failed read, a record under
the wrong key or a feed mode mismatch is an error, not evidence of absence.
If the marker is absent:

1. Confirm acquisition of the workload's bootstrap lock, `.lock`, then
   recheck `.info`. Another worker may have finished while this one waited.
2. If the marker is still absent, [plan coverage](#coverage-planning) using
   all pages of a validated lease listing. Create only [safe missing ranges](#44-interrupted-initialization)
   as unowned leases without checkpoints. Bound concurrent creates and
   stop issuing new ones on the first failure.
3. Publish `.info` last, only if initialization is still active and the
   listed and newly confirmed leases cover `["", "FF")` without gaps or
   overlaps. Never republish an existing marker.
4. Release the lock. After initialization succeeds, the worker can acquire
   processing leases.

Use atomic create-if-absent for both leases and `.info`. During active
initialization, if a create reports `AlreadyExists` or an unknown outcome,
read back and validate the matching record. If it cannot be confirmed,
fail initialization without overwriting it. Keep confirmed records.

<a id="coverage-planning"></a>

**Coverage planning.** Use the driver's shared `PartitionKeyRangeCache`
with `a-im: Incremental feed` and service-selected page sizes. Propagate
lookup errors, including `429` and `5xx`, without converting them to `400`.
The routing map supplies physical ranges in ascending lower-bound order.
Sort leases once by typed EPK bounds, lower ascending then upper descending.
Without `.info`, reject all overlaps between leases, including nesting.

| Leases overlapping a physical range | Plan |
| --- | --- |
| None | Propose the entire range, subject to the [missing-range checks](#44-interrupted-initialization). |
| One lease containing the range | Already covered, even if the lease spans several partitions. |
| Several leases that exactly tile the range | Already covered, as after a merge. |
| Any other partial coverage | Reject the plan. Do not fill fragments. |

The plan makes no writes. For `P` physical ranges and `L` leases, one
forward pass takes `O(P + L)` comparisons after sorting, `O(P + L log L)`
overall. Listing order must not affect the result. Even for workloads
with 100,000 or more partitions, [operation budgets](#162-lease-store-operation-timeouts-and-retries)
apply per call, not to initialization as a whole.

### 4.3 Resuming an Existing Workload

By default, a valid `.info` on the first read is enough. Initialization
skips the lock, partition range lookup, lease listing, and creation. The worker
then discovers and claims leases for processing.

With `lease_verification_enabled_on_restart` enabled, the worker takes the
lock and verifies coverage even when `.info` exists. It accepts a parent
and its nested children from an interrupted split, but rejects gaps and
partial overlaps. It does not create leases, republish `.info`, or repair
the split. [Split recovery](#84-interrupted-split-recovery) belongs to processing.

### 4.4 Interrupted Initialization

<a id="bootstrap-safety-rules"></a>

Suppose initialization stops before publishing `.info`. Of the three
`orders` ranges, only `-40` and `80-FF` have leases. If both are unowned
and have no checkpoints, the next worker can confirm the lock, recheck
the marker, and create just `40-80`. It preserves the other leases and
publishes `.info` only after confirming full coverage.

A failed or incomplete listing never proves a range is missing. If coverage
is incomplete and any surviving lease has an owner or a checkpoint, fail
initialization before creating anything. Keep all existing leases and
checkpoints. With complete coverage, an owner or checkpoint alone does
not prevent [publishing the missing marker](#42-initializing-a-new-workload).

**Lock acquisition.** If `.lock` is held, poll with exponential backoff
and recheck `.info`. A waiter can take over only after observing the same
optimistic concurrency control (OCC) token for **strictly more than `60s`**
on its monotonic clock. A token change restarts the wait. No store TTL or
UTC comparison is needed. Only a [confirmed create](#144-operation-outcomes)
or a confirmed conditional takeover using the observed token grants the
lock. An uncertain lock write fails the attempt. Never adopt a lock by
matching `worker_name` or delete it to resolve uncertainty.

**Lock renewal.** Every `15s`, conditionally replace the lock using its
latest confirmed token while initialization continues. Local lock expiry
is `60s` from the monotonic start of the last confirmed lock write.
A transient `NotApplied` renewal may retry before
expiry without extending it. On detecting expiry, loss, a token mismatch,
an unknown outcome or a terminal renewal failure, cancel initialization
and leave the lock for takeover. Initialization does not reread the lock
or check its deadline before each write. After a stall, a write can start
before renewal detects expiry.

**Terminal processing lease creation failure.** Stop issuing new creates
and retries. Do not attempt to publish `.info`. `start()` returns the
original creation failure. The worker need not wait for responses to other
processing lease creates it already issued. Those writes may still commit.
Preserve partial records and repeat the [coverage checks](#coverage-planning)
on the next initialization attempt.

**Cleanup.** Cancellation stops new creates, retries and marker publication.
Outside shutdown, let issued writes, including `.lock` renewals, settle
within their individual budgets. Only the processing lease creates
described above are exempt. Delete `.lock` only if still held, with no unresolved
lock write, using its latest confirmed token and a separate
[operation budget](#162-lease-store-operation-timeouts-and-retries).
An absent lock is success. Report cleanup errors alongside any original
failure. During [shutdown](#92-operations-in-progress-during-shutdown),
do not wait for remote confirmation.

---

## 5. Lease Management

### 5.1 Discovery

The worker discovers leases immediately after workload initialization and
periodically thereafter, even when it holds all previously discovered leases.

Each cycle lists only the current workload's records. Exclude `.info`,
`.lock` and locally tracked leases from acquisition. Evaluate fresh records,
not predicted expiration times. Report invalid records and failed or
uncertain claims and continue with other eligible leases. Report a failed
listing page and end only that cycle. Existing actors and confirmed claims
continue. The supervisor adds no loop beyond [store retries](#162-lease-store-operation-timeouts-and-retries).

Cycles never overlap. The acquisition interval starts without jitter when
the preceding cycle completes, even on failure. Only confirmed split-parent
retirement prompts early discovery, immediately or as soon as the current
cycle finishes. Release, loss and abnormal exit do not shorten the wait.
No new cycle starts during shutdown.

### 5.2 Acquisition and Stealing

<a id="61-lease-ownership"></a>
<a id="612-acquisition-eligibility"></a>

A worker acquires an unowned lease or steals an expired lease that still
names a worker.

| Lease state | Eligibility |
| --- | --- |
| Unowned | Immediately eligible for acquisition |
| Owned, not expired | Ineligible |
| Owned, expired | Eligible for stealing |

A worker considers a lease expired only when its current UTC time is
strictly greater than the persisted heartbeat plus the lease expiration
interval. Expiration permits a conditional steal attempt; it does not revoke
lease ownership. The same rule applies after a restart, even if the recorded
worker name matches. A matching name alone never establishes lease ownership.
An invalid owned heartbeat is a [validation error](#146-persisted-records),
not evidence of expiration.

Only one worker instance can be the current owner of a given workload's
lease. There is no transfer or load-balancing operation. Live workers of
the same workload must have distinct names; the processor does not detect
duplicates. Each worker's expiration interval must exceed every peer's
renewal interval.

Acquisition and stealing conditionally update the lease using the OCC
token obtained during discovery. They set the worker name and heartbeat
while preserving the feed range and checkpoint.
Only a confirmed update establishes lease ownership. An OCC token mismatch
or a missing lease is ordinary contention. An uncertain outcome never
establishes lease ownership.

**Updating an owned lease.** Heartbeating, checkpointing and release each
begin with a fresh point read. The worker verifies lease ownership and
conditionally replaces the lease using the OCC token returned by that read.
If the worker cannot verify ownership, it does not issue the write.
Apply the mutation to the freshly read record, not a cached copy.
Never reuse a cached token after a conflict or unknown outcome. A stale
token cannot authorize a conditional write. [Parent retirement](#57-retirement)
has no such storage condition.

### 5.3 Heartbeating

<a id="613-lease-state-mutations-and-renewal"></a>

A worker periodically renews each lease it owns. Neither renewal nor loss
detection waits for polling capacity, a callback, an unresolved batch or
replay backoff. Renewal updates only the heartbeat and preserves the
stored checkpoint.

A successful renewal or checkpoint restarts the renewal interval.

| Outcome | Behavior |
| --- | --- |
| Renewal succeeds | Continue processing and schedule the next renewal. |
| Renewal fails without confirmed lease ownership loss | Report the failure, continue processing and attempt renewal at the next interval. |
| Lease ownership loss is confirmed | Stop processing the affected lease without checkpointing or releasing it. |

A failed renewal does not independently terminate lease ownership, even
when failures persist beyond the lease expiration interval.
It neither blocks checkpointing nor starts a separate reconciliation loop.
After an unknown outcome, the next scheduled renewal reads the lease
afresh. A late successful renewal still counts if its period is active.
Discard responses for an ended period. See [renewal timing](#165-scheduling-intervals-and-replay-delays).

### 5.4 Checkpointing

<a id="eager-checkpoint-rule"></a>

The checkpoint policy determines when to save progress. When a checkpoint
is due, the worker saves the continuation, processing timestamp and updated
heartbeat in one write. Only confirmed success advances durable progress and
renews the lease.

The following outcomes apply during normal processing. See [§9.2](#92-operations-in-progress-during-shutdown)
for checkpoints in progress during shutdown.

| Outcome | Behavior |
| --- | --- |
| The checkpoint succeeds. | Continue processing from the saved position. |
| The initial lease read exhausts its transient retries. | Keep ownership and replay the feed after backoff. |
| The store rejects the write for a reason other than an OCC conflict or ownership loss and confirms it did not take effect. | After any permitted store retries, keep ownership and replay the feed after backoff. This applies to both transient and permanent rejections. |
| The write encounters an OCC conflict. | Reread the lease and verify ownership before retrying with the fresh token, within the conflict budget. |
| The worker cannot tell whether the write succeeded. | End processing for this ownership period. |
| The initial read fails permanently, the conflict budget is exhausted or a conflict reread fails after its own permitted retries. | End processing for this ownership period. |
| Lease ownership loss is confirmed. | Stop processing this lease and make no further writes, including release. |

The worker retries the same store write only when the failure is transient
and the store confirms the write did not take effect. Resolving an OCC
conflict requires a [fresh read](#164-occ-conflict-resolution) instead.
Local validation errors and unclassified write failures are not confirmed
provider rejections.

On failure, report the error, resolve any waiting acknowledgement without
durable success and return any held capacity. For [same-period replay](#66-feed-replay),
discard the failed pending position and start a new poll after
[backoff](#165-scheduling-intervals-and-replay-delays). Replay does not
trigger release or rediscovery. Do not retry the checkpoint before that poll.

When a checkpoint failure ends processing for this ownership period, the
worker stops reading, delivering batches and checkpointing for that lease.
If eligible, it attempts one [conditional release](#55-release). Cleanup
never resubmits the failed checkpoint candidate, even if shutdown begins.
Processing resumes only after the worker confirms a new
[acquisition or steal](#52-acquisition-and-stealing).

### 5.5 Release

<a id="611-lease-ownership-rules"></a>

**Release clears only `owner`.** Release applies when processing ends for
one lease while the worker is still running, not when the worker stops.
For an eligible lease, the worker performs
a fresh point read and verifies ownership. It then conditionally replaces
the record using that read's OCC token, setting `owner` to `null` and
preserving the stored continuation, `processed_at`, heartbeat and all other
fields. Once released, the lease is immediately available for acquisition.

Release preserves any committed checkpoint found by the fresh read.
The worker never substitutes cached or pending progress for stored state.
Neither release nor cleanup initiates a checkpoint. [Shutdown](#92-operations-in-progress-during-shutdown)
cancels an in-progress release without starting another one.

After confirmed ownership loss, the worker does not attempt release. If
the release read fails, the worker reports the failure and writes nothing.
If the write encounters an OCC conflict (`412`), the worker does not retry
with a newer token or overwrite the new owner.

The worker reports any failed or uncertain release and finishes local
cleanup. It never blindly retries a write whose outcome is uncertain. A
lease that still names an owner can be stolen after expiration. See
[§9.3](#93-shutdown-outcomes) for how release affects `stop()`.

### 5.6 Lease Ownership Loss

A worker confirms lease ownership loss when it observes that the lease no
longer exists, has no owner or names another worker.

Upon confirmed loss, the worker:

- Stops initiating new reads and application callbacks for that lease.
- Stops heartbeating and discards pending checkpoint progress.
- Performs no further lease mutations, including release.

Report the loss and invalidate the period's handles. A running callback
may finish and overlap the next owner's callback, but its outcome cannot
advance the checkpoint. A late response cannot restore ownership.

A failed lease-store operation, an OCC conflict or lease expiration alone
does not establish lease ownership loss.

Processing resumes only after a subsequent acquisition or steal is confirmed.

**Open question:** A stalled worker can resume polling or invoking callbacks
after another worker steals its lease, until a lease read or write reveals
the change. Should this local overlap be bounded further?

### 5.7 Retirement

Release leaves a lease available for acquisition. Retirement removes a lease
because durable replacements cover its entire logical range.

Before retiring a split parent, the worker verifies that it still owns the
parent lease and that the persisted child leases cover the parent's entire
range without gaps or overlaps. Only then, and only if shutdown has not
begun, does it delete the parent by ID without an OCC token.

- If the store confirms deletion or that the parent is already absent, the
  ownership period ends without release. Retirement prompts immediate
  [discovery](#51-discovery) unless shutdown has begun.
- If the store confirms that deletion failed and the worker still owns the
  parent, the worker reports the failure and keeps the parent and children
  for later recovery.
- If the outcome is uncertain, the worker reports it, stops processing the
  parent locally and keeps the children. It neither releases the parent nor
  blindly retries the delete.

A [partition merge](#83-partition-merges) alone does not retire a lease.

---

## 6. Change Feed Processing

Once a worker establishes lease ownership, it reads changes from the
associated feed range, delivers them to the application handler and records
successfully processed progress. Each feed range progresses independently.

### 6.1 Determining the Read Position

When a worker begins processing a lease, including after restart or
reacquisition, it resumes from the stored checkpoint, if available.
Otherwise, it uses the workload's configured starting position.

| Starting position | Behavior |
| --- | --- |
| `Now` (default) | Read changes from the current position onward. |
| `Beginning` | Read from the earliest available position. |
| `PointInTime` | Read changes after the specified UTC timestamp. |

`Beginning` and `PointInTime` are supported only in Latest Version mode.
That mode can omit intermediate versions superseded before the read.

During processing, the worker reads from the latest accepted position,
which may be ahead of the durable checkpoint under Deferred checkpointing.

For example, if `billing` has accepted progress through `C120` but persisted
only `C100`, normal processing continues from `C120`. After a restart,
processing resumes from `C100`.

**`Now` is not a durable position.** If processing restarts before the first
checkpoint is persisted, the worker resolves `Now` again and may skip changes
that occurred in the interim.

### 6.2 Reading Changes

The worker reads changes from each feed range using its current read
position. It does not read again for the same lease until the current
batch and any required checkpoint have been resolved.

A valid page contains zero or more changes and a usable continuation
token, even for an empty `200 OK` or a `304 Not Modified`. Only the
initial read position may lack a token. Validate the response envelope
and continuation before returning a page to the processor.

| Response | Behavior |
| --- | --- |
| Nonempty `200 OK` | Deliver the changes to the application handler. |
| Empty `200 OK` or `304 Not Modified` with a changed continuation | Skip the handler and apply the checkpoint policy to the new position. |
| Empty `200 OK` or `304 Not Modified` with an unchanged continuation | Skip the handler and record no new progress. Previously accepted progress may still be due for persistence. |

**Topology signal.** If the read signals a partition change, the worker
[checks the topology](#8-topology-changes) instead of retrying the read
as an ordinary failure.

**Failed or uncertain read.** For other read failures, including timeouts
and throttling, the worker keeps lease ownership and the same read position.
It applies the [source retry rules](#163-change-feed-read-timeouts-and-retries). If the
read still fails or its outcome remains uncertain, the worker reports the
failure and waits `feed_poll_delay` before polling again.

**Malformed successful response.** A malformed page or a missing, blank
or otherwise unusable continuation prevents the worker from establishing
a safe next position. This includes a token the worker cannot parse or
associate with the lease's feed range. The worker reports the error,
delivers nothing, returns polling capacity immediately and stops processing
only this lease. It neither advances progress nor substitutes an older token.

The worker discards pending Deferred progress, including progress accepted
before the failed read. If eligible, it attempts one [conditional release](#55-release)
without changing the stored checkpoint. It does not repeat a release
already started by shutdown or renew the lease afterwards. Other leases
continue processing.

An error returned while decoding an application item on a valid page causes
[batch abandonment](#64-acknowledgement-and-abandonment), not lease cleanup.

### 6.3 Delivering a Batch

The worker delivers each nonempty page of changes to the application handler
as a single batch. Before delivery, it verifies that it still holds lease
ownership and that shutdown has not begun.

The worker invokes at most one change feed batch handler at a time, following the
[delivery and ordering guarantees](#22-non-functional-requirements-and-guarantees).
The host SDK decodes the raw JSON items into `ChangeFeedItem<T>` values
before invoking the handler once for that delivery. The processing context
identifies the lease and carries only source-read diagnostics. It cannot
change ownership or checkpoint. Capture the container RID once per run.
If deserialization fails, the worker does not invoke the handler.

In All Versions and Deletes mode, preserve the operation type (`Create`,
`Replace` or `Delete`), per-partition monotonic log sequence number (LSN),
conflict resolution timestamp, previous image LSN and time-to-live expiry
indicator. For deletes, preserve the item ID and raw partition key object.

### 6.4 Acknowledgement and Abandonment

The worker acknowledges a batch only after the application handler completes
successfully. Acknowledgement applies to the entire batch; partial
acknowledgement is not supported.

The host isolates unwinding panics both when calling the handler and
when polling its future. A handler panic, error or other unsuccessful
completion abandons the batch. An unexpected panic in the SDK dispatch
loop instead [stops the run](#156-cancellation-and-task-completion).
Repeated failures never justify skipping an item.
Replay can repeat application side effects; the processor cannot undo them.

| Outcome | Behavior |
| --- | --- |
| Acknowledged | Apply the checkpoint policy to the batch's continuation token. |
| Abandoned | Preserve the previous accepted position and replay the batch after the configured polling delay while processing continues under the same lease ownership period. |

An acknowledgement does not necessarily imply that progress has been
persisted. This depends on the checkpoint policy.

An acknowledgement received after shutdown begins or lease ownership
ends cannot advance progress or affect a subsequent ownership period.

### 6.5 Checkpoint Policies

**Eager.** The worker persists progress before reading ahead whenever the
handler successfully processes a nonempty batch or an empty page advances
the continuation.

**Deferred (default).** The worker accepts progress in memory. If there is
no durable continuation, it persists the first accepted position immediately.
Otherwise, a flush is due when at least the configured interval (five minutes
by default) has elapsed since the last successful checkpoint, measured on
the monotonic clock. The worker checks when it accepts progress and before
reading ahead, flushing pending progress if due.

With no pending progress, a flush does nothing. A confirmed flush clears
only the position it persisted. An unchanged empty page may trigger a due
flush but does not change the pending position or its timestamp.

An acknowledgement that triggers a checkpoint waits for its outcome.
Otherwise, a Deferred acknowledgement need not wait for persistence.
Neither policy allows the worker to read past a required checkpoint until
the store confirms it. Both follow the [persistence and failure rules in
§5.4](#54-checkpointing). When processing ends, the worker discards any
Deferred progress still pending in memory. [Shutdown](#92-operations-in-progress-during-shutdown)
does not trigger a checkpoint.

For example, `billing` starts with `C100` persisted. All checkpoints succeed,
and the Deferred interval becomes due at batch 3.

| Batch | Accepted position | Eager durable position | Deferred durable position |
| --- | --- | --- | --- |
| Initial | `C100` | `C100` | `C100` |
| Batch 1 | `C110` | `C110` | `C100` |
| Batch 2 | `C120` | `C120` | `C100` |
| Batch 3 | `C130` | `C130` | `C130` |

### 6.6 Feed Replay

During replay, the worker rereads previously delivered changes. The reason
for replay determines where the worker resumes.

| Reason | Resume position |
| --- | --- |
| Batch abandonment | The last accepted position. |
| [Recoverable checkpoint failure](#54-checkpointing) | The last durable checkpoint, when available. |
| Restart or reacquisition | The [read position for a new ownership period](#61-determining-the-read-position). |

For example, `billing` has persisted `C100` and accepted progress through
`C120` under Deferred checkpointing. If the handler fails on the next batch,
the worker resumes from `C120`. If the handler succeeds but the resulting
checkpoint at `C130` fails with a recoverable error, the worker replays
from `C100`, not `C120` or `C130`.

<a id="repeated-checkpoint-failure"></a>

Store retry limits apply per operation, not cumulatively across replays
or ownership periods. Each replay starts a new read. There is no total
redelivery limit, persisted failure state or guarantee of progress while
checkpoint writes keep failing. Never skip failed work or exclude the lease.

While waiting to replay after a checkpoint failure, the worker holds no
polling capacity and queues no read request. Shutdown or confirmed lease
ownership loss cancels pending replay.

**Open question:** How should the worker replay the first batch when it
started from `Now` and has no durable continuation? The restart rule does
not resolve this case. Resolving `Now` again could skip the batch.

---

## 7. Scheduling and Backpressure

A workload may span hundreds of feed ranges with different rates of change.
Some ranges may continuously produce changes while others remain idle. The
worker must provide each eligible range an opportunity to make progress
while bounding resource consumption, even when the application processes
changes slowly.

### 7.1 Polling Eligibility

A feed range is eligible for polling when:

- The worker holds lease ownership for the range.
- No previous read, batch or required checkpoint remains unresolved.
- The next read position is known.
- Any applicable polling delay or retry backoff has elapsed.
- Shutdown has not begun.

The worker may immediately poll again after successfully processing a
nonempty batch. The idle delay for an empty page starts at read completion,
not checkpoint completion. A zero delay permits immediate eligibility.

A feed range may have at most one outstanding read or unresolved batch at a
time.

### 7.2 Fairness

Every continuously eligible feed range must eventually receive an
opportunity to read changes as processing capacity becomes available.

The worker grants polling opportunities in the order they are requested.
A feed range requesting another opportunity cannot move ahead of ranges
already waiting.

For example, suppose three feed ranges, A, B and C, are eligible for
polling. If A continuously produces changes while B and C are waiting,
A must not receive another turn before B and C.

A feed range returning from an idle delay or retry backoff follows the
same rule.

**Fairness applies to polling opportunities, not throughput.** Different
feed ranges may process different numbers of changes depending on their
activity and processing duration.

### 7.3 Backpressure

The worker limits the combined number of outstanding change feed reads and
unresolved nonempty batches to a fixed capacity, independent of the number
of leases it owns.

| Activity | Consumes capacity? |
| --- | --- |
| Change feed read in progress, including retries within the driver call | Yes |
| Batch awaiting delivery | Yes |
| Application handler executing | Yes |
| Batch awaiting acknowledgement or a required checkpoint | Yes |
| Idle delay or CFP-level retry backoff between reads | No |
| Lease renewal | No |

A read that produces a nonempty batch continues to consume the same unit of
capacity until the batch is resolved. An empty or failed read returns
capacity immediately.

For example, with a capacity of eight, three outstanding reads and five
unresolved batches prevent further reads until capacity becomes available.

Lease ownership loss does not prematurely free capacity held by an executing
callback.

The capacity limit bounds the number of outstanding reads and batches, not
their individual sizes or total memory consumption.

Pending wakeups, retries and polls scale with owned leases. Repeated
triggers must not accumulate. Keep no per-lease history for unowned leases.
Discard scan-local data after the cycle and period-local state after
cleanup. Loss or shutdown cancels waiting requests and discards undelivered
batches immediately without advancing progress.

---

## 8. Topology Changes

<a id="8-partition-splits-and-physical-merges"></a>

The physical partition topology of a source container may change while a
workload is being processed. The worker must adapt to these changes without
application intervention, preserving coverage of the entire effective
partition key space and previously recorded processing progress.

A partition split may require replacing an existing lease with multiple
child leases. A partition merge allows existing logical leases to continue
processing against the merged physical partition.

### 8.1 Detecting Topology Changes

The change feed reader surfaces `410/1002`, `410/1007` and `410/1008` to
the processor rather than absorbing them as ordinary retries. The worker
refreshes routing information and clips the overlapping online partition
key ranges to the lease's feed range. Retry transient topology lookups
within a `30s` budget per lookup. Lease ownership checks apply at each step.

| Overlapping partition key ranges | Interpretation |
| --- | --- |
| None | The worker cannot establish the current topology. |
| One | The feed range has been remapped, potentially following a partition merge. |
| More than one | The feed range spans multiple physical partitions following a split. |

The worker must not infer a topology change from a stale, incomplete or failed
routing information lookup. It preserves existing leases and their
checkpoints until the topology can be established.

### 8.2 Partition Splits

<a id="652-split-and-merge-handling"></a>

Once the worker confirms that a lease's feed range spans multiple physical
partitions, it replaces the parent lease with child leases covering its
original feed range. The worker:

1. Stops accepting new progress for the parent lease. To proceed with the
   split, it first waits for outstanding parent mutations to complete.
2. Fixes the starting position for the child leases. **The split is
   admitted at this point**, after topology confirmation and before the
   first child write. A `410` response alone does not admit a split.
3. Creates only missing children, unowned, using the clipped ranges and
   [canonical lease IDs](#146-persisted-records). It validates existing
   children and preserves their checkpoints, even if they have advanced
   independently.
4. [Retires the parent](#57-retirement) only after verifying that it still
   owns the parent and that durable child leases cover the entire parent
   range without gaps or overlaps.

[Shutdown](#92-operations-in-progress-during-shutdown) cancels the wait
or interrupts an already admitted split. The worker preserves any children
already created.

**Child starting position.** Each missing child inherits the parent's
durable checkpoint, when available, scoped to that child's feed range.
The worker never passes pending Deferred progress to a child or checkpoints
the parent just to split. Once a replacement may exist, the worker leaves
the parent's checkpoint unchanged. Keep the selected checkpoint fixed for
the attempt, including its original `processed_at` or its absence. The
split needs no persisted journal, splitting marker or retirement fence.
Apart from renewal, its only writes are child creates and parent deletion.

Treat a replacement as possible once a child is found or its create is
in flight, confirmed or uncertain. During active recovery, if a create
reports `AlreadyExists` or an unknown outcome, read back and validate
the child. Never retry blindly or retire with unconfirmed coverage.
Report failures. If the create was not applied and the worker still owns
the parent, [resume through ordinary polling](#136-partitionprocessor--topologycoordinator).

For example, `billing` has persisted `C100` and accepted progress through
`C120` under Deferred checkpointing. Both new children start from `C100`.

```text
Parent ["", "80")  durable: C100, pending: C120
  ├── Child ["", "40")    starts at C100 scoped to ["", "40")
  └── Child ["40", "80")  starts at C100 scoped to ["40", "80")
```

Changes processed since `C100` may be delivered again.

### 8.3 Partition Merges

When physical partitions merge, the worker continues processing each
existing logical feed range against the merged physical partition. Each
lease retains its identity, feed range and checkpoint.

For example, suppose two physical partitions, P1 and P2, merge into P3.

| Lease | Feed range | Before merge | After merge | Checkpoint |
| --- | --- | --- | --- | --- |
| A | `["", "80")` | P1 | P3 | `C100` |
| B | `["80", "FF")` | P2 | P3 | `C250` |

Both leases continue independently. Each change feed read targets P3 but
remains restricted to the lease's original feed range.

The worker neither combines the existing checkpoints nor creates a new
lease covering the merged physical partition.

A remap alone changes neither ownership nor the checkpoint. If remaps
repeat without a successful page, wait `feed_poll_delay` before polling
again.

### 8.4 Interrupted Split Recovery

If shutdown interrupts a split before the parent delete is issued, the
parent remains for recovery even if all children were created. The same
recovery rules apply after a crash.

Suppose worker A is splitting the `billing` lease `-80` for `orders`.
It creates `-40` from the parent's durable checkpoint `C100`, then crashes
before creating `40-80`.

Before resuming recovery, the next worker must confirm ownership of `-80`
by [acquiring it or stealing it once eligible](#52-acquisition-and-stealing).
It reads from the parent's durable position. A topology signal triggers
recovery before delivery. The worker uses a complete, validated lease
listing to identify missing coverage.
A stale, failed or incomplete listing never proves that a child is absent.
A fresh routing map alone cannot prove absence either. Preserve existing
descendants. Do not create overlapping coverage under a different ID that
would reintroduce older progress.

The worker preserves `-40` and creates only `40-80` from the parent's
`C100`, following the [child starting position rule](#82-partition-splits).
The checkpoint on `-40` applies only to that range and may have advanced
independently, so the worker cannot copy it to `40-80`.

| Lease | Before recovery | After recovery |
| --- | --- | --- |
| Parent `-80` | `C100` | [Retired](#57-retirement) only after durable child leases cover the entire parent range |
| Child `-40` | `C100` | `C100` |
| Child `40-80` | Absent | `C100` |

Parent and child records can coexist. That does not authorize processing
the same changes through both. Another split or a merge before recovery
can hide missing descendants or allow overlapping processing. Detection
in these cases [remains open](#136-partitionprocessor--topologycoordinator).
A child create already sent before loss or a crash may still commit after
reacquisition, as can a [delayed parent delete](#137-topologycoordinator--leaseactor).

---

## 9. Shutdown and Recovery

<a id="9-shutdown-and-restart"></a>

Processing must be recoverable from persisted progress after an application
requests shutdown, the SDK dispatch loop or supervisor panics, or the
process crashes.

Only one run may be active at a time. Callers serialize `start()` and
`stop()`; overlapping lifecycle calls are unsupported. A failed start
cleans up acquired resources before returning an error and can be retried.
Stopping while processing is in flight is supported.

### 9.1 Graceful Shutdown

When the application calls `stop()` or an unexpected [dispatch panic](#156-cancellation-and-task-completion)
triggers shutdown, the worker:

1. Closes admission to new work, including discovery, lease acquisition,
   change feed reads, application callbacks and topology recovery.
2. Requests cancellation of processing, outstanding calls and scheduled waits.
3. Waits for all local worker-managed activities to terminate.

The worker does not drain undelivered batches, acknowledge unfinished
processing or start a new checkpoint. It does not read or write processing
leases to release them. Cleanup of the [initialization lock](#44-interrupted-initialization)
is separate.

A [supervisor loop panic](#supervisor-panic) also stops the whole run
and permits only local cleanup.

### 9.2 Operations in Progress During Shutdown

<a id="662-shutdown-and-restart"></a>

`stop()` waits for local termination, not for outstanding remote writes,
their timeouts or split completion. A write already sent may commit after
`stop()` returns. An unconfirmed outcome is **unknown**, not success,
rejection or proof of ownership loss. The worker must not blindly retry
the write, roll it back or issue another write to resolve it.

| Operation | Shutdown behavior |
| --- | --- |
| Initialization | Stop new work and retries. Preserve partial records. Attempt [lock cleanup](#44-interrupted-initialization) only if the lock is still held and no lock write is unresolved. |
| Reads, lookups, callbacks and waits | Request cancellation. Discard late pages and do not acknowledge unfinished work. |
| Acquisition or steal | Do not process, renew or release a lease whose claim is unconfirmed or confirmed only after admission closes. |
| Heartbeat or checkpoint | Do not retry or replay. Discard pending Deferred progress on exit. |
| Processing lease release | Cancel the outstanding call. Do not start a release read, replace or retry. |
| Partition split | Start no child creates, parent deletes, retries or renewals. Keep existing children. If no delete was issued, retain the parent for [recovery](#84-interrupted-split-recovery). |

### 9.3 Shutdown Outcomes

`stop()` succeeds when the processor confirms that all local worker-managed
activities have terminated. It returns an error only if it cannot confirm
that termination. Success does not guarantee that an issued checkpoint
committed or that a lease is available to another worker.

If dispatch or the supervisor has already initiated shutdown, `stop()`
waits for that same cleanup. The panic itself does not make `stop()` fail.

The worker reports failures and uncertain outcomes through diagnostics
and completes cleanup for unaffected leases. A failed or uncertain write
or cleanup attempt does not by itself make `stop()` fail. Shutdown cancels
[alert delivery](#102-processor-alerts), including a pending handler future.
It does not wait for customer work or require alerts to be queued or drained.

Changes not confirmed as durably checkpointed may be delivered again.
A lease that still names an owner delays takeover until it expires.

### 9.4 Restart and Crash Recovery

After a supervisor panic, the processor does not restart automatically.
Once local termination is confirmed, the application can call `start()`
on the same instance. A lease still naming that worker is not immediately
available merely because the name matches.

After a graceful shutdown, supervisor panic or crash, the restarting worker
follows ordinary [discovery](#51-discovery) and [acquisition](#52-acquisition-and-stealing)
rules. Once it confirms ownership, it determines each lease's
[read position](#61-determining-the-read-position). No separate recovery
protocol is required.

| | Graceful shutdown | Unexpected termination |
| --- | --- | --- |
| Deferred progress held only in memory | Discarded on exit | Lost on termination |
| Lease release | No shutdown release | No shutdown release |
| Subsequent acquisition | Steal after expiration if still owned | Steal after expiration if still owned |

For example, `billing` has persisted `C100` and has `C120` pending under
Deferred checkpointing. The worker stops gracefully before issuing the
next checkpoint. After expiration, either the restarting worker or a
different worker can steal the lease. The confirmed owner resumes from
`C100`. Changes through `C120` may repeat.

---

## 10. Monitoring and Diagnostics

<a id="10-diagnostics-and-stuck-worker-observability"></a>

Applications need to determine whether a workload is making progress, how
far processing is behind, and why processing may have slowed or stopped.

The Change Feed Processor provides workload monitoring, optional processor
alerts and operation diagnostics. Observing processing must not
interfere with lease maintenance or change delivery.

### 10.1 Workload Monitoring

An application can inspect a workload's persisted state and estimate its
processing lag without starting a worker.

The monitor provides the total estimated lag for the workload and the
following information for each lease:

| Information | Description |
| --- | --- |
| Lease identifier | Identifies the lease being monitored. |
| Owner | Worker name recorded on the lease, if any. |
| Last heartbeat | Time of the last persisted heartbeat. |
| Last processed time | Processing timestamp associated with the durable checkpoint, if available. |
| Checkpoint presence | Whether a durable continuation exists. |
| Estimated lag | Estimated number of changes remaining to be processed. |

The recorded owner and last heartbeat do not prove that the worker is
still running.

Lag estimation uses persisted progress only. Changes successfully processed
but not yet checkpointed may therefore contribute to the estimated lag.

**Read-only monitoring.** Bind the monitor to the database and container
already resolved by the client, without I/O at construction. Do not
retarget it after container recreation. Each estimate validates the store
and reads `.info`. A confirmed absent marker means an uninitialized
workload: return zero total lag and no entries. Otherwise validate the
marker, list the workload's leases and log a warning on gaps or overlaps.
Never acquire leases, modify records or run split recovery.

**Lag estimation.** Probe from each durable continuation with bounded
concurrency and an overall timeout. Read at most one item per lease. Sum
the per-lease estimates using saturating `u64` addition.

| Lease or probe result | Estimated changes remaining |
| --- | --- |
| No checkpoint | Return `1` without probing. This sentinel is not evidence of a stall. |
| `304 Not Modified` | Return `0`. |
| Empty `200 OK` | Advance only the probe cursor and poll again. Stop at `304`, the first item or a small page limit. Return `1` at the limit, never zero just because the page was empty. |
| Nonempty `200 OK` | Use the first item's LSN and the latest global LSN as described below. |
| `410/1002`, `410/1007` or `410/1008` | Force a refresh of overlapping ranges and retry once. Return `1` if the topology signal persists. |

Parse `x-ms-session-token` with the driver's `SessionTokenSegment` parser.
Use the V1 or V2 `global_lsn` (GLSN), not a region's local LSN (LLSN) or
a 32-bit value. Read the first item's `_lsn` in Latest Version mode or
`metadata.lsn` or `current._lsn` in All Versions and Deletes mode. Estimate
`latest_glsn.saturating_sub(first_item_glsn - 1).max(1)` using `u64`.
The minimum accounts for the item observed even if the LSNs disagree.
Nonzero lag and an old `processed_at` can suggest slow progress, but
neither identifies the cause. A fresh heartbeat alone does not rule it out.
The exact empty-page limit, probe concurrency and overall timeout remain
unspecified.

### 10.2 Processor Alerts

<a id="102-lifecycle-notifications"></a>

An application can observe a failed lease operation, a confirmed release
or a risk of skipping changes without taking part in processing. Register
one optional asynchronous handler on `ChangeFeedProcessorBuilder<T>`:

```rust
pub fn with_alert_handler<F, Fut>(self, handler: F) -> Self
where
    F: Fn(ChangeFeedProcessorAlert) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static;
```

The handler receives an owned `ChangeFeedProcessorAlert` with private
strings and redacted `SafeDebug` output. The SDK constructs it. The public
surface consists of borrowed getters, not constructors, serialization
traits or separate identity, event or details types.

| Getter | Return type | Meaning |
| --- | --- | --- |
| `account_id()` | `&str` | Resolved account ID of the monitored source |
| `database_name()` | `Option<&str>` | Source database name, or `None` if unavailable |
| `container_name()` | `&str` | Monitored source container name |
| `workload_name()` | `&str` | Configured workload |
| `worker_name()` | `&str` | Worker that observed the event |
| `lease_token()` | `&str` | Logical processing lease ID |
| `details()` | `&str` | Opaque diagnostic JSON, with no stable schema or version |

Use names already available to the worker. Never substitute a resource ID
for a name, use the lease container's identity or do extra I/O for an alert.

| Event | Trigger |
| --- | --- |
| `lease_renewal_failed` | A logical [processing lease renewal](#53-heartbeating) fails. |
| `lease_checkpoint_failed` | A required [checkpoint](#54-checkpointing) fails, including a failure that leads to replay. |
| `lease_released` | The store confirms the conditional [release](#55-release) that cleared `owner`. |
| `potential_processing_skip` | The worker observes one of the three risks of resolving `Now` again described below. |

For both checkpoint policies, report a failure once per logical operation
after applicable retries, not per attempt. Include non-retryable failures,
exhausted conflicts, failed revalidation and unknown outcomes. Confirmed
ownership loss, shutdown cancellation and bootstrap lock renewal are not
failure alerts. Acquisition, loss, split retirement, an unconfirmed release
and local termination are not confirmed releases. General processing and
handler errors go to diagnostics, not a generic alert.

With `Now`, report a potential skip only when the worker observes:

- Abandonment of the first nonempty page without a retained replay position.
- Replay after a failed first checkpoint without a durable position.
- A split that needs to create missing child coverage without a durable
  parent position to inherit. Associate the risk with the parent lease.

An ordinary first start, a usable replay position, existing child coverage,
an LSN gap or a handler error alone is not evidence of this risk. Do not
infer it from a possible earlier crash. An alert does not prove changes
were skipped, change the read position or resolve the [open replay
question](#66-feed-replay).

Details include the event and the UTC time it occurred, not the delivery
time. For failures, include an error kind, `statusCode`, `subStatusCode`
and `activityId` when available. For skip risks include a reason and
`startFrom` set to `now`. A confirmed release needs no reason. Omit
unavailable values, duplicate identity, raw error messages, document
contents, credentials, partition key values, OCC tokens and continuation
or session tokens.

Delivery is best effort. Only a run with a handler uses a queue. It holds
64 pending alerts in first-in, first-out order. Producers never await the
handler. On overflow discard the oldest pending alert and count the drop.
One consumer invokes the handler serially, independently of batch dispatch
and renewal. Isolate unwinding panics both when invoking the handler and
when polling its future. Log the failure safely and continue without
retrying or generating another alert. No timers or thresholds govern
delivery. [Shutdown](#93-shutdown-outcomes) can discard alerts, including
release alerts. No callback or queued alert carries into a subsequent run.

### 10.3 Diagnostics

The processor provides diagnostics for operations against the lease store
and the monitored container.

| Operation | Diagnostic information |
| --- | --- |
| Lease operations | Lease identifier, operation performed, duration, outcome and failure details. |
| Change feed reads | Feed range, duration, response status, number of changes returned and failure details. |

For Cosmos DB operations, diagnostics additionally include request charge,
activity ID, contacted regions and retry information when available.
Use each Cosmos DB client's `DiagnosticsHandler` for its own requests.
Correlate failures with the workload, worker run and, when known, lease,
ownership period and operation. Preserve the cause chain and request ID
without retaining an in-memory event history. Diagnostic consumers must
not block processing or change retry decisions.

Diagnostics must not contain document contents, credentials, partition key
values or raw continuation and session tokens.

---

## 11. Domain Model

The processor maintains state at three different lifetimes: the workload,
a worker run and a period of lease ownership. Some state must survive
worker restarts, while other state exists only during processing.

### 11.1 Workload Identity

The processor identifies a workload using the following immutable
information:

```rust
struct WorkloadIdentity {
    workload_name: String,
    account_id: String,
    feed_database_rid: String,
    feed_container_rid: String,
}
```

For example, `billing` and `inventory` processing the same `orders`
container share the source account, database and container identifiers
but have different workload names.

The processor derives `workload_key` from `WorkloadIdentity`. It uses this
key to scope the workload's initialization marker, bootstrap lock and
processing leases in the lease store.

The [workload key](#146-persisted-records) is not an independent source
of identity.

### 11.2 Lease

A lease records ownership and durable progress for one logical feed range.

```rust
struct Lease {
    id: LeaseId,
    feed_range: FeedRange,
    owner: Option<WorkerName>,
    last_heartbeat_at: Option<OffsetDateTime>,
    checkpoint: Option<DurableCheckpoint>,
}
```

`id` identifies the lease record within the workload. `feed_range` defines
which changes the lease covers. `checkpoint` holds the last confirmed
durable checkpoint, if any.

`owner` is `None` for an unowned lease. An owned lease must record both
the worker name and a persisted heartbeat (`last_heartbeat_at`). A matching
name alone does not establish local lease ownership. The worker must
confirm an [acquisition or steal](#52-acquisition-and-stealing).

At the persistence boundary, the processor validates a `LeaseDocument` to
obtain the logical `Lease`. The store supplies an opaque OCC token alongside
the document, not as a field of `Lease`. For a conditional mutation, the
storage system checks the observed version and applies the change atomically
only if the version still matches. The CFP does not emulate OCC.

### 11.3 Lease Ownership

`OwnedLease` wraps one logical `Lease` for one continuous period of local
lease ownership. Only a confirmed [acquisition or steal](#52-acquisition-and-stealing)
establishes that period.

```rust
struct OwnedLease {
    lease: Lease,
}
```

For each lease admitted for processing, `LeaseActor` holds the `OwnedLease`
and tracks `next_renewal_at: Instant` separately. It measures the first
renewal interval from the start of the successful claim, not from actor
startup. Each confirmed renewal or checkpoint updates the wrapped lease
and resets the interval from the start of the successful write. This
monotonic scheduling time is neither persisted nor a lease expiration
deadline.

The wrapper's lifetime ends with the ownership period. Even if the same
worker reacquires the lease, it starts a new period. Late local completions
from the previous period cannot update the new wrapper.

### 11.4 Processing Progress

The next read position, the latest progress the worker has accepted and
the progress confirmed in the lease store can differ. These are three
concepts, not three copies of a checkpoint.

```rust
struct Checkpoint {
    continuation_token: String,
    processed_at: Option<OffsetDateTime>,
}

struct DurableCheckpoint(Checkpoint);
```

`continuation_token` is the change feed continuation. The optional
`processed_at` timestamp is for diagnostics only. A `DurableCheckpoint`
requires either a validated read of that checkpoint from the persisted
lease or confirmation that the store wrote it for that lease. There is no
unconditional conversion from `Checkpoint` to `DurableCheckpoint`.

A valid continuation alone establishes the checkpoint position. A timestamp
alone does not. For a successfully handled nonempty batch, capture UTC at
callback completion, not delivery. For an advancing empty page, capture UTC
when accepting the new position. Preserve the pairing on persistence and
split inheritance. Never synthesize a missing timestamp or refresh it on
an unchanged page, failed attempt, acquisition, renewal or release.

`PartitionProcessor` maintains the [next read position](#61-determining-the-read-position),
which may initially be the configured start. It also keeps the latest
accepted progress pending under [Deferred checkpointing](#65-checkpoint-policies)
until it is persisted or discarded. `LeaseActor` tracks confirmed durable
progress in the `Lease` wrapped by `OwnedLease`.

For example, `billing` has persisted `C100` and accepted `C120` under
Deferred checkpointing. The next read normally starts at `C120`. If the
flush fails recoverably, [feed replay](#66-feed-replay) starts at `C100`,
not `C120`.

### 11.5 Batch

A `ReadyBatch` represents one nonempty page produced by `PartitionProcessor`.
The host SDK owns the batch from delivery until resolution.

```rust
struct ReadyBatch {
    lease_id: LeaseId,
    items: Vec<Bytes>,
    diagnostics: Arc<DiagnosticsContext>,
    ack_handle: BatchAckHandle,
}
```

In this domain model, `lease_id` denotes the same identifier exposed by
public `lease_token` fields and accessors. It neither renames them nor
stores a second identifier.

The host consumes `ack_handle` once to [acknowledge or abandon](#64-acknowledgement-and-abandonment)
the entire batch. Dropping an unresolved handle abandons the batch. The
handle ties the outcome to the lease ownership period that produced the
batch, so a late acknowledgement cannot advance progress in a later period.

The batch retains its [polling capacity](#73-backpressure) until resolution,
including any required checkpoint. Losing lease ownership does not free
capacity while the callback is running.

### 11.6 State Ownership and Lifetime

<a id="shared-ownership-diagram"></a>

The supervisor tracks lease actors without copying their lease state.
Each `PartitionProcessor` requests lease mutations through its `LeaseActor`
rather than writing to the lease store directly.

```text
Worker run
├── Supervisor: discovery schedule, actor registry, shared polling capacity
└── LeaseActor (one per admitted lease ownership period)
    ├── OwnedLease → Lease → optional DurableCheckpoint
    ├── Renewal schedule and lease ownership signal
    └── PartitionProcessor
        └── Read position, optional pending Checkpoint, polling schedule

Host SDK
└── Delivered ReadyBatch → BatchAckHandle
```

| Lifetime | How long the state lasts |
| --- | --- |
| Durable workload records | Across worker restarts. |
| Worker run | From startup until the worker terminates. |
| Lease ownership period | From a confirmed acquisition or steal until that period ends. Reacquisition starts a new period. |
| Delivered batch | From delivery until resolution. |

**A delivered batch can outlive its lease ownership period.** It retains
its polling capacity until resolved, but a late acknowledgement cannot
affect a subsequent period.

---

## 12. Component Responsibilities

The Change Feed Processor separates change feed coordination from
application execution. The driver manages lease ownership, reads changes
and persists progress. The host SDK delivers changes to the application
and reports processing outcomes to the driver.

### 12.1 Driver and Host SDK

| Driver | Host SDK |
| --- | --- |
| Initialize the workload. | Expose the public processor API. |
| Discover, acquire, steal and maintain leases. | Deserialize changes into application types. |
| Schedule change feed reads and enforce backpressure. | Invoke application handlers and isolate panics. |
| Apply checkpoint policies and persist progress. | Acknowledge or abandon delivered batches. |
| Handle partition splits and merges. | Invoke the optional alert handler independently of batch dispatch. |
| Collect lease and change feed diagnostics. | Expose diagnostics to the application. |

The host SDK pulls nonempty batches from the driver. The driver does not
invoke application callbacks directly.

The host SDK reports whether a batch was processed successfully. The
driver determines whether and when to persist the resulting progress.

### 12.2 Bootstrap

Bootstrap prepares a workload for processing. It runs once per worker
start, before the supervisor begins lease discovery.

Bootstrap is responsible for:

- Validating the lease store and resolving or reusing the workload identity.
- Determining whether the workload requires initialization or verification.
- Acquiring, renewing and releasing the bootstrap lock when required.
- Establishing or verifying lease coverage according to the initialization
  rules in [§4](#4-workload-initialization).
- Publishing the initialization marker after confirming complete coverage
  for a new workload.

On success, bootstrap provides the supervisor with the resolved workload
identity, not a collection of leases. The supervisor independently
discovers leases from the lease store.

If initialization fails, processing does not begin.

Bootstrap does not establish processing lease ownership, read changes or
recover partition splits.

### 12.3 Supervisor

The supervisor coordinates lease discovery and manages the lifetime of
lease actors. Each worker run has one supervisor.

The supervisor is responsible for:

- Scheduling and performing lease discovery.
- Determining which leases are eligible for acquisition or stealing.
- Attempting conditional acquisition or stealing.
- Starting a `LeaseActor` for each confirmed lease ownership period
  admitted for processing.
- Managing shared polling capacity.
- Observing actor completion and handling termination outcomes.
- Coordinating actor shutdown and awaiting completion.

The supervisor tracks each active lease actor by lease ID. It does not
start another actor for the same lease until the preceding actor has
terminated and its completion has been observed.

Once the supervisor hands an `OwnedLease` to a `LeaseActor`, it retains
neither a copy of the lease state nor responsibility for subsequent lease
mutations. It keeps no `LeaseHandle`. Its cancellation signal is independent
of the actor's request channel.

### 12.4 LeaseActor

A `LeaseActor` manages a single lease for one continuous period of
confirmed local lease ownership.

The `LeaseActor` is responsible for:

- Maintaining the `OwnedLease` and publishing lease ownership status.
- Scheduling and performing lease renewal.
- Starting and managing the lifetime of its `PartitionProcessor`.
- Persisting checkpoints requested by the `PartitionProcessor`.
- Detecting and responding to lease ownership loss.
- Retiring the parent lease once durable child leases cover its entire
  range and lease ownership is confirmed.
- Releasing the lease when eligible without changing its stored checkpoint.

The `LeaseActor` serializes all mutations of its lease. At most one lease
mutation may be in progress at a time.

Lease renewal proceeds independently of change feed reads and application
handler execution.

The `LeaseActor` does not read the change feed, invoke application handlers
or determine when a checkpoint is due.

### 12.5 PartitionProcessor

A `PartitionProcessor` processes changes for one logical feed range during
a single period of lease ownership.

The `PartitionProcessor` is responsible for:

- Determining and maintaining the next read position.
- Scheduling change feed reads subject to polling eligibility and shared
  capacity.
- Delivering nonempty batches to the host SDK.
- Handling batch acknowledgement and abandonment.
- Maintaining accepted progress and pending Deferred checkpoints.
- Applying the checkpoint policy and requesting persistence from the
  `LeaseActor`.
- Handling feed replay and polling delays.
- Detecting topology changes and initiating topology recovery.

The `PartitionProcessor` waits for the outcome of any required checkpoint
before reading ahead.

It does not mutate the lease store directly, maintain lease ownership or
invoke application handlers.

### 12.6 TopologyCoordinator

The `TopologyCoordinator` handles changes to the physical partition
topology of a monitored container. The `PartitionProcessor` invokes it
directly when a change feed read indicates a topology change.

The `TopologyCoordinator` is responsible for:

- Resolving the current physical partition ranges.
- Distinguishing partition splits from merges.
- Determining the required child lease coverage.
- Obtaining the parent's durable checkpoint, when available, from the
  `LeaseActor`.
- Creating missing child leases according to [§8.2](#82-partition-splits)
  and preserving existing ones.
- Requesting parent retirement from the `LeaseActor` after confirming
  complete durable coverage.

The `TopologyCoordinator` returns the recovery outcome to the
`PartitionProcessor`, which determines whether to resume processing,
retry after a delay or terminate processing for this lease. The
`TopologyCoordinator` does not run a separate task or retry loop.

During normal processing, the `LeaseActor` maintains parent lease ownership
independently of topology recovery.

---

## 13. Component Contracts and Interactions

The following contracts describe how components exchange information,
coordinate their activities and handle the outcome of each interaction.

### 13.1 Bootstrap → Supervisor

The driver runtime completes bootstrap before starting the supervisor.
The proposed internal contract for `Bootstrapper::bootstrap` is:

```rust
async fn bootstrap(
    &self,
    config: &BootstrapConfig,
    cancellation: &CancellationSignal,
) -> Result<BootstrappedWorkload>;

struct BootstrappedWorkload {
    workload_identity: WorkloadIdentity,
    container: ContainerReference,
}
```

If bootstrap succeeds and startup is still active, the driver runtime
hands off the two fields of `BootstrappedWorkload`:

```text
Driver runtime
├── WorkloadIdentity   → Supervisor
└── ContainerReference → LeaseActorFactory
```

The supervisor derives `workload_key` from `WorkloadIdentity`. Bootstrap
does not return a separate key, processing leases, OCC tokens or bootstrap
lock state.

| Outcome | Driver runtime behavior |
| --- | --- |
| Bootstrap succeeds and startup is still active | Start the supervisor with lease discovery immediately due. |
| Initialization fails | Report the initialization error. Do not start the supervisor. |
| Startup is cancelled, even after bootstrap succeeds but before handoff | Attempt only [safe bootstrap cleanup](#92-operations-in-progress-during-shutdown). Do not start the supervisor. |

The runtime reports cancellation separately from operational failures.
Neither outcome determines whether `stop()` succeeds. That depends on
[confirmed termination](#93-shutdown-outcomes).

### 13.2 Supervisor → LeaseActor

Each worker run has one `LeaseActorFactory`. After a confirmed acquisition
or steal, the supervisor moves the `OwnedLease` into `LeaseActorFactory::start`
only if admission is still open.

The proposed internal contract is:

```rust
fn start(&self, lease: OwnedLease, claim_started_at: Instant) -> LeaseActorHandle;

struct LeaseActorHandle {
    cancellation: CancellationSource,
    completion: LeaseActorCompletion,
}

type LeaseActorCompletion = BoxFuture<'static, (LeaseId, Result<LeaseExit>)>;

enum LeaseExit {
    Ended(Result<()>),
    LeaseRetired,
}
```

`claim_started_at` is the monotonic start of the successful claim write
attempt. The actor measures its first renewal interval from that instant,
not from confirmation or actor startup.

<a id="completion-guarantees"></a>

The supervisor tracks the handle by lease ID without copying the actor's
lease state. Requesting cancellation does not confirm termination. The
supervisor processes each completion once through the same path during
normal processing and shutdown. Same-period replay is not an actor exit.

| Completion result | Supervisor action |
| --- | --- |
| `Ok(LeaseExit::Ended(Ok(())))` | Treat as ordinary completion. |
| `Ok(LeaseExit::Ended(Err(error)))` | Report the operational failure. |
| `Ok(LeaseExit::LeaseRetired)` | Schedule immediate discovery after confirmed retirement unless stopping. A merge or remap alone does not retire a lease. |
| `Err(error)` | Report abnormal actor termination and confirm that the associated processing has terminated before removing the handle. |

The supervisor keeps the lease ID registered until it observes termination
and cleanup. Only then may it start another actor for that lease. An
operational failure alone does not make `stop()` fail. The
[shutdown outcome](#93-shutdown-outcomes) depends on confirmed termination.

### 13.3 LeaseActor → PartitionProcessor

For each lease ownership period admitted for processing, the `LeaseActor`
publishes lease ownership before starting one `PartitionProcessor`. The
processor receives the lease ID, feed range and dependencies at construction.
It receives neither the `OwnedLease` nor direct access to the lease store.

The proposed internal contract for `PartitionProcessor::run` is:

```rust
async fn run(
    self,
    lease: LeaseHandle,
    initial_checkpoint: Option<DurableCheckpoint>,
    cancellation: CancellationSignal,
) -> Result<()>;
```

The actor observes the processor's `Result<()>` directly at task completion.
`Ok(())` indicates ordinary completion. A returned `Err(error)` reports an
operational failure through the [actor's completion result](#132-supervisor--leaseactor).
The processor discards pending Deferred progress on exit. A task panic or
abort produces no return value and requires [abnormal termination cleanup](#156-cancellation-and-task-completion).

### 13.4 PartitionProcessor → LeaseActor

The `PartitionProcessor` uses a `LeaseHandle` to check local lease
ownership and request checkpoints. The proposed internal contract is:

```rust
fn is_owned(&self) -> bool;
async fn checkpoint(&self, checkpoint: Checkpoint) -> CheckpointOutcome;

enum CheckpointOutcome {
    Persisted,
    Replay {
        checkpoint: Option<DurableCheckpoint>,
        retry_after: Option<Duration>,
    },
    LeaseOwnershipLost,
    Failed,
    Stopped,
}
```

Before each read and batch delivery, the `PartitionProcessor` checks
`is_owned()`. This signal applies only to the current ownership period.
It does not replace the actor's fresh verification of ownership before
writing a checkpoint.

The `LeaseActor` classifies checkpoint failures according to
[§5.4](#54-checkpointing). It retains and reports the underlying cause
for diagnostics and returns only the outcome the processor needs to act on.
`Failed` carries no provider error, reason or status. The processor need
not interpret or relay the cause.

| Outcome | Processor action |
| --- | --- |
| `Persisted` | Continue processing. The checkpoint is confirmed durable. |
| `Replay` | Discard pending progress and [replay the feed](#66-feed-replay) from the supplied durable checkpoint when available. Apply the retry hint under the [normal scheduling rules](#7-scheduling-and-backpressure). |
| `LeaseOwnershipLost` | End processing without pending progress. No further lease mutations are allowed. |
| `Failed` | End processing for this period without pending progress. Failure does not establish ownership loss. If eligible, the actor attempts a conditional release that preserves the stored checkpoint. |
| `Stopped` | Follow the [shutdown rules](#92-operations-in-progress-during-shutdown). |

How to replay the first batch from `Now` without a durable checkpoint
remains open.

### 13.5 PartitionProcessor ↔ Host SDK

The host SDK pulls each nonempty [`ReadyBatch`](#115-batch) from the
driver runtime and deserializes the changes. If deserialization succeeds,
it invokes the application handler. The host SDK reports the batch outcome
to the `PartitionProcessor`. How the handle transports the outcome within
that ownership period remains open.

While the runtime is running, the proposed `DriverProcessorRuntime::next_batch`
waits for the next batch. It returns `None` if the runtime is not running
or stops while the host SDK waits.

```rust
async fn next_batch(&self) -> Option<ReadyBatch>;
```

Both proposed `BatchAckHandle` methods consume the handle, resolving the
entire batch once:

```rust
async fn ack(self);
fn abandon(self);
```

| Host SDK action | Effect |
| --- | --- |
| Call `ack()` | Apply the [checkpoint policy](#65-checkpoint-policies) and await any required checkpoint outcome, not subsequent replay or recovery. Returning from `ack()` does not guarantee durability. |
| Call `abandon()` | Preserve the previous accepted position and schedule [replay](#66-feed-replay) while eligible. |
| Drop an unresolved handle | Treat the batch as abandoned. |

The outcome applies only to the lease ownership period that produced the
batch. The host SDK reports deserialization failures, application errors
and panics through safe diagnostics. The
`PartitionProcessor` does not need the reason for abandonment.

### 13.6 PartitionProcessor → TopologyCoordinator

When a read signals a topology change, the `PartitionProcessor` returns
polling capacity and calls `TopologyCoordinator::recover` once.
`ChangeFeedSource` remains read-only. The proposed internal contract is:

```rust
async fn recover(
    &self,
    lease: &LeaseHandle,
    feed_range: &FeedRange,
    cancellation: &CancellationSignal,
) -> Result<()>;
```

A `410` can indicate that a physical partition is gone. It does not prove
that the lease has been retired or that a split occurred. The coordinator
[checks the current topology](#81-detecting-topology-changes). After a
remap, ordinary reads resume when [eligible](#71-polling-eligibility).

For example, the parent `-80` still spans two physical partitions:

1. A read reports `410/1002` (`PartitionKeyRangeGone`). Cached routing
   information can surface this signal locally.
2. The coordinator confirms a split and creates `-40`. Creating `40-80`
   fails recoverably. After `feed_poll_delay`, the `PartitionProcessor`
   polls the retained parent again through the ordinary polling schedule.
3. If that read signals another topology change, the processor calls
   `recover` again. If the split still applies, the coordinator checks a
   complete, validated listing of persisted leases, preserves `-40` and
   creates only `40-80` under the [split rules](#82-partition-splits).
4. If shutdown has not begun and durable coverage is complete, the
   coordinator requests [parent retirement](#57-retirement) from the
   `LeaseActor`.

During normal processing, ownership checks, split admission and
[per-operation retries](#162-lease-store-operation-timeouts-and-retries) still apply. There is
no separate recovery loop, retry policy for the overall attempt or
in-memory inventory of children. [Shutdown](#92-operations-in-progress-during-shutdown)
cancels recovery, including an admitted split. The processor must not poll
the parent again after confirmed retirement, confirmed ownership loss,
shutdown or an uncertain parent deletion.

**Open question:** If the partitions merge after only some children have
been created, another `410` is not guaranteed. How should the worker
detect the incomplete split in that case? Once a replacement may exist,
the worker must not advance the parent's progress.

### 13.7 TopologyCoordinator → LeaseActor

The `TopologyCoordinator` uses the `LeaseHandle` for the current ownership
period to request split admission and parent retirement. The proposed
internal contract is:

```rust
async fn begin_split(&self) -> Result<Option<DurableCheckpoint>>;
async fn retire(&self) -> Result<()>;
```

**Split admission.** After confirming that multiple physical partition
ranges overlap the parent feed range, the coordinator calls `begin_split()`.
This requests admission, not just a checkpoint read. Before admitting the
split, the `LeaseActor` waits for outstanding parent mutations to settle,
then verifies that the ownership period is active and admission is still
open. Shutdown cancels this wait and closes admission.

The actor [admits the split](#82-partition-splits) by fixing the child
starting position. It returns the parent's durable checkpoint, if available.
`Ok(None)` means the split was admitted but the parent has no durable
checkpoint. The actor neither passes on pending Deferred progress nor
checkpoints the parent just to split. Admission does not override
[cancellation during shutdown](#92-operations-in-progress-during-shutdown).

**Parent retirement.** After confirming complete, durable child coverage,
the coordinator calls `retire()` if admission is still open. The actor
verifies parent lease ownership and follows the [retirement rules](#57-retirement).
A queued request does not authorize a delete after shutdown begins. The
actor ends the period without release and returns `LeaseExit::LeaseRetired`
only if the store confirms removal or that the parent was already absent.
An uncertain delete is not retirement. The actor stops processing the
parent without releasing it or blindly retrying the delete.

**Open question:** A parent delete already sent is unconditional. It may
commit after `stop()` returns, even after another worker has acquired the
parent. How should recovery handle that late deletion?

---

## 14. Lease Store Contract

The Change Feed Processor requires durable storage for workload
initialization, lease coordination and processing progress.

The driver accesses storage through the `ChangeFeedLeaseStore` trait.
Applications may use the built-in Cosmos DB provider or supply a custom
implementation satisfying the same contract.

### 14.1 Responsibilities

The lease store persists records without interpreting their
application-specific contents.

| Change Feed Processor | Lease store provider |
| --- | --- |
| Define record identities and payload schemas. | Map record identities to physical storage. |
| Serialize, deserialize and validate records. | Persist and retrieve opaque payloads. |
| Determine when a mutation is required. | Execute storage operations atomically where required. |
| Verify lease ownership and supply the expected OCC token. | Enforce OCC through the backing storage system. |
| Interpret operation outcomes and determine recovery behavior. | Report operation outcomes and classify storage failures. |

The lease store provider does not interpret lease ownership, expiration,
checkpoint policies or partition topology.

The CFP determines what to persist. The storage system enforces whether
a conditional mutation may proceed.

### 14.2 Storage Guarantees

The pair `(workload_key, id)` uniquely identifies a record. Operations on
one workload must not read or modify another workload's records, even
when both use the same `id`.

The backing storage system must enforce each mutation atomically for
one record:

| Operation | Storage guarantee |
| --- | --- |
| Create | Create the record only if it does not exist. |
| Replace | Replace the record only if its current OCC token matches the supplied token. |
| Conditional delete | Delete the record only if its current OCC token matches the supplied token. |
| Unconditional delete | Delete by workload-scoped ID without checking an OCC token. |

A client-side comparison followed by an unconditional mutation does not
satisfy a conditional operation. The provider must not substitute a newer
token for the one the CFP supplied.

Every creation or replacement produces a new opaque OCC token, even when
the payload is unchanged. The store must never reuse a token for the same
`(workload_key, id)`, even after deletion and recreation. At most one
conditional mutation can change a record against a given version. The CFP
compares tokens for equality only and assumes no ordering.

**Open question:** What minimum read consistency must the lease store provide?

### 14.3 Lease Store Interface

<a id="41-pluggable-lease-store-contract"></a>

The driver accepts a trait object. The host SDK adapts its own equivalent
store contract to the driver without sharing public model types. Preserve
conditions, outcomes and error classification across the adapter.

Every call receives a non-exhaustive `LeaseStoreContext` with the remaining
time and a cooperative cancellation signal. Never persist it. Bootstrap and
monitoring call `validate` before accessing records, including for custom
stores. Only `validate` has a default implementation.

The proposed interface passes a `LeaseStoreRecordKey` by value for
operations on one record. The key borrows both strings from the caller.
`list` takes only the workload key to identify the records to enumerate.
`StoreResult<T>` is shorthand for `Result<T, LeaseStoreError>` here.

```rust
type StoreResult<T> = Result<T, LeaseStoreError>;

#[derive(Clone, Copy)]
pub struct LeaseStoreRecordKey<'a> {
    pub workload_key: &'a str,
    pub id: &'a str,
}

#[async_trait]
pub trait ChangeFeedLeaseStore: Send + Sync + 'static {
    async fn validate(&self, _ctx: &LeaseStoreContext) -> StoreResult<()> {
        Ok(())
    }

    async fn read(
        &self,
        ctx: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
    ) -> StoreResult<Option<LeaseStoreRecord>>;

    async fn list(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        continuation: Option<&str>,
        limit: Option<u32>,
    ) -> StoreResult<LeaseStoreListPage>;

    async fn create(
        &self,
        ctx: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
        payload: &[u8],
    ) -> StoreResult<CreateOutcome>;

    async fn replace(
        &self,
        ctx: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
        expected_concurrency_token: &str,
        payload: &[u8],
    ) -> StoreResult<ReplaceOutcome>;

    async fn delete(
        &self,
        ctx: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
        condition: DeleteCondition<'_>,
    ) -> StoreResult<()>;
}

pub enum DeleteCondition<'a> {
    IfMatch(&'a str),
    Unconditional,
}

pub struct LeaseStoreRecord {
    pub id: String,
    pub concurrency_token: String,
    pub payload: Vec<u8>,
}

pub struct LeaseStoreListPage {
    pub records: Vec<LeaseStoreRecord>,
    pub continuation: Option<String>,
}
```

Returned records own their IDs, OCC tokens and opaque payloads. A list
page owns its records and optional `continuation` cursor. The cursor
selects the next page of records; only `None` ends the listing. `limit`
is an upper bound, not a minimum page size. The cursor is neither a
record's OCC token nor a lease's change feed continuation.

The CFP uses `IfMatch` with the latest confirmed lock token for
[bootstrap lock cleanup](#44-interrupted-initialization). It uses
`Unconditional` only for [split-parent retirement](#57-retirement)
after verifying ownership and complete durable child coverage.

### 14.4 Operation Outcomes

The lease store reports each operation's outcome. The CFP interprets that
outcome and decides how to proceed.

**Read and list.** A point read returns `Ok(Some(record))` when the record
exists and `Ok(None)` only for confirmed absence. A listing returns a page
of records and an optional cursor. Even an empty page may have a cursor
for the next page.

**Create and replace.** The `Ok` value distinguishes a completed mutation
from a confirmed rejection.

```rust
pub enum CreateOutcome {
    Created(String),
    AlreadyExists,
}

pub enum ReplaceOutcome {
    Replaced(String),
    ConcurrencyMismatch,
    NotFound,
}
```

| Outcome | Meaning |
| --- | --- |
| `Created(token)` | The store created the record and returned its new OCC token. |
| `AlreadyExists` | The record already existed. The store left it unchanged. |
| `Replaced(token)` | The store replaced the record and returned its new OCC token. |
| `ConcurrencyMismatch` | The supplied OCC token did not match. The store left the record unchanged. |
| `NotFound` | The record was absent. The store wrote nothing. |

**Delete.** For either delete condition, `Ok(())` means the store removed
the record or confirmed it was already absent. An `IfMatch` token mismatch
returns a non-transient `LeaseStoreError` confirming that no write occurred.
Neither the CFP nor the provider may fall back to `Unconditional`.

**Failures.** The store reports failures through `LeaseStoreError`. An
unknown mutation outcome is neither success nor a confirmed rejection.

### 14.5 Error Classification

A transient failure does not tell the CFP whether a write took effect.
For example, a network timeout after sending a request may be temporary,
but the store may already have committed the write.

```rust
pub enum WriteOutcome {
    NotApplied,
    Unknown,
}

pub struct LeaseStoreError {
    transient: bool,
    write_outcome: WriteOutcome,
    retry_after: Option<Duration>,
    source: Arc<dyn Error + Send + Sync + 'static>,
}
```

`write_outcome` applies only to failed mutations. The default is `Unknown`.
A provider may report `NotApplied` only if it can prove that the operation
made no change. The driver treats a provider panic as a non-transient
failure with an `Unknown` outcome for mutations.

| Failure | Eligible for a store retry? |
| --- | --- |
| Transient read or list failure | Yes. Write certainty does not apply. |
| Transient mutation failure with `NotApplied` | Yes. |
| Transient mutation failure with `Unknown` | No. |
| Any non-transient failure | No. |

Eligible retries remain subject to [retry limits and timeouts](#162-lease-store-operation-timeouts-and-retries)
and operation-specific rules. `retry_after` is an optional delay suggested
by the provider. `source` preserves the underlying error for diagnostics
without requiring a `CosmosError`.

Store retry eligibility does not determine whether to replay the feed.
For checkpoint failures, the CFP makes that decision under
[§5.4](#54-checkpointing).

### 14.6 Persisted Records

<a id="42-lease-store-records"></a>

The CFP identifies each record by its `LeaseStoreRecordKey`. It derives
`workload_key` from [`WorkloadIdentity`](#111-workload-identity) and uses
the logical `id` to select the payload schema.

Form the key as `workload_name_account_id_feed_database_rid_feed_container_rid`.
Use the lowercase account ID from `AccountProperties.id` and the canonical
database and container RIDs. These three source identifiers contain no
underscores. Do not escape or hash the components.

| Logical `id` | Payload schema |
| --- | --- |
| `.info` | `InitializationMarker` |
| `.lock` | `BootstrapLock` |
| `<min>-<max>` (for example, `-80`) | `LeaseDocument` |

The CFP decodes and validates each payload independently. The JSON below
is separate from the provider's storage envelope. There is no common
tagged wrapper or `record_type` field. The payload does not repeat the
record ID, workload key, workload identity or OCC token.

**Initialization marker (`.info`)**

```json
{
  "feed_mode": "latest_version"
}
```

**Bootstrap lock (`.lock`)**

```json
{
  "feed_mode": "latest_version",
  "worker_name": "worker-1",
  "last_heartbeat_at": "2026-12-29T14:00:00Z"
}
```

**Processing lease (`-80`)**

```json
{
  "feed_mode": "latest_version",
  "feed_range": {
    "min": "",
    "max": "80"
  },
  "owner": "worker-1",
  "last_heartbeat_at": "2026-12-29T14:00:00Z",
  "continuation_token": "C100",
  "processed_at": "2026-12-29T13:59:55Z"
}
```

The lease covers `[min, max)`: `min` is inclusive and `max` is exclusive.
The CFP forms the lease ID from the canonical hexadecimal bounds, stripping
trailing `00` padding with `EffectivePartitionKey::to_canonical_hex()`.
For example, upper bounds `80` and `8000` produce the same ID for the same
lower bound.

All timestamps use RFC 3339 UTC. On a processing lease, `owner`,
`last_heartbeat_at`, `continuation_token` and `processed_at` may be `null`.
An owned lease requires a valid worker name and heartbeat. See
[§11.4](#114-processing-progress) for how the continuation and optional
processing timestamp represent progress.

**Validation.** On read, check the record key, feed mode, nonblank OCC
token and timestamp syntax. Check a lease's ID against its feed range.
Ignore unknown JSON fields. Report invalid records as validation errors,
not synthetic HTTP `400` responses. Never treat one as absent, expired or
evidence of a coverage gap. Only the CFP writes these records; it does
not repair external edits.

### 14.7 Cosmos DB Provider

<a id="43-cosmos-db-implementation"></a>

`CosmosDbLeaseStore` implements `ChangeFeedLeaseStore` using a Cosmos DB
container. Before workload initialization and monitoring, the provider
verifies that the container uses `/id` as its partition key and has no
positive default time to live (TTL). An absent, `null` or `-1` default
TTL is valid.

The provider stores each [persisted record](#146-persisted-records) as one
item. Its physical ID, `cfp:<workload_key>:<record_id>`, is also its
partition key value. The provider envelope stores `workloadKey`, `recordId`
and the record bytes as nested `payload` for valid UTF-8 JSON or
`payload_b64` otherwise. The system supplies `_etag` separately.

Reject empty `workload_key` or `record_id` values, leading or trailing
whitespace, control characters and `/`, `\`, `?`, `#` or `:`. The complete
unescaped ID, including prefix and separators, must fit in `1,023` bytes.
Reject invalid input before I/O as non-transient `400 BadRequest`, with
`NotApplied` for mutations. Preserve the client's consistency, region
routing and write mode.

| Lease store operation | Cosmos DB operation |
| --- | --- |
| Read | Point read by item ID and partition key. |
| List | Query items whose `workloadKey` equals the requested workload key. |
| Create | Create the item. |
| Replace | Replace the item with `If-Match` set to the expected OCC token. |
| Conditional delete | Delete the item with `If-Match` set to the expected OCC token. |
| Unconditional delete | Delete the item without `If-Match`. |

Cosmos DB enforces concurrency using the system-generated `_etag` as the
OCC token. The provider requires a usable new token to report a successful
create or replace.

| Operation | Cosmos DB response | Lease store result |
| --- | --- | --- |
| Read | `200` | `Ok(Some(record))` |
| Read | Item `404/0` | `Ok(None)` |
| List | `200` | Return a page with `None` on the final page; do not query a drained cursor again. |
| Create | `201` | `Ok(Created(token))` |
| Create | `409` | `Ok(AlreadyExists)` |
| Replace | `200` | `Ok(Replaced(token))` |
| Replace | `412` | `Ok(ConcurrencyMismatch)` |
| Replace | Item `404/0` | `Ok(NotFound)` |
| Delete (either condition) | `204` or item `404/0` | `Ok(())` |
| Conditional delete | `412` | Non-transient `LeaseStoreError` with `WriteOutcome::NotApplied`. |

Item `404/0` means HTTP `404` with substatus `0` for the item. A missing
database or container is an error, not evidence that the item is absent.

The provider disables automatic mutation retries when the outcome is
uncertain. For example, if a replacement commits but its response is lost,
retrying with the old token could return `412` and mask the successful
write. The provider reports `WriteOutcome::Unknown` instead. Only transient
mutation failures confirmed as `WriteOutcome::NotApplied` are eligible
for retry under [§14.5](#145-error-classification).

Reads and listings retain standard driver retries. For mutations, report
`NotApplied` only when no attempt could have changed storage.

| Mutation failure | Driver behavior and classification |
| --- | --- |
| `429`, `449`, `410`, service `503` or transport failure proven not sent | Apply standard retries. On exhaustion report transient `NotApplied` if no attempt was processed. |
| `408`, `500`, `502`, `504` or a transport drop after dispatch or with unknown send status | Do not retry. Report transient `Unknown`. |
| `400`, `401`, `403`, `413` or `404` with nonzero substatus | Do not retry. Report non-transient `NotApplied` for a confirmed rejection. |
| Successful replace response without a usable `_etag` | Report non-transient `Unknown`. Never guess a token. |
| Other non-transient Cosmos DB or serialization failures without proof of rejection | Report non-transient `Unknown`. |

---

## 15. Concurrency and Synchronization

The processor must maintain lease ownership independently of application
processing while preventing concurrent mutations of the same lease.

### 15.1 Execution Model

<a id="6-runtime-architecture-supervisoractor-leaseactor-and-ready-lease-pollqueue"></a>

After successful bootstrap, each worker run starts one supervisor task.
For every lease ownership period admitted for processing, the supervisor
starts a `LeaseActor` task, which starts its own `PartitionProcessor` task.

```text
Supervisor
├── LeaseActor A
│   └── PartitionProcessor A
├── LeaseActor B
│   └── PartitionProcessor B
└── LeaseActor C
    └── PartitionProcessor C
```

The `LeaseActor` and `PartitionProcessor` tasks run independently. A slow
change feed read, a slow application handler or a polling delay does not
prevent lease renewal. The `TopologyCoordinator` runs within the processing
workflow, not as a separately scheduled task.

For `N` actively processed leases, the driver maintains one supervisor task
and `2N` lease-specific asynchronous tasks. These are not dedicated operating
system threads. [Polling capacity](#73-backpressure) bounds concurrent reads
and unresolved batches, not the number of lease-specific tasks.
The model does not require parallel execution. The concrete runtime and
task abstraction remain open.

### 15.2 Lease Mutation Serialization

The `LeaseActor` performs at most one mutation of its lease at a time,
including any required reads and conflict resolution. Different leases
may be mutated concurrently.

Once shutdown begins, the actor starts no new mutations. During normal
processing, when no mutation is in progress and multiple operations are
eligible, the actor applies these rules:

| Operations | Action |
| --- | --- |
| Renewal + checkpoint | Checkpoint first. A successful checkpoint also renews the lease. |
| Renewal + release | Attempt the eligible release. Do not renew afterwards. |
| Renewal + retirement | Retire the parent first when eligible. Renew during split preparation only while shutdown has not begun. |
| Checkpoint + release | Do not start a checkpoint. If eligible, [release](#55-release) the lease without changing its stored checkpoint. |
| Checkpoint + retirement | Do not checkpoint the parent once the split is admitted. |
| Release + retirement | Skip [release](#55-release) if deletion is confirmed or its outcome is unknown. |

No mutation preempts another. During normal processing, once a mutation
settles, the actor reevaluates ownership, requests and renewal eligibility.
Confirmed ownership loss prevents all further mutations. Cleanup never
resubmits a [failed checkpoint candidate](#54-checkpointing), even during
shutdown.

### 15.3 Lease Ownership Publication

For each lease ownership period, the `LeaseActor` owns the local
`AtomicBool` and is its sole writer. `LeaseHandle::is_owned()` provides
read-only access to that same flag, synchronously and without I/O.
Neither the `PartitionProcessor` nor the `OwnedLease` keeps a copy.

| Event | Ownership signal |
| --- | --- |
| Acquisition or steal confirmed | Set to `true` before starting the `PartitionProcessor`. |
| Renewal or checkpoint succeeds | Unchanged. |
| Renewal fails without confirmed ownership loss | Unchanged. |
| Ownership loss is confirmed or the local period ends | Set to `false`. |

Once `false`, the flag never returns to `true`. Reacquisition starts a new
period with a fresh flag. The `PartitionProcessor` rechecks `is_owned()`
before each change feed read and batch delivery.

Cancellation is separate from the ownership signal. It wakes pending
waits. Calling `stop()` blocks new work but does not prove ownership loss.
The local flag neither replaces the [fresh ownership check](#52-acquisition-and-stealing)
required for eligible cleanup nor enforces OCC.

### 15.4 Request Coordination

The `PartitionProcessor` and `TopologyCoordinator` send requests to the
`LeaseActor` through the `LeaseHandle` for the current lease ownership
period.

| Request | Caller |
| --- | --- |
| `checkpoint()` | `PartitionProcessor` |
| `begin_split()` | `TopologyCoordinator` |
| `retire()` | `TopologyCoordinator` |

`is_owned()` reads the [local ownership signal](#153-lease-ownership-publication)
without sending a request.

All handles for the period share one bounded channel. It buffers one
request in addition to the request the actor is executing. When the
buffer is full, callers wait for capacity rather than dropping requests.
The actor processes requests sequentially, interleaving renewal according
to [§15.2](#152-lease-mutation-serialization).

During termination, the actor continues resolving outstanding requests.
It must not wait for the processor to finish while the processor is
waiting for its response. Requests on a handle from an ended ownership
period fail without affecting a subsequent period. The choice of channel
implementation remains open.

### 15.5 Polling Capacity

The supervisor maintains one shared pool of permits per worker run, sized
to the configured polling capacity. The pool grants permits to eligible
processors in [request order](#72-fairness) (FIFO). Each `PartitionProcessor`
may have at most one pending request or one held permit, never both.

Each granted permit must be returned exactly once. Maintenance wakeups
do not move a waiting processor in the queue. The pool must support
cancellation and closure and return a permit when its holder is dropped.

| Event | Permit handling |
| --- | --- |
| Permit granted | Recheck lease ownership and cancellation immediately before reading. Return the unused permit if [no longer eligible](#71-polling-eligibility). |
| Driver retries within a read | Keep the permit throughout the read. |
| Empty, failed or cancelled read | Return the permit immediately. |
| Topology signal | Return the permit before starting topology recovery. |
| Nonempty read | Transfer the same permit to the [`ReadyBatch`](#115-batch). If delivery is no longer allowed, return it without advancing progress. |
| Batch acknowledged | Return the permit after acknowledgement resolves, including any required checkpoint. |
| Batch abandoned or unresolved handle dropped | Return the permit on abandonment or drop. |

During an idle delay or CFP-level backoff, the processor holds no permit
and has no queued request. When eligible again, it rejoins the back of
the queue.

Lease ownership loss or shutdown cancels waiting requests but does not
release a delivered batch's permit before the batch is resolved.

**Open question:** Which synchronization primitive should implement the pool?

### 15.6 Cancellation and Task Completion

Dropping a `start()` future requests cancellation and leaves cleanup
tracked. Dropping a `stop()` future does not cancel cleanup. Dropping the
processor requests best-effort cancellation without blocking I/O or
panicking, even after a provider panic.

Requesting cancellation does not confirm that a task has stopped. During
[graceful shutdown](#9-shutdown-and-recovery):

1. The supervisor signals cancellation to every tracked `LeaseActor` before
   waiting for any actor to finish.
2. Each actor requests cancellation of its `PartitionProcessor` and keeps
   resolving local requests so the processor cannot be left waiting for
   the actor's response. It follows the [rules for outstanding operations](#92-operations-in-progress-during-shutdown).
3. After observing processor termination, the actor completes without
   starting a release or flushing pending progress.
4. The supervisor observes each actor completion exactly once and keeps
   the lease ID registered until cleanup finishes. The runtime leaves no
   detached worker tasks. It confirms local termination before reporting
   [successful shutdown](#93-shutdown-outcomes).

**SDK dispatch panic.** If a custom deserializer returns an error, the SDK
[abandons the batch](#64-acknowledgement-and-abandonment). If it panics
and unwinds the dispatch loop, the worker would otherwise keep renewing
leases without delivering changes.

The SDK catches unexpected unwinding panics at the dispatch loop boundary.
It initiates [shutdown](#91-graceful-shutdown) for that run and records
the dispatch failure in safe diagnostics, not as an alert. It signals
dispatch completion without waiting for its own
shutdown. The failed batch is neither acknowledged nor checkpointed.
Cleanup runs once and cannot stop a later run.

<a id="supervisor-panic"></a>

**Supervisor panic.** If the supervisor loop unwinds, its lease actors
could keep renewing leases without a supervisor. Keep the tracked tasks
outside the unwind boundary. Close admission and disable cleanup I/O
before cancelling the run. The failed run starts no new
discovery, claims, feed reads, callbacks, lease store calls or retries.
This includes cleanup reads, renewals, checkpoints, child creates, parent
deletes and releases. An already dispatched write may still commit.

Record the original panic locally. Cancel outstanding work and join the
partition processors and lease actors before reporting `Stopped`. End SDK
dispatch and alert delivery for that run, even if the application
has not called `stop()`. Do not wait for remote confirmation. A concurrent
`stop()` joins this cleanup.

<a id="abnormal-task-termination"></a>

**Abnormal lease task termination.** A panic may interrupt a lease mutation.
The worker isolates the failure to that lease. The supervisor keeps the
lease registered until both tasks have terminated and local cleanup is
complete. It does not release the lease on the actor's behalf.

If the `LeaseActor` catches an unwinding panic in its processing loop,
it stops accepting work, cancels its `PartitionProcessor`, closes the
request channel and joins the processor. It discards pending progress
without checkpointing. It reports the original panic even if cleanup
fails and never resumes processing.

After a successful join, the actor attempts one [owner-only release](#55-release)
if the run is still active and it can confirm eligibility. For example,
if the actor remembers `C100`
but its fresh read finds `C120` for the same owner, it preserves `C120`.
Skip release after ownership loss or retirement, when termination is
uncertain, or if a mutation remains unresolved. A renewal interrupted
after dispatch may still commit. Do not retry a release that panics.

If a lease task is aborted, a panic escapes the actor or the `PartitionProcessor`
panics, the worker cancels and joins any surviving task and reports the
failure without starting a release or checkpoint. Outside shutdown,
issued writes settle within their existing timeouts. During shutdown, the
worker does not wait for remote confirmation. A [process crash](#94-restart-and-crash-recovery)
provides no opportunity for local cleanup.

An application handler panic causes [batch abandonment](#64-acknowledgement-and-abandonment),
not abnormal task termination.

---

## 16. Timing and Retry Policies

<a id="77-timing-and-retry-policies"></a>
<a id="7-polling-checkpointing-and-failure-recovery"></a>

The processor distinguishes local scheduling, persisted timestamps and
operation retry budgets.

### 16.1 Clock Selection

| Clock | Uses |
| --- | --- |
| Local monotonic time | Measuring elapsed time, scheduling lease discovery and renewal, tracking Deferred checkpoint intervals, polling delays, retry backoff and operation timeouts, and timing bootstrap lock renewal and takeover. |
| UTC | Recording processing lease heartbeats, evaluating [processing lease expiration](#52-acquisition-and-stealing), and recording optional checkpoint processing timestamps and the informational bootstrap lock heartbeat. |

Local schedules do not use persisted UTC timestamps. Adjustments to the
UTC clock do not affect these schedules. Both clocks are injectable for
testing.

Clock skew between workers can affect when a processing lease is considered
expired. The CFP does not detect or compensate for clock skew.

### 16.2 Lease Store Operation Timeouts and Retries

Each lease store operation has an independent time budget measured on the
local monotonic clock. The budget includes all attempts and retry delays.
Each page of a `list` operation has its own budget.

| Parameter | Value |
| --- | --- |
| Time budget per operation | 30 seconds |
| Maximum attempts | 6, including the initial attempt |
| Default delays before successive retries | 100, 200, 400, 800 and 1,600 ms |

The CFP retries only [eligible failures](#145-error-classification).
A provider-supplied `retry_after()` replaces the default delay without
extending the remaining budget.

Attempts stop on success, an ineligible failure, cancellation, exhaustion
of the time budget or the attempt limit. No attempt starts at or after
the deadline. [Shutdown](#92-operations-in-progress-during-shutdown) does
not wait for the budget to expire.

If the budget expires during backoff after a confirmed `NotApplied`,
the outcome remains `NotApplied`. Preserve the provider's retry hint for
[checkpoint replay](#165-scheduling-intervals-and-replay-delays) when
applicable. If a dispatched write times out without confirmation, its
outcome is `Unknown`.

A store retry repeats the same operation. OCC conflict resolution is
separate from retrying the original write.

### 16.3 Change Feed Read Timeouts and Retries

Each CFP change feed read attempt has its own monotonic timeout. The
attempts do not share a time budget.

| Parameter | Value |
| --- | --- |
| Timeout per attempt | 6 seconds |
| Maximum attempts per read | 6, including the initial attempt |

After driver-internal retries, the CFP retries only if the service returns
`429` or `5xx` with a positive `Retry-After` delay. For each retry, the
`PartitionProcessor`:

1. Returns the polling permit and waits the full `Retry-After` delay
   without holding a permit or queuing a request.
2. Rejoins the back of the [FIFO polling queue](#155-polling-capacity)
   for a new permit.
3. Rechecks lease ownership and cancellation immediately before retrying
   at the same read position. Requeuing does not reset the attempt count.

If the attempt limit is reached or the failure is ineligible for retry,
the processor follows [§6.2](#62-reading-changes). Topology signals follow
[§8](#8-topology-changes) instead. The processor does not retry after
shutdown begins or lease ownership loss is confirmed.

### 16.4 OCC Conflict Resolution

An OCC conflict means the observed record version is stale. It does not
prove that the worker has lost lease ownership.

For a processing lease renewal or checkpoint, the `LeaseActor` rereads
the lease and verifies ownership. It applies the intended mutation to
the freshly read lease and conditionally replaces it using that read's
OCC token. If the reread fails, the actor must not issue a replace using
previous state. Confirmed ownership loss stops conflict resolution
immediately.

Each logical renewal or checkpoint permits at most five conflict retries,
or six logical read/replace pairs including the initial pair. Each read
and each replace has its own [operation budget](#162-lease-store-operation-timeouts-and-retries).

| Operation | Conflict handling |
| --- | --- |
| Acquisition or steal | Treat the conflict as contention. Reconsider the lease on a subsequent discovery cycle. |
| Renewal | On exhaustion, report the failure and continue the normal renewal schedule unless ownership loss is confirmed. |
| Checkpoint | On exhaustion, [end processing for this ownership period](#54-checkpointing). Do not replay the feed in the same period. |
| Release | Never retry with a newer token. |
| Bootstrap lock cleanup | Never refresh the token or fall back to an unconditional delete. |

### 16.5 Scheduling Intervals and Replay Delays

| Configuration | Default | Scheduling rule |
| --- | --- | --- |
| `lease_acquire_interval` | `10s` | Measure from completion of the preceding [discovery cycle](#51-discovery). |
| `lease_renew_interval` | `10s` | Measure from the [start of the successful write](#113-lease-ownership) for acquisition, steal, renewal or checkpoint. |
| `lease_expiration_interval` | `90s` | Evaluate [expiration](#52-acquisition-and-stealing) against the persisted UTC heartbeat, not a local deadline. |
| `feed_poll_delay` | `5s` | Wait after an empty read, an ordinary read failure after [source retries](#163-change-feed-read-timeouts-and-retries) or an abandoned batch. |
| Deferred `max_interval` | `300s` | Measure from the last successful checkpoint. The [Deferred policy](#65-checkpoint-policies) determines when to flush. |

If renewal fails without confirmed lease ownership loss, the next renewal
interval starts when the failed renewal completes.

**Checkpoint replay.** When [checkpoint recovery](#54-checkpointing)
requires replay, wait the full positive `Retry-After` delay, even if it
is less than `100ms`. If the hint is absent or zero, wait
`max(feed_poll_delay, 100ms)`. The `100ms` minimum applies only to this
fallback, not to ordinary polling or positive retry hints.

During the wait, the worker renews the lease normally and holds neither
[polling capacity](#155-polling-capacity) nor a queued request. Cancellation
or confirmed lease ownership loss ends the wait without replay. When the
delay elapses, the processor rejoins the [back of the queue](#72-fairness)
if eligible.
