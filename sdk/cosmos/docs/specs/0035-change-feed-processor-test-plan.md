# Change Feed Processor Test Plan

**Status:** Draft\
**Date:** 2026-12-09\
**Crates:** `azure_data_cosmos`, `azure_data_cosmos_driver`\
**Design:** [0034 Change Feed Processor][design]\
**Feature gate:** `unstable_change_feed_processor`

## Table of contents

- [1. Testing strategy](#1-testing-strategy)
- [2. Test environment](#2-test-environment)
- [3. End-to-end scenarios](#3-end-to-end-scenarios)
  - [3.1 Basic processing](#31-basic-processing)
  - [3.2 Starting positions](#32-starting-positions)
  - [3.3 Feed modes and metadata](#33-feed-modes-and-metadata)
  - [3.4 Workload isolation](#34-workload-isolation)
  - [3.5 Checkpointing](#35-checkpointing)
  - [3.6 Application failure recovery](#36-application-failure-recovery)
  - [3.7 Stopping and restarting a workload](#37-stopping-and-restarting-a-workload)
  - [3.8 Partition splits and merges](#38-partition-splits-and-merges)
  - [3.9 Monitoring](#39-monitoring)
  - [3.10 Concurrency and cancellation](#310-concurrency-and-cancellation)
  - [3.11 Custom lease stores](#311-custom-lease-stores)
- [4. Integration tests](#4-integration-tests)
  - [4.1 Lease store validation and bootstrap](#41-lease-store-validation-and-bootstrap)
  - [4.2 Supervisor lease discovery](#42-supervisor-lease-discovery)
  - [4.3 Processing lease renewal](#43-processing-lease-renewal)
  - [4.4 Processing lease release](#44-processing-lease-release)
  - [4.5 Processing lease checkpoints](#45-processing-lease-checkpoints)
  - [4.6 Same-period checkpoint replay delay](#46-same-period-checkpoint-replay-delay)
  - [4.7 Topology coordination](#47-topology-coordination)
  - [4.8 Processor alerts](#48-processor-alerts)
- [5. Unit tests](#5-unit-tests)
  - [5.1 Lease container validation](#51-lease-container-validation)
  - [5.2 Workload initialization](#52-workload-initialization)
  - [5.3 Acquisition eligibility](#53-acquisition-eligibility)
  - [5.5 Unsupported starting positions](#55-unsupported-starting-positions)

## 1. Testing strategy

<a id="test-approach"></a>
<a id="6-deterministic-simulation"></a>
<a id="7-model-checking"></a>

Start with [what the application sees](#3-end-to-end-scenarios): which
changes arrive, what survives a restart and how processing recovers.
Use [`cosspec`][cosspec] for public SDK behavior. Use wire or storage
evidence when a callback cannot establish a guarantee, such as whether
progress was durable before the next read. Exercise protocol failures
and races in [integration tests](#4-integration-tests) and isolated
decisions in [unit tests](#5-unit-tests). [0034][design] defines the
guarantees. This plan describes intended coverage, not run results.

## 2. Test environment

<a id="end-to-end-setup-and-cleanup"></a>

**Containers.** By default, give each `cosspec` test its own source and lease containers using
`ExclusiveContainer` and `ContainerProfile` from `cosspec`. Request two
physical partitions for the `/pk` source and verify at least two feed
ranges. Start with one partition only when the test requires it, such as
a controlled one-to-two split. Use one partition for the `/id` lease
container by default and multiple partitions for cross-partition listing.

**Orders.** Use the SDK's public routing API to choose partition keys
deterministically across the actual feed ranges. Bound the search and
report any uncovered range. Distribute each wave across all ranges
unless the case targets a single key or a specific range. After scaling,
use the observed topology to place new orders.

**Delivery.** Keep confirmed writes by `(pk, id)` and record callback
entry and successful completion separately. Compare successful deliveries
with the changes eligible for the selected feed mode and start. Check
the application fields on every delivery, including repeats. Reject
unexpected or altered orders and empty callbacks. Allow [redelivery][guarantees]:
a failed attempt is not success. For updates, distinguish versions and
operations rather than collapsing them by ID. Compare delivery order
only within a logical partition key.

**Synchronization.** Wait for a specific callback, response, lease change
or task completion with a bounded timeout. Use controlled gates for races,
not fixed sleeps. On timeout, report the missing event and the affected
range or lease.

**Observations.** Isolate each run's callbacks, diagnostics, `HttpTap`
exchanges and stored records. Correlate by lease token, feed range and
activity ID where available to explain missing work or establish request
ordering. A token is not an order's identity. One `304` does not establish
that every range is idle. Compare opaque continuations only for equality;
neither a callback nor a count of writes proves durable progress.
For the [unreadable order](#retry-a-valid-page-that-the-application-cannot-decode),
require `phase="decode"` and the affected lease token on the same SDK
diagnostic within the bounded wait, without document contents or raw errors.

**Scaling preconditions.** Confirm the [physical topology][topology]
before and after each change independently of delivery. In memory use
`SimpleSplitMerge` for a single split or merge and `TopologyControl` for
repeated splits. Use a controlled split for pending Deferred work.

For live one-to-two splits use the Rust SDK's `split_tests` suite.
These runs need neither live merge support nor `SimpleSplitMerge`.
Cover a running worker, a stopped worker with both restart settings
and [lag estimation while stopped](#monitor-a-split-without-restarting-the-worker).
Use `TestClient::run_with_unique_db`, a separate `/id` lease container
and a `/pk` source with manual throughput of 1,000 RU/s. Use an independent
client and runtime for test writes, topology checks and throughput changes
so the test never refreshes the processor's routing cache.

Confirm one source range with `read_feed_ranges` and `with_force_refresh(true)`.
At the split step, call `force_split_and_wait` with that observed count.
It raises only the source to 13,000 RU/s and polls with forced refresh
every 15 seconds for up to 15 minutes. The helper returns a count, not
bounds. Before writing child data, confirm exactly two ranges cover the
original range without gaps or overlaps. A throughput change or `410`
does not prove a split. A split timeout is inconclusive, never a pass.
Allow time for setup, the full split wait and verification. Clean up only
the test's database and containers after local tasks finish.

**Cleanup.** Before starting any processor, register async
cleanup with a timeout. On success, error, timeout or an unwinding panic,
open test-controlled gates, unblock handlers, stop processors, cancel and
join test tasks, and release recording resources. Leave no tasks running.
Then let `cosspec` delete the containers. `--no-cleanup` keeps containers,
not running workers or tasks. Preserve the original failure and report
cleanup errors separately.

## 3. End-to-end scenarios

Unless noted, `billing` reads `orders` with one worker, a Cosmos DB
lease store, `LatestVersion`, `Beginning` and `Eager`. Apply the
[delivery and cleanup rules](#2-test-environment) throughout.

### 3.1 Basic processing

<a id="deliver-the-original-items-from-every-populated-partition"></a>
<a id="a-new-worker-acquires-leases-and-delivers-changes-on-every-range"></a>

#### Billing receives all existing orders intact

**Setup.** Write distinct orders before billing starts. Keep the original
orders and use a new workload with an empty lease store.

**Action.** Start billing from `Beginning`.

**Verify.** The distinct `(pk, id)` pairs in successful callbacks equal
the original set. Every copy has the original contents. Valid redelivery
is allowed; unexpected orders, altered fields and empty callbacks fail.

<a id="keep-the-handler-idle-on-an-empty-source"></a>

#### Resume delivery after each idle period

**Setup.** Start on an empty source. Observe multiple empty reads
without a handler call.

**Action.** Write three waves of orders. Wait for delivery and a return
to idle between waves.

**Verify.** The same run delivers all three waves. Empty reads never
trigger callbacks, including during the final idle period and shutdown.

#### Deliver orders for one partition key in write order

**Setup.** Start on an empty source. Give 20 orders distinct IDs and
the same logical partition key.

**Action.** Insert the orders one at a time, waiting for each write to
succeed before starting the next.

**Verify.** All 20 orders arrive. Their first deliveries follow the
[write order for that key][guarantees].

#### Deliver large documents intact across pages

**Setup.** Seed five distinct documents of about 1.5 MB each. Put four
on one range and one on the other to force multiple pages.

**Action.** Start billing. Use `HttpTap` to confirm the four documents
span multiple nonempty service pages without assuming an exact page size.

**Verify.** All five documents arrive intact, including their full payloads.

### 3.2 Starting positions

Use the [test environment](#2-test-environment) with a fresh workload
for each run unless restarting. Give every item a distinct ID. The
[seeded-item case in §3.1](#deliver-the-original-items-from-every-populated-partition)
covers `Beginning` in `LatestVersion`. Check [unsupported starts](#55-unsupported-starting-positions)
locally, not end to end.

#### Start from Now after seeding the source

**Setup.** Run separately in `LatestVersion` and `AllVersionsAndDeletes`
on backends that support each mode. Before startup, insert set A: 10
items per physical partition. Record callbacks from startup.

**Action.** Start from `Now`. Wait for evidence that every range has an
initial read position, such as a confirmed continuation for each range.
`start()` returning is not enough, and the first response need not be
`304`. Then insert set B: 10 more items per physical partition.

**Verify.** Billing processes every new order in B. No order from A
appears in any callback.

#### Start after a UTC timestamp

**Setup.** Before starting the processor, insert sets A and B, each with
10 items per physical partition. Use service timestamps to verify that
every A item is strictly before UTC time `T` and every B item is strictly
after `T`. Do not rely on sleeps or include items at the boundary.

**Action.** Record callbacks from startup and start `LatestVersion` from
`PointInTime(T)`.

**Verify.** Billing processes every order written after `T`. No order
written before `T` appears in any callback.

For an existing checkpoint, see [restart with `Now`](#a-saved-checkpoint-takes-precedence-over-now).
Before the first durable checkpoint, [restarting from `Now`][positions]
can skip intervening changes. How to [replay the first batch][replay]
without a durable continuation remains open.

### 3.3 Feed modes and metadata

Declare the required [backend capabilities][capabilities] for each feed mode and TTL.

<a id="deliver-writes-made-immediately-after-startup"></a>
<a id="latestversion-delivers-creates-and-updates"></a>
<a id="latestversion-omits-deletes"></a>

#### LatestVersion delivers writes but not deletes

**Setup.** Start `LatestVersion` from `Beginning` on an empty source.

**Action.** As soon as `start()` returns, without waiting for a read,
insert 10 distinct documents per physical partition with `value = 1`.
Wait for delivery, replace each with `value = 2` and wait for the updates.
Delete them, write a marker per partition and wait for all ranges to go idle.

**Verify.** Compare the delivered IDs, keys and contents with each write.
For each document the first `1` precedes the first `2`. Every marker
arrives and no delete event does.

#### AllVersionsAndDeletes preserves intermediate versions and deletes

**Setup.** Start `AllVersionsAndDeletes` from `Now`. Wait for an initial
read position on every range.

**Action.** For one document per physical partition, keep the same ID and
partition key. Create it with `value = 1`, replace it with `2`, replace it
with `3`, then delete it. Issue the writes in sequence without waiting for
callbacks between writes. Wait for all four operations per document.

**Verify.** Allow duplicate deliveries and compare distinct operations
across callback batches. For each document, observe `Create(1)`,
`Replace(2)`, `Replace(3)` and `Delete` in that order. Check the
[delivery metadata][delivery]: log sequence numbers (LSNs) increase for
distinct operations within each partition. Where applicable, the previous
image LSN identifies the preceding version of that document. The delete
carries the original ID and partition key.

#### AllVersionsAndDeletes identifies TTL expiration

**Setup.** Enable time to live (TTL) on the monitored source. Start
`AllVersionsAndDeletes` from `Now` and wait for an initial read position
on every range.

**Action.** Insert documents with an explicit short item TTL in each
physical partition. Wait for each create and expiration delete.

**Verify.** Each delete has the TTL-expired flag set to `true` and carries
the expired document's ID and partition key.

#### An initialized workload rejects a different feed mode

**Setup.** Run both directions: `LatestVersion` to `AllVersionsAndDeletes`
and the reverse. Use `Now` for both modes so the starting position is
valid. Initialize a fresh workload in the first mode, process changes,
confirm durable checkpoints on every range and stop. Record the checkpoints.

**Action.** Isolate the new run's observations. Start a processor in the
other mode with the same workload name, source and lease store.

**Verify.** Startup fails because the [persisted feed mode][initialization]
does not match. The new processor delivers no changes and the stored
checkpoints remain unchanged.

### 3.4 Workload isolation

<a id="workload-isolation"></a>

<a id="two-workloads-share-containers-but-not-checkpoints"></a>
<a id="the-same-workload-name-on-two-sources-keeps-progress-separate"></a>
<a id="recreating-a-container-does-not-reuse-its-checkpoints"></a>

#### Progress belongs to one workload and source

**Setup.** Have `billing` process 10 orders per partition. Confirm durable
progress, stop billing and keep the lease container.

**Action.** Vary one part of the [workload identity][identity] at a time:
run `inventory` on the same source, run `billing` on `payments`, or
recreate `orders` under the same name and confirm its resource ID changed.
Give each different source disjoint IDs.

**Verify.** Each workload processes all and only its own source's items.
`inventory` receives the original orders even though `billing` already
processed them. Progress is separate: the original checkpoints never change.

<a id="35-checkpointing-and-restart"></a>

### 3.5 Checkpointing

Billing can finish a batch before the processor saves its position.
Use the next read's continuation to identify accepted progress and
the stored position to establish [durability][policies].

<a id="deliver-each-nonempty-service-page-as-a-batch"></a>
<a id="read-a-backlog-without-waiting-for-the-idle-delay"></a>

#### Eager saves each batch before reading ahead

**Setup.** Give billing a backlog of 100 orders per partition. Use `Eager`,
a page-size hint of `10` and a [`feed_poll_delay`][intervals] long enough
to distinguish an idle wait from normal processing.

**Action.** Process the backlog. Compare [service pages][reads] with
[batches][delivery] and confirmed [checkpoint writes][checkpoint].

**Verify.** Billing receives every order, one batch per nonempty page.
The hint is not a promise of ten orders per batch. Each successfully
processed batch becomes durable before billing reads ahead. Backlog
processing does not pause for the idle delay. Use the [request sequence](#45-processing-lease-checkpoints)
to distinguish that guarantee from callback timing.

<a id="deferred-saves-the-first-accepted-position-immediately"></a>

#### Deferred batches progress across three waves

**Setup.** Seed 10 orders per partition. Start without checkpoints and
use a five-minute `Deferred` interval. Confirm the first accepted position
is durable before the next read on each range.

**Action.** Write three waves before the interval expires, waiting for
billing to process each wave before the next.

**Verify.** Billing keeps processing new orders. Reads advance after each
wave but the durable positions stay at the initial checkpoints. Check
[renewal with pending progress](#43-processing-lease-renewal) separately.

#### Deferred saves pending progress while the source is idle

**Setup.** Configure a short `Deferred` interval and establish durable
progress. Record when each checkpoint succeeds.

**Action.** Let billing process a new wave before the [interval][intervals]
is due. Confirm the new positions are accepted but not yet durable.
Leave billing running without writing more orders.

**Verify.** The pending progress becomes durable when the interval is
due, without another order or a shutdown to trigger the write.

### 3.6 Application failure recovery

Start with successfully processed, durably checkpointed orders.
Record each attempt before returning an error or panicking. A failed
handler [abandons the batch][abandonment]; a successful handler followed
by a failed checkpoint has a different [replay rule][replay].

<a id="recover-after-one-handler-error"></a>
<a id="retry-the-same-document-until-the-fourth-delivery"></a>

#### Keep healthy ranges moving while one range fails

**Setup.** Choose an order that billing will reject. Place orders it can
process on other ranges.

**Action.** Reject that order three times, accept it on the fourth attempt
and write another order after success is durable. In the isolation case,
keep returning errors for the affected range until billing has processed
two waves elsewhere. Then let the failed work succeed.

**Verify.** Billing retries the same order without saving progress past
it. After success the checkpoint advances and the later order arrives
without restart. In the isolation case both healthy waves become durable
while the failed work is still retrying. Billing then catches up without
skipping any rejected order.

#### Recover from a handler panic

**Setup.** Insert a new order. Arrange an unwinding panic when the
handler is called and, separately, while polling its future.

**Action.** Panic once, then let the handler succeed on redelivery.

**Verify.** Neither panic advances the checkpoint. In both runs billing
processes the order on retry without a restart.

#### Retry a valid page that the application cannot decode

**Setup.** Billing expects a strongly typed order. Record handler calls
and isolate this run's [decode diagnostics](#2-test-environment).

**Action.** Write an order with an incompatible property type. Confirm
the service returned a valid page containing it.

**Verify.** The handler is never called for the unreadable page. Its call
count and all saved positions stay unchanged. The next read retries from
the saved continuation. Require a decode-specific diagnostic for the
affected lease, not a generic handler failure.

#### Deferred abandonment resumes from accepted progress

**Setup.** Use a long `Deferred` interval. After the first checkpoint,
let billing successfully process another batch. Confirm its progress is
accepted but not yet durable.

**Action.** Reject the following batch once, then accept its redelivery
without restarting or losing ownership.

**Verify.** Billing retries the failed orders. In this controlled run,
the next request uses the accepted position, not the older checkpoint
that would replay the preceding successful batch. Contrast [replay
after a checkpoint failure](#45-processing-lease-checkpoints).

<a id="37-lease-lifecycle"></a>

### 3.7 Stopping and restarting a workload

`stop()` confirms [local termination][shutdown-result]. It neither
releases processing leases nor saves pending progress. A write already
sent may still commit. Allow time for [reacquisition](#42-supervisor-lease-discovery)
even when restarting the same worker. A successful `start()` does not
promise immediate delivery.

#### Graceful shutdown leaves pending progress for redelivery

**Setup.** Start billing with `Deferred`. After the first durable
checkpoint, write 10 more orders per partition. Confirm billing processed
them and the processor accepted the batch positions. The saved positions
are unchanged and no checkpoint write is in flight.

**Action.** Stop before the interval expires. Restart the same worker
on the same workload.

**Verify.** Stop did not advance the checkpoints. Billing resumes from
the saved positions and receives the entire pending wave again.

<a id="a-saved-checkpoint-takes-precedence-over-now"></a>
<a id="a-second-worker-resumes-released-leases-without-waiting-for-expiration"></a>
<a id="a-second-worker-resumes-after-lease-expiration"></a>

#### A replacement worker receives orders written during downtime

**Setup.** Have worker A process and durably checkpoint 10 orders per
partition from `Beginning` with `Eager`. Stop A.

**Action.** Write 10 new orders per partition while billing is offline.
Start B on the same workload and containers with `Now`.

**Verify.** The saved position takes precedence over `Now`. B resumes
where A left off and processes every order written during downtime.

<a id="reuse-the-same-processor-across-three-runs"></a>

#### Reuse one processor across three runs

**Setup.** Keep the same `Eager` processor, workload and store. Use
the default [restart verification setting][resume].

**Action.** Run three start/stop cycles. On restart, wait for the first
feed response before inserting new orders. In every run, wait for
successful processing and durable progress before stopping.

**Verify.** Every transition succeeds. Each restart resumes from saved
progress. All three runs process their new orders. No previous run's tasks or
callbacks interfere. Check [initialization traffic](#41-lease-store-validation-and-bootstrap)
separately.

### 3.8 Partition splits and merges

Establish the [scaling preconditions](#2-test-environment) before judging
delivery. Use [topology coordination checks](#47-topology-coordination)
for the underlying lease changes.

#### Split while the processor is running

**Setup.** Start with one partition. Have billing process 10 distinct
orders using `Eager`. In memory, confirm their checkpoint.

**Action.** Split the source without restarting billing. In the live
case, first insert a marker order and gate only its handler invocation,
without holding a lock needed by the processor. Confirm one range again,
then confirm two while that invocation is still pending. Open the gate
and observe success. In both runs write 10 new orders on each side.

**Verify.** The same worker processes all orders intact, including the
marker in the live run (31 distinct orders). In memory, progress on both
sides becomes durable. A live callback that never enters the gate, or
failure to resume after a confirmed split, fails the case.

#### Split while the processor is stopped

**Setup.** Process and checkpoint orders on one partition, then stop.
Run with [restart verification][resume] disabled and enabled.

**Action.** Split while billing is offline. After confirming the split,
write 10 orders on each side. Restart the same workload.

**Verify.** Billing processes every order written during downtime without
manual repair, with either restart setting.

<a id="children-inherit-durable-progress-not-pending-deferred-progress"></a>

#### A split replays orders still pending under Deferred

**Setup.** Establish a durable checkpoint on one partition. Process
another wave under `Deferred` and confirm it is accepted but not saved.

**Action.** Split before the interval expires. Write orders on both sides.

**Verify.** Billing receives the pending orders again and processes all
new orders.

<a id="a-physical-merge-preserves-both-logical-leases"></a>

#### Orders from both sides continue after a merge

**Setup.** Establish durable progress on two physical partitions.

**Action.** Merge while billing runs. Confirm one physical partition,
then write orders with keys from both original partitions.

**Verify.** Billing processes both sets and makes durable progress on
each without restarting.

#### Split every partition in successive rounds

**Setup.** Start with two physical partitions and durable progress on each.

**Action.** Split every current partition and write orders across the
resulting partitions. Wait for delivery and durable progress, then repeat.

**Verify.** Billing processes and durably checkpoints every wave,
including orders written after the second round of splits.

### 3.9 Monitoring

Use the [public monitor][validation-monitor]. Lag is an estimate, not
an exact count of inserted items. A fresh heartbeat doesn't prove progress.

#### Estimate lag before any worker starts

**Setup.** Populate the source and leave the lease container empty.
Never start a worker.

**Action.** Clear setup traffic from `HttpTap` and call `estimate_lag()`.

**Verify.** The total is zero and there are no lease entries. The trace
shows no lease writes or source change feed reads.

<a id="report-zero-lag-after-durable-catch-up"></a>

#### Measure changes written while processing is stopped

**Setup.** Deliver and durably checkpoint 10 items per partition with
`Eager`. Match every monitor entry to a stored processing lease and its
checkpoint. Confirm zero lag per lease and in total. Stop the worker.

**Action.** Insert 10 new items per physical partition and estimate lag
while the worker remains stopped.

**Verify.** Each populated range has positive lag. The total equals the
sum of the per-lease estimates. [Restart][restart], wait for delivery
and durable catch-up and verify zero lag again.

#### Deferred progress remains visible as lag until checkpointed

**Setup.** Record durable checkpoints on every range. Use a [Deferred
interval][policies] long enough to observe a pending wave.

**Action.** Write a wave across the partitions. After handler success,
confirm that reads use the accepted positions but the stored checkpoints
have not advanced. Estimate lag before the interval expires.

**Verify.** Lag is positive. Reading the estimate leaves the stored
checkpoints unchanged. Keep the worker running, wait for scheduled
persistence and confirm that lag returns to zero.

#### Monitor a split without restarting the worker

**Setup.** Run in memory with [`SimpleSplitMerge`][capabilities] and
separately with the [live split procedure](#2-test-environment).
Start with one physical partition, establish a durable checkpoint and
stop the worker. Record the stored leases.

**Action.** Split the source, confirm two physical ranges and insert
items in both. Estimate lag without restarting the worker.

**Verify.** Estimation succeeds with positive total lag. Monitoring alone
does not change, add or remove any stored lease.

### 3.10 Concurrency and cancellation

#### One worker runs only one handler invocation at a time

**Setup.** Give one billing worker several pages of orders to process
and track active handler invocations.

**Action.** Block one invocation while other orders are waiting. Keep
it blocked through a [renewal](#43-processing-lease-renewal), then let
it succeed.

**Verify.** Peak [handler concurrency][delivery] is one. Billing does
not save progress past the blocked batch. Once unblocked, it processes
every eligible order. This does not exclude [overlap
between workers][loss] when a stalled worker has not yet detected loss.

#### Stop without completing a blocked callback

**Setup.** Establish durable progress. Write new orders and block the
next callback before it succeeds. Record the unfinished orders.

**Action.** Call `stop()` while the callback is blocked. Wait for
[local termination][shutdown-result] without opening the gate or requiring
handler success. Keep the bounded failure cleanup from §2 in place.

**Verify.** No checkpoint advances past unfinished work. No new callback
starts after shutdown begins. Restart the workload and verify redelivery
of the unfinished changes after reacquisition.

### 3.11 Custom lease stores

Configure a [custom provider][validation] instead of a Cosmos DB lease
container. Keep its records across runs of the same workload.

<a id="resume-from-the-custom-store-with-a-new-processor"></a>
<a id="estimate-lag-without-changing-the-custom-store"></a>

#### Initialize and checkpoint without a lease container

**Setup.** Start with an empty store and 10 orders per partition.
Confirm billing processes them and saves progress in the provider.
Stop and snapshot the store.

**Action.** Insert new items on every range. Call `estimate_lag()` on
the same store before starting a new processor from `Now`.

**Verify.** The monitor lists the expected leases with positive lag and
leaves the snapshot unchanged. The new processor uses the provider's
saved positions and processes every offline order. Check [provider
pagination](#discover-every-lease-across-pages) independently of restart.

## 4. Integration tests

Record attempts before checking optimistic concurrency control (OCC)
tokens. Distinguish a request, its commit and its confirmation. Control
monotonic time for schedules and UTC for expiration. Check [driver alerts](#48-processor-alerts)
on these operations before queue disposal, separately from SDK delivery.

For [cancellation][cancellation] during mutations, topology recovery,
dropped lifecycle futures or abnormal termination, confirm local tasks
finish without leaking work into the next run. Do not require remote
confirmation to prove local cleanup. Check [FIFO order and permit
handling][scheduling] under [controlled delays](#46-same-period-checkpoint-replay-delay).

### 4.1 Lease store validation and bootstrap

<a id="lease-store-validation"></a>
<a id="initialize-once-by-default"></a>
<a id="restart-the-same-processor-without-repeating-initialization"></a>

**Provider setup.** Key test records by workload and record ID. Keep
payloads opaque, apply conditional mutations atomically, issue a fresh
never-reused token per version and list in stable key order.

#### Validate before accessing workload records

**Setup.** Record every provider call. Use a distinct permanent validation
error so an unrelated failure cannot satisfy the check.

**Action.** Exercise [`start()`][validation-start], restart and
[lag estimation][validation-monitor] separately. Exclude setup traffic.

**Verify.** Compare the public result and the ordered call trace:

| Case | Expected observations |
| --- | --- |
| First start, validation succeeds | The first two calls are `validate()` and a read of `.info`, in that order. Startup succeeds. An empty provider gains `.info` and complete processing lease coverage. |
| First start, validation fails | Startup reports the provider's error. No record reads, listings or writes follow. |
| [Default restart][resume] with valid `.info` | On the [reuse](#reuse-one-processor-across-three-runs) and [custom store](#311-custom-lease-stores) paths, observe one successful `.info` read, no `.lock` acquisition and no lease or marker creates. Allow normal listing, claims and routing. |
| Restart after a successful start and stop | Clear the trace and reject validation on the same processor. Despite the cached workload identity, restart reports the error, the processor stays stopped and the only call is `validate()`. |
| Lag estimation, validation fails | `estimate_lag()` reports the error, not an empty estimate. One `validate()` call, no other store calls and no change feed probe. |

<a id="acquire-before-initializing"></a>

#### A lost lock response prevents initialization

**Setup.** The recording store contains neither `.info` nor `.lock`.

**Action.** Call `start()`. Persist `.lock` but return an [unknown write
outcome][lock-writes] to simulate a lost response.

**Verify.** Even though `.lock` names this worker, startup fails. The log
shows no attempt to create partition leases or `.info`, or to delete `.lock`.

### 4.2 Supervisor lease discovery

<a id="supervisor-lease-discovery"></a>
<a id="actor-completion-and-discovery"></a>

**Initial coverage.** On first discovery, confirm that the processing
leases cover the full key space without gaps or overlaps. Once the
worker owns all of them, verify that each names it and has a valid
heartbeat. Use this evidence for acquisition, not to assign delivered
orders to lease IDs.

**Restart and takeover.** Correlate the [same-worker and replacement-worker
restarts](#37-stopping-and-restarting-a-workload) with stored records
and wire traffic. Use matching short renewal, discovery and expiration
intervals. Neither case assumes immediate availability.

1. After stop, confirm each stored lease still names `worker-a` and
   preserves its saved position. Record its UTC heartbeat and OCC token.
2. For each range compare the first claim's UTC heartbeat with the
   retained heartbeat plus expiration. It must be [strictly later][eligibility],
   even for `worker-a`. Use [controlled UTC](#53-acquisition-eligibility)
   for exact boundaries, not elapsed time since stop.
3. Check that `If-Match` uses the retained token. The successful replace
   preserves the position and names the claiming worker. Its confirmation
   precedes the first feed read, which uses that saved continuation.

For other [restart][restart] cases check the first read against the
saved position where resumption is at issue. Do not repeat the expiry
and claim sequence for unrelated behavior.

#### Discover every lease across pages

**Setup.** Use a fresh workload with multiple ranges. Have the custom
provider list at most one record per page, including an empty intermediate
page with an advancing cursor. Record cursors received and returned.

**Action.** Start once and insert changes on every range. Observe the
discovery listing after initialization, not the bootstrap listing.

**Verify.** [Discovery][discovery] follows each cursor until the provider
returns none. The worker acquires every processing lease and delivers
the changes from all ranges.

#### Observe actor completion before reclaiming a lease

**Setup.** Finish the first scan at `0s` with leases A and B active.
Record first-page listing times, conditional claims and feed reads.

**Action.** Run each of the following changes to A separately.

**Verify.** B continues processing without a second claim. Check A
against the [discovery schedule][discovery]:

| Action on A | Verify |
| --- | --- |
| A releases and exits at `4s`. | Reclaim the unowned A at `10s`, not `4s` or `14s`. |
| A retires at `4s` after [durable replacement by A1 and A2][split]. | Without advancing the clock, observe a new listing and claims for both eligible children. Scan again `10s` after this scan finishes, even with all leases active. |
| A's lease task panics. | A [failure diagnostic][abnormal] identifies A and the panic. A rejected claim cannot restart processing. Only a confirmed fresh claim permits the next read. |

#### Cancellation is not completion

**Setup.** Finish the first scan at `0s` with leases A (`40-80`) and
B active. Leave a third lease with a peer.

**Action.** Cancel only A's processing. Hold the release response after the
store clears `owner`. Let the `10s` scan see `40-80` unowned while the
actor is still terminating. Gate scan completion until `13s`.

**Verify.** No new claim or read for `40-80` occurs before [local
completion][completion]. Return the release response. The next scan
reclaims `40-80` at `23s`, not `20s`. B continues without a second claim.

#### Shutdown during acquisition

**Setup.** Two successive workers share a workload and mock store. Lease A
is unowned at `C100`. Use a `90s` expiration interval and `10s` scans.

**Action.** Apply the first worker's conditional claim but withhold the
response. Call `stop()`. Model a late success and a lost response in
separate runs. Drive the second worker's scans with monotonic time and
set UTC relative to the stored heartbeat.

**Verify.** The first worker stops without waiting for remote confirmation.
Its only write is the claim: no processing, renewal or release follows.
The second worker must respect the committed claim even though the first
never confirmed it. Apply the takeover checks above on the first eligible
scan, including the stored token, `C100` and delivery of a later change.

### 4.3 Processing lease renewal

<a id="processing-lease-renewal"></a>
<a id="a-blocked-batch-prevents-read-ahead-on-its-range"></a>
<a id="renewal-continues-while-the-handler-is-blocked"></a>

**Renewal under load.** Use the [blocked callback](#one-worker-runs-only-one-handler-invocation-at-a-time)
trace. Between gate entry and release, `HttpTap` must show no new read
on that range. Its [heartbeat][renewal] advances with the owner and
checkpoint unchanged. Reads resume when the callback succeeds. During
the [three Deferred waves](#deferred-batches-progress-across-three-waves),
observe a renewal while progress is pending and verify it does not flush
that progress.

For these [renewal cases][renewal], worker A holds a lease with OCC token
`e1`, checkpoint `C100` and a `10s` renewal interval.

#### Renewal preserves freshly read progress

**Setup.** Hold the `10s` renewal read until `11s`, then return A with `e2/C150`.

**Action.** Observe the conditional replace at `11s` and confirm it
at `12s` with token `e3`.

**Verify.** Exactly one read precedes one replace using `e2`. Only the UTC
heartbeat changes. `C150` remains durable. Measure the next renewal from
the [successful write's start][period]: the next read starts at `21s`,
not `20s` or `22s`.
The next fresh read establishes the stored version, not what A cached.
How to observe local adoption of `e3/C150` without assuming a token
cache in the [logical lease][lease] remains open.

<a id="54-ownership-loss-on-renewal"></a>

#### Confirmed loss stops processing and writes

**Setup.** A has pending Deferred progress.

**Action.** On the first renewal read, separately return B as owner,
a cleared owner or a missing lease (`404`).

**Verify.** One read, no replace. A [loses ownership][loss] and stops
processing. Observe `cfp.lease_lost` for A, not a transient read failure.
No subsequent checkpoint, flush, release or renewal starts for that period.

#### Reacquisition uses the peer's durable checkpoint

**Setup.** Finish discovery at `0s` and use `15s` scans. A has `C120`
pending under Deferred checkpointing.

**Action.** At `10s`, A's renewal read finds B owns the lease at `C150`.
Keep B's heartbeat fresh at `15s`. B releases at `16s`.

**Verify.** The old period issues no mutation. No early scan occurs and
the `15s` scan makes no claim. At `30s`, observe one [conditional claim][eligibility]
by A and a read from B's durable `C150`, not A's discarded `C120`.

<a id="a-failed-read-does-not-end-ownership"></a>
<a id="a-failed-replace-does-not-justify-a-blind-retry"></a>

#### Failed renewals preserve ownership until loss is confirmed

**Setup.** Keep processing without a checkpoint resetting the timer.
Do not steal the lease.

**Action.** Fail the read or, after verifying A owns the lease, fail
the replace. Count [store attempts][retry] separately from logical rounds.

| Outcome reported to A | Store behavior | Token on the next read |
| --- | --- | --- |
| Transient read failure | Six reads per round, no replace. Check each of eight rounds spanning expiration. | `e1` |
| Transient `NotApplied` | Exhaust six replace attempts | `e1` |
| Permanent `NotApplied` | Reject once | `e1` |
| Unknown | Do not apply; lose the response | `e1` |
| Same unknown error | Apply; lose the response | `e2` |

**Verify.** Observe one `lease_renewal_failed` for A per failed round.
Never retry an unknown write. Processing continues without cancellation,
release or reacquisition. Exactly `10s` after failure completion, observe
a fresh read. On recovery, verify ownership and a conditional heartbeat-only
replace using that read's token, preserving `C100`.

### 4.4 Processing lease release

<a id="processing-lease-release"></a>

Worker A owns the lease at `e1/C100`. End that ownership period with a
successful feed page lacking a usable continuation. Observe [recovery
release][release] while the worker is running, before test cleanup.
`stop()` never initiates release.

<a id="pending-progress-at-release"></a>
<a id="release-preserves-the-durable-checkpoint-despite-pending-deferred-progress"></a>

#### Clean release preserves the stored checkpoint

**Setup.** Use a healthy store with no unresolved writes. Run once
without pending progress and once with `C120` accepted in memory before
the Deferred interval expires.

**Action.** On the fresh read return A with `e2/C150` in the first run
and `e2/C100` in the second. Confirm the conditional replace.

**Verify.** Exactly one read and one replace using `e2` clear only
`owner`. Compare the complete payload, including the stored position,
`processed_at` and heartbeat. Never substitute cached `C100` for `C150`
or flush `C120`. Confirm the period ends while the worker remains running.

#### A failed release read blocks the write

**Setup.** Accept `C120` in memory while `C100` remains durable.

**Action.** Fail the recovery release point read.

**Verify.** Observe the release failure for this lease. A attempts no
replace, stops processing and renewing and leaves the record intact.
After expiration B can steal and resume from `C100`.

#### A steal fences a release in flight

**Setup.** Return A with `e1/C100` on the release read while `C120`
is pending.

**Action.** Hold A's issued replace. Let B conditionally steal on `e1`,
obtaining `e2`. Apply the store's OCC check to A's request on `e1`.

**Verify.** The store rejects the stale request (`412`). A makes no
further write, including no retry with B's token. B's record still names
B at `C100` and B continues processing. This check does not depend on A
waiting for the response during shutdown.

#### Stop does not wait for the full release replace budget

**Setup.** A owns `e1/C100` with no pending progress. Use a controlled
monotonic clock and a store that records the [release attempt][release]
and its commit separately from the response.

**Action.** Return a page without a usable continuation while A is running.
Let recovery issue the conditional release. Observe the commit and hold
the response. Only then call `stop()`, keeping the gate closed and the
clock fixed.

**Verify.** `stop()` confirms [local termination][shutdown-result] without
waiting for the pending response. Elapsed time on the store clock is
strictly less than the [30-second operation budget][retry]. A reports
the interrupted release, not success, and makes no further store calls.
The [unconfirmed write][shutdown] has an unknown outcome to A, even
though the store recorded its commit.

### 4.5 Processing lease checkpoints

<a id="processing-lease-checkpoints"></a>

**Eager wire evidence.** On the [backlog trace](#eager-saves-each-batch-before-reading-ahead),
verify that requests carry the hint `10`. For each nonempty page,
match handler success to the confirmed checkpoint for that continuation
before the next read on the same range. For consecutive nonempty pages,
the next read starts before `feed_poll_delay` elapses from the previous
response. This is not a fixed latency target.

Exercise both Eager and Deferred [checkpoint triggers][checkpoint].
Check shared persistence and recovery once per distinct outcome.
A owns `e1/C100` and wants to save
`C120`. Expect one `lease_checkpoint_failed` for A per failed logical
checkpoint, including failures that trigger replay.

#### A confirmed token does not skip the read

**Setup.** A previously observed `e1`. Return A at `e2/C100` on the
checkpoint read.

**Action.** Acknowledge the batch under Eager. Separately, acknowledge
after the Deferred interval elapses. Confirm each replace with `e3`.

**Verify.** Before a Deferred trigger, expect no lease I/O. The read
precedes the replace with `If-Match: e2`. The store saves `C120`, its
`processed_at` and the refreshed heartbeat together.

#### Renewal and checkpoint writes do not overlap

**Setup.** Use a `10s` renewal interval and hold a renewal replace until `12s`.

**Action.** Queue a checkpoint while the renewal is in flight. Let the
renewal finish at `12s`. Start the checkpoint replace at `13s` and confirm
it at `14s`.

**Verify.** No checkpoint I/O precedes renewal completion. The checkpoint
read starts at `12s`. The next renewal starts at `23s`, not `20s`, `22s`
or `24s` ([renewal schedule][intervals]).

#### A conflict requires revalidation

**Setup.** Read A and return `412` on the conditional replace.

**Action.** Vary the result of the [conflict reread][conflicts].

**Verify.** If A still owns the lease, retry with the new token. For B,
no owner or a missing lease, observe `cfp.lease_lost` for A, no ownership
and no write after the reread. Failed revalidation ends the period without
replay. Repeated conflicts permit six read/replace pairs total, separate
from [transport attempts][retry].

<a id="a-transient-initial-read-failure-replays-the-feed"></a>
<a id="a-permanent-rejection-replays-the-feed-not-the-write"></a>
<a id="deferred-replay-starts-at-durable-progress"></a>

#### Distinguish feed replay from a terminal checkpoint failure

**Setup.** Use one polling permit (`K = 1`) and a waiting acknowledgement.
For the multi-batch Deferred variant, accept `C110` and `C120` in memory
and trigger the checkpoint at `C130`. Only `C100` is durable.

**Action.** Inject one failure per run, then allow recovery.

| Failure | Checkpoint attempts | Result |
| --- | --- | --- |
| Transient initial read failure | Exhaust reads, no replace | Replay |
| Transient `NotApplied` | Exhaust permitted replace attempts | Replay |
| Permanent `NotApplied` | One read and one replace | Replay |
| Permanent initial read failure | One failed read, no checkpoint replace | End the period; preserve `C100` during eligible recovery release |

**Verify.** Check transient versus permanent classification in the
driver. Resolve `ack` without durable success. For all replay rows,
discard pending progress, return capacity during [backoff](#46-same-period-checkpoint-replay-delay)
and keep renewing without release or reacquisition. The next poll uses
`C100`, **not** the last accepted or rejected position. No checkpoint-only
retry intervenes. Allow duplicates and confirm persistence after replay
using a fresh read and its token.

For the `C120` checkpoint rejected permanently at `6s`, renewal at `10s`
preserves `C100`, the default-delay poll starts at `11s` and acknowledging
replay saves `C120`. Separately race rejection with shutdown: no replay or flush.

#### A lost replace response does not justify a blind retry

**Setup.** Read A and issue the checkpoint replace.

**Action.** Lose the response, once with commit and once without.

**Verify.** End the period without polling again. The fresh guarded
release read sees `C120` or `C100`, respectively. If still owned, clear
only `owner` using the returned token. Never resubmit the candidate.

### 4.6 Same-period checkpoint replay delay

<a id="same-period-checkpoint-replay-delay"></a>

**Setup.** Use a [replayable failure](#distinguish-feed-replay-from-a-terminal-checkpoint-failure)
for each delay below. For the capacity check, use `K = 1` and queue
two other leases while A holds the permit.

**Action.** Vary the [polling delay and retry hint][intervals]. Measure
monotonic time from failure completion, excluding store retries.

**Verify.** Compare the wait with the following values:

| `feed_poll_delay` | `Retry-After` | Expected wait |
| --- | --- | --- |
| Default | Absent | `5s` |
| `0` | Zero | `100ms` |
| `40ms` | Absent | `100ms` |
| `250ms` | Zero | `250ms` |
| Default | `25ms` | `25ms` |

Verify another lease can use the permit during the wait.
At `1ns` before the deadline, the failed lease cannot compete for
capacity or start a read. At the deadline it follows any waiting
lease, or reads immediately if capacity is free. Cancel during the wait
and verify no re-entry. The floor doesn't apply to idle polling, ordinary
abandonment or store retries. Terminal failures don't enter this path.

### 4.7 Topology coordination

**Storage evidence for [scaling](#38-partition-splits-and-merges).**
After each running, stopped or repeated split, verify that replacement
leases cover the original space without gaps or overlaps and every
superseded parent is retired. For a merge, compare the original lease
IDs and logical ranges before and after: both remain, no merged lease
is created and each checkpoint advances independently.

Capture child creation requests before later writes can obscure the
starting positions. Check healthy splits under each [checkpoint policy][policies]. Start with
`C100` durable on parent `-80`. Successfully handle changes through `C120`
before the split. Record the stored checkpoint and its `processed_at`.

| Policy | Confirm before the split | Expected at each child create |
| --- | --- | --- |
| `Eager` | Normal processing persisted `C120`. | `C120` with its original `processed_at` |
| `Deferred` | The interval is not due. `C120` is accepted only in memory; `C100` remains durable. | `C100` with its original `processed_at` |

For both policies, verify that the worker never attempts a parent checkpoint
just to split. Check that each new child starts unowned and inherits the
stored position scoped to its own range: `["", "40")` for `-40` and
`["40", "80")` for `40-80`.

#### Both children inherit the parent's durable checkpoint before retirement

**Setup.** `worker-a` owns `-80`. Neither child exists. Use a healthy
store without injected failures.

**Action.** Confirm the [split][split] into `-40` and `40-80`. Record child
create requests and confirmations, the parent ownership check and the
parent delete request in order.

**Verify.** Both creates match the policy row above, in either order.
The worker deletes `-80` only after confirming full, disjoint durable
child coverage and verifying it still owns the parent.

#### A lost child-create response must not retire the parent before confirmation

**Setup.** With the Deferred parent state above, [interrupt the split][split-recovery]
after creating `-40` but before creating `40-80`. Let `-40` advance
independently to `C150`. Restart with no pending progress. Keep the child
owner fresh while the retained parent expires. Only after a confirmed
steal does `worker-a` resume `-80` from durable `C100`, not pending
`C120`. Record recovery attempts separately
from committed writes.

**Action.** Confirm the [split][split] with fresh routing information.
Return a complete, validated lease listing with `-40` at `C150` and no `40-80`.
Have the store commit the create for `40-80` but return `Unknown`. Hold
the response to the confirming point read.

**Verify.** While the response is held, recovery attempts no parent delete,
second create or write to `-40`. Return the valid child record. Check
that recovery created `40-80` exactly once, unowned, with the parent's
checkpoint and `processed_at` from the policy row above, scoped to
`["40", "80")`. Recovery neither copies `C150` nor changes `-40`.
Observe retirement of `-80` only after the worker confirms it still owns
the parent and the durable children cover it without gaps or overlaps.
This does not settle [recovery after a further split or merge, or a
delayed parent delete][split-recovery].

### 4.8 Processor alerts

Observe [alert production][alerts] in the driver and callback delivery in
the SDK. A driver observation does not prove customer delivery.

#### Recovered operations, loss and cancellation are not failures

**Setup.** Enable alerts. Record attempts and final outcomes separately.

**Action.** For renewal and checkpoint, recover from a transient rejection
and from an OCC conflict. Separately confirm loss or cancel an outstanding
operation during shutdown. Also fail a bootstrap lock renewal.

**Verify.** Observe no `lease_renewal_failed` or `lease_checkpoint_failed`
for those outcomes. Inspect production before queue disposal so shutdown
cannot hide a false alert.

#### Only confirmed owner clearing reports release

**Setup.** Use the [ordinary recovery release](#44-processing-lease-release)
while the worker remains active.

**Action.** Compare the confirmed write with a rejected replace and a
committed replace whose response is lost.

**Verify.** Only confirmed release produces `lease_released` for that
lease. Loss, split retirement and local stop do not. Do not require
delivery at shutdown.

<a id="do-not-infer-a-skip"></a>

#### Warn when resolving Now again could skip changes

**Setup.** Start `billing` from `Now` without a saved position.

**Action.** Abandon the first nonempty page, reject the first checkpoint
so the worker replays, or split a parent needing missing children without
a durable starting position. Contrast a usable replay position, a fixed
start and complete existing child coverage.

**Verify.** Only the three at-risk cases produce `potential_processing_skip`
on the affected lease (the parent for a split). The failed checkpoint
also produces `lease_checkpoint_failed`. Ordinary startup, a handler error
alone or an LSN gap does not establish risk. A warning neither proves a
skip nor resolves the [open replay question][replay].

#### Delayed delivery preserves safe diagnostic context

**Setup.** Use distinct source and lease identities. Hold delivery and
record the failure time and service calls. Include failures with and
without service metadata and a source without a known database name.

**Action.** Let the SDK deliver the queued alerts after the failures.

**Verify.** The getters identify the source, workload, worker and lease,
with no RID fallback. UTC reflects occurrence, not dequeue. Available
metadata survives and missing values are omitted. Check for disclosure
of raw errors, document contents, sensitive tokens and duplicate identity.
Enriching an alert issues no service call. The JSON is not a public schema.

#### A slow handler does not block processing

**Setup.** First omit the handler and check there is no alert queue or
consumer. In a separate run, block the first handler invocation.

**Action.** Produce 65 more distinguishable alerts while the first is held.
Observe processing and renewal before unblocking delivery.

**Verify.** The drop count is one. Only the oldest pending alert is absent.
The remaining 64 arrive serially in order, independently of processing.

#### Panic and cancellation stay local to delivery

**Setup.** Register an asynchronous handler. Record invocation order and
the lifetime of its pending future.

**Action.** Panic during invocation and while polling in separate runs.
Also stop with delivery blocked and another alert queued, then explicitly
restart the same processor.

**Verify.** Each panic leaves the next alert deliverable without retry or
recursive alerts. Stop cancels the pending future without waiting for the
gate. The next run receives no stale alerts.

## 5. Unit tests

### 5.1 Lease container validation

**Setup.** Use resolved Cosmos DB container properties, not a live metadata
change. Set `/id` as the sole partition key path.

**Action.** Call `validate()` with `defaultTtl` absent, `null` and `-1`.
Then change only the path to `/pk` or only the TTL to a positive value.

**Verify.** All three valid configurations succeed. Each violation of the
[container requirements][container] produces a non-transient error.

### 5.2 Workload initialization

<a id="workload-initialization"></a>
<a id="complete-logical-coverage"></a>

<a id="reject-incomplete-coverage-when-an-existing-lease-has-a-checkpoint"></a>

#### Interrupted initialization creates only the missing lease

**Setup.** Use partitions `-40`, `40-80` and `80-FF`. Seed a recording
mock store with valid unowned leases `-40` and `80-FF` without checkpoints.
Leave `.info` and `.lock` absent.

**Action.** Run [initialization][initialization] without discovery.
Separately evaluate the same [coverage gap][coverage] without store I/O,
changing only `-40` to have checkpoint `C100`.

**Verify.** With no checkpoints, the only processing lease mutation
attempt is one create of `40-80` for `[40, 80)`. Initialization succeeds
with complete, disjoint coverage. With durable progress, [reject the
gap][lock-writes] without proposing any create.

### 5.3 Acquisition eligibility

<a id="acquisition-eligibility"></a>

**Setup.** Use a validated logical `Lease`, an explicit UTC `now` and a
`90s` expiration interval.

**Action.** Evaluate [eligibility][eligibility] for each row, including
a stored name matching the worker's, with no prior observation.

**Verify.** A positive result permits a claim attempt only.

| Stored owner | UTC `now` relative to the stored heartbeat `h` | Eligible? |
| --- | --- | --- |
| None | Any time; no heartbeat required | Yes, immediately |
| Named | `h - 1s` (future heartbeat) | No |
| Named | `h + 89s` | No |
| Named | `h + 90s` | No |
| Named | `h + 90s + 1ns` | Yes, even on first discovery |

Locally tracked IDs are excluded from [discovery](#42-supervisor-lease-discovery).
Missing or malformed heartbeats on owned leases are invalid records,
not evidence of expiration.

### 5.5 Unsupported starting positions

**Setup.** Configure the SDK builder for `AllVersionsAndDeletes` with
otherwise valid settings. Record any service requests.

**Action.** Call `build()` separately with `Beginning` and `PointInTime`
as the [starting position][positions].

**Verify.** Both builds fail locally with `400 BadRequest`. Neither
makes a service request.

[design]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md
[alerts]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#102-processor-alerts
[cosspec]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0033-cosmos-spec-tests.md
[capabilities]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0033-cosmos-spec-tests.md#capabilities
[guarantees]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#22-non-functional-requirements-and-guarantees
[positions]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#61-determining-the-read-position
[reads]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#62-reading-changes
[delivery]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#63-delivering-a-batch
[policies]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#65-checkpoint-policies
[abandonment]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#64-acknowledgement-and-abandonment
[topology]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#8-topology-changes
[scheduling]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#7-scheduling-and-backpressure
[cancellation]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#156-cancellation-and-task-completion
[lease]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#112-lease
[period]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#113-lease-ownership
[resume]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#43-resuming-an-existing-workload
[restart]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#94-restart-and-crash-recovery
[discovery]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#51-discovery
[shutdown-result]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#93-shutdown-outcomes
[conflicts]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#164-occ-conflict-resolution
[intervals]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#165-scheduling-intervals-and-replay-delays
[initialization]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#42-initializing-a-new-workload
[loss]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#56-lease-ownership-loss
[validation]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#143-lease-store-interface
[validation-start]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#41-workload-identity
[validation-monitor]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#101-workload-monitoring
[container]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#147-cosmos-db-provider
[identity]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#41-workload-identity
[lock-writes]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#bootstrap-safety-rules
[coverage]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#coverage-planning
[eligibility]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#52-acquisition-and-stealing
[split]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#82-partition-splits
[split-recovery]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#84-interrupted-split-recovery
[abnormal]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#abnormal-task-termination
[completion]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#completion-guarantees
[shutdown]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#92-operations-in-progress-during-shutdown
[renewal]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#53-heartbeating
[retry]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#162-lease-store-operation-timeouts-and-retries
[release]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#55-release
[checkpoint]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#54-checkpointing
[replay]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#66-feed-replay
