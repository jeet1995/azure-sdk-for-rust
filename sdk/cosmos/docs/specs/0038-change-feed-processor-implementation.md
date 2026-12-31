# Azure Cosmos DB Change Feed Processor Implementation

Follow one batch of orders from the change feed to a durable checkpoint.
[0034][design] defines Change Feed Processor (CFP) behavior, the companion
ADR defines the public API and [0035][tests] defines the tests. The examples
use the single-worker SDK signatures and illustrate implementation choices,
not a complete program.

1. [One processor run](#1-one-processor-run)
2. [Code and state ownership](#2-code-and-state-ownership)
3. [Rust implementation conventions](#3-rust-implementation-conventions)
4. [Startup and lease acquisition](#4-startup-and-lease-acquisition)
5. [Processing one batch](#5-processing-one-batch)
6. [Saving progress and renewing leases](#6-saving-progress-and-renewing-leases)
7. [Splits and merges](#7-splits-and-merges)
8. [Shutdown and recovery](#8-shutdown-and-recovery)
9. [Monitoring and alerts](#9-monitoring-and-alerts)

## 1. One processor run

<a id="1-customer-experience"></a>
<a id="6-cross-component-execution"></a>

The `billing` workload reads existing orders and keeps up with new ones.
The application supplies two container clients, `bill_orders` and a
shutdown signal.

```rust ignore
use azure_data_cosmos::{
    change_feed::{ChangeFeedCheckpointPolicy, ChangeFeedProcessor, LeaseStoreOptions},
    options::{ChangeFeedMode, ChangeFeedStartFrom},
};

let processor = ChangeFeedProcessor::<Order>::builder(
    orders,
    LeaseStoreOptions::cosmos_db(leases),
    "billing",
    "worker-01",
    ChangeFeedMode::LatestVersion,
    |ctx, items| async move {
        bill_orders(ctx.lease_token(), ctx.diagnostics(), items).await
    },
)
.with_start_from(ChangeFeedStartFrom::Beginning)
.with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
.build()?;

processor.start().await?;
shutdown.await;
processor.stop().await?;
```

**Start.** `start()` asks the driver to initialize `billing`. The supervisor
discovers lease `-80`, covering `["", "80")`. Once the claim is confirmed,
the lease actor starts its partition processor. The SDK can pull batches
without waiting for every lease to be claimed.

**Process.** The first page ends at `C120`, a label for an opaque
continuation. The driver keeps `C120`. The SDK decodes the orders and
calls `bill_orders` while the actor remains free to renew `-80`.

**Save progress.** When `bill_orders` succeeds, the SDK calls `ack()`.
Acknowledgement alone does not prove persistence. With `Eager`, the
partition processor asks the actor to save `C120` and reads ahead only
after confirmation. A recoverable checkpoint failure leads to replay.

**Stop.** When the shutdown signal arrives, `stop()` closes admission to
new work. The worker cancels processing and waits for local tasks to
finish. It does not release `-80` or flush pending progress.

## 2. Code and state ownership

<a id="2-code-organization"></a>
<a id="1-sdk-and-driver-boundaries"></a>

The SDK owns application types and callbacks. The driver passes raw items
to the SDK and never interprets `Order`. The SDK depends on the driver,
never the reverse.

Use `src/change_feed_processor/` in both crates. Keep the feature
`unstable_change_feed_processor` off by default. The trees show selected
exports through the existing public paths, not the full API (see ADR
§§7–8). Private module names do not change caller imports.

```text
azure_data_cosmos/src/change_feed_processor/ → azure_data_cosmos::change_feed
  processor.rs                export ChangeFeedProcessorBuilder<T>, ChangeFeedProcessor<T>; lifecycle and dispatch
  alert.rs                    export ChangeFeedProcessorAlert; owned handler input
  batch_handling.rs           export ChangeFeedHandlerContext, ChangeFeedCheckpointPolicy
  change_feed_diagnostics.rs  private ObservingChangeFeedSource; forward source read diagnostics
  lease_store.rs              export LeaseStoreOptions, ChangeFeedLeaseStore; private driver adapter
  workload_monitor.rs         export ChangeFeedProcessorMonitor; SDK views of durable progress
```

```text
azure_data_cosmos_driver/src/change_feed_processor/ → azure_data_cosmos_driver::change_feed::processor
  config.rs               export ChangeFeedProcessorConfig; settings, status and structured logging
  alerts.rs               private per-run queue and compact records
  lease_store.rs          export ChangeFeedLeaseStore; provider contract
  cosmos_lease_store.rs   export CosmosDbLeaseStore; Cosmos DB storage
  lease_store_records.rs  export ChangeFeedProcessorMode; workload identity and record validation
  lease_persistence.rs    private claim, renewal, checkpoint and release operations
  workload_bootstrap.rs   private Bootstrapper; initialize the workload and plan coverage
  lease_supervisor.rs     export DriverProcessorRuntime; private SupervisorActor for discovery and actor tracking
  lease_actor.rs          private LeaseActorFactory, LeaseActor, LeaseActorHandle, LeaseHandle; one ownership period
  partition_processor.rs  private PartitionProcessor; polling and accepted progress
  change_feed_source.rs   export ChangeFeedSource; read-only feed and routing access
  batch_delivery.rs       export ReadyBatch, BatchAckHandle; delivery and resolution
  topology_recovery.rs    private TopologyCoordinator; remap ranges and recover splits
  workload_monitor.rs     export DriverProcessorMonitor; read-only lag probes
```

The lifetime of a value determines where to keep it. The partition
processor requests lease mutations through its actor; it has no direct
lease store access.

| Lifetime | Owner | State |
| --- | --- | --- |
| Across restarts | Lease store | Workload marker and persisted leases, including durable checkpoints |
| One run | SDK processor and driver runtime | SDK dispatch and callbacks; driver startup, cancellation and task completion |
| One run | Supervisor | Discovery schedule, actor registry and shared polling capacity |
| One ownership period | Lease actor | `OwnedLease`, ownership signal and renewal schedule |
| One ownership period | Partition processor | Read position, pending progress and poll schedule |
| Delivery to resolution or drop | SDK-held batch handle | One reply and the polling permit, even if the ownership period ends first |

## 3. Rust implementation conventions

<a id="3-implementation-conventions"></a>
<a id="7-implementation-style"></a>

Before adding an abstraction, ask: **What invariant does it enforce, or
what complexity does it remove?** The names and representations below
illustrate those choices.

**Compose by responsibility.** Group related functions in a module. Use a
struct to hold related state, protect an invariant or borrow a focused set
of dependencies. Introduce a trait only where behavior varies, as it does
across lease store providers. Keep helpers private; `pub(super)` is enough
for sibling modules under the same parent.

**Separate decisions from I/O.** Keep decisions such as coverage,
eligibility and when to checkpoint pure. Extract focused async functions
for storage operations. Keep scheduling and state transitions with the
task that owns them. Share record validation, not a manager driven by
operation flags. A real boundary justifies a helper, not a line limit.

**Give each caller only what it needs.** The supervisor uses
`LeaseActorHandle` to cancel the actor and observe completion. The
partition processor uses `LeaseHandle` to check ownership and request
mutations for the current ownership period of `-80`, not a later one.

**Distinguish commands, decisions and outcomes.** One private `LeaseCommand`
enum can carry `checkpoint`, `begin_split` and `retire` requests without
parallel request and action types. For example, the caller requests a
checkpoint. The actor decides whether to start the write and replies
with `CheckpointOutcome::Persisted` only on confirmation. Use enums to
express mutually exclusive cases or rule out invalid combinations, not
to duplicate lifecycle state.

**Own state once.** Keep one authoritative representation of each mutable
fact. Use private constructors for `OwnedLease` and `DurableCheckpoint`.
Construct `OwnedLease` only after confirming the claim for that lease,
then move it into its lease actor. A `candidate` becomes a
`durable_checkpoint` only after confirmation for that lease. Even if
`C120` is durable for `-80`, a position derived from it for a child remains
a candidate until confirmed for that child.

**Choose when to move or borrow.** Let `ack(self)` and `abandon(self)`
consume the batch handle so the caller cannot do both. Borrow a candidate
for one write. Clone a value only when two owners need independent copies;
use `Arc::clone` for shared dependencies. Consume raw buffers during decode
so a slow callback does not retain them.

**Tie work to its owning task.** Track child tasks through cancellation and
completion. Separate the cost paid for every active lease from the cost of
one recovery attempt. Run stateless topology recovery inside the
`PartitionProcessor` task. Borrow only the dependencies needed for the
attempt and let the lease actor serialize parent mutations. This avoids
keeping a separate recovery task and queue for every lease.

Check the effective [queue bound][requests] across all senders. For
example, bounded `futures::channel::mpsc` adds one slot per sender to the
configured buffer, so cloning a sender changes the capacity.

**Name values by role.** `lease_id` identifies a lease, `continuation_token`
resumes a feed, `listing_cursor` resumes a listing and `concurrency_token`
guards one record version. Persist `heartbeat_at` in UTC; schedule from the
monotonic `write_started_at`. Name endpoints for the event they carry,
such as `ack_completed`, not `tx`.

**Lead action names with a verb.** Name the business operation, as in
`create_processing_lease` and `publish_initialization_marker`. Use
`supervisor_actor` and `lease_actor`, not `actor`. Keep those roles
consistent in `register_lease_actor` and `handle_lease_actor_completion`.
When the receiver already names the role, keep `LeaseActor::run` short.

**Preserve the reason for a decision.** Use `?` to propagate an error
unchanged and `match` when results need different actions. Preserve the
cause and operation context before introducing new error types. Use
`azure_core` async abstractions by default. The task, timer, queue and
reply syntax below does not prescribe a runtime or channel implementation.

## 4. Startup and lease acquisition

<a id="4-sdk-implementation"></a>

Before processing orders, establish that `billing` covers the source
and that this worker owns the lease it will read.

### 4.1 Build the processor and start the runtime

<a id="41-builder-and-lifecycle"></a>

`processor.rs` collects the source first, then the store, names, mode
and typed handler. `build()` validates locally without I/O. For example,
reject discovery intervals below `1s` or too large for the monotonic clock.
Translate `with_start_from`, checkpoint policy and lease timing settings
into driver configuration. Keep the batch handler and optional alert handler
in the SDK.

`ChangeFeedProcessor<T>::start()` starts the driver before launching the
tracked dispatch task. Share the runtime and handler with that task:

```rust ignore
self.runtime.start().await?;
let runtime = Arc::clone(&self.runtime);
let handler = Arc::clone(&self.change_feed_handler);
```

<a id="5-driver-implementation"></a>
<a id="51-runtime"></a>

`DriverProcessorRuntime::start()` in `lease_supervisor.rs` owns startup and the
lifetime of the run. A failed bootstrap propagates before any actor starts.
On success, move the source to the factory and the workload identity to
the supervisor. They share a store, not a lease list.

```rust ignore
let BootstrappedWorkload { workload_identity, container } =
    self.initializer.bootstrap(&bootstrap_config, &cancellation).await?;
let lease_actor_factory = LeaseActorFactory::new(container, Arc::clone(&store), source);
let supervisor_actor = SupervisorActor::new(workload_identity, store, lease_actor_factory, poll_capacity);
```

Start the supervisor only while admission remains open. Startup does not
wait for the first page.

### 4.2 Adapt and validate the lease store

<a id="43-custom-store-adapter"></a>

`lease_store.rs` maps the SDK's `LeaseStoreOptions::Custom` to the driver
trait. Convert the borrowed `(workload_key, id)` together, not two
independent IDs. Forward cancellation, remaining time and write conditions.
Translate [provider outcomes][store] without losing write certainty, retry
hints or the underlying cause. Do not expose driver models through the SDK.

<a id="52-lease-store-and-persistence"></a>
<a id="2-store-boundary"></a>
<a id="1-lease-store-validation-during-bootstrap-and-monitoring"></a>

`ChangeFeedLeaseStore` stores opaque bytes. Await `validate()` on every
start and before each monitor operation, even with a cached identity.
Propagate failure before reading `.info`. The default hook does
nothing; custom providers may perform I/O. For [Cosmos DB][cosmos], reuse
`defaultTtl` and the partition key definition from the lease container
reference only if they are known to be current. Otherwise obtain current
settings. A cached source identity says nothing about lease metadata freshness.

<a id="2-lease-store-documents"></a>

`lease_store_records.rs` derives the workload key from `WorkloadIdentity`. The
logical ID selects the [payload schema][records]: `.info`, `.lock` or a
canonical range ID. Keep IDs, type tags and optimistic concurrency control
(OCC) tokens out of the payload. Validate keys, tokens, mode, timestamps,
bounds and required owner heartbeats on both reads and listings. Only a
confirmed missing item means absence.

### 4.3 Initialize the workload

<a id="53-bootstrap"></a>
<a id="3-bootstrap"></a>
<a id="3-bootstrap-lock-acquisition"></a>

`workload_bootstrap.rs` reads the initialization marker, `.info`, after validation.
Fail on a read error, invalid marker or mode mismatch. By default a valid
marker takes the [restart fast path][resume]: skip the lock, routing
lookup, listing and creation.

If the marker is absent or restart verification is enabled, try creating
`.lock` before reading it. On contention, recheck `.info` after each backoff.
Track the first monotonic observation of the current lock token; reset on
change. Attempt takeover only after strictly more than `60s` unchanged.
Only a confirmed create or conditional takeover grants the lock. Never
adopt an uncertain lock write.

Recheck `.info` under the lock. Drive initialization and renewal concurrently
with shared cancellation but separate results. Renew every `15s` using the
latest confirmed lock token. Local [expiry][safety] is `60s` from the
monotonic start of the last confirmed lock write. A transient `NotApplied`
renewal may retry before expiry without extending it. On expiry, loss,
token mismatch, an unknown outcome or terminal renewal failure, cancel
initialization and leave the lock for takeover. Initialization checks
cancellation before writes, not the lock deadline, so a stall can delay
loss detection.

<a id="4-partition-key-range-discovery"></a>

If `.info` is present, never republish it. With restart verification
enabled, verify coverage under the lock. Allow nested split descendants
but reject gaps and partial overlaps. Never fill gaps or repair splits
on this path.

When `.info` remains absent, force-refresh the shared routing map. An
unavailable map is not an empty topology. Propagate lookup errors. Follow
listing cursors even across empty pages. The pure [coverage planner][coverage]
sorts validated leases once by typed bounds and walks the ordered partitions.
Reject overlaps and partial coverage. Propose only whole missing ranges,
and reject any gap if a surviving lease has an owner or checkpoint.

```rust ignore
let missing: Vec<FeedRange> = plan_coverage(&partitions, &leases)?;
for range in missing {
    let document = LeaseDocument::unowned(range, config.feed_mode);
    create_or_confirm(store, &workload_key, &document, cancellation).await?;
}
create_or_confirm(store, &workload_key, &marker_document, cancellation).await?;
```

This example bounds creates by issuing them serially. Only `Created`
confirms a create directly. For `AlreadyExists` or an unknown outcome,
read back and validate the exact planned range or marker while still
active. Preserve existing progress. Publish `.info` last, only while
active. The complete listing plus confirmed creates suffice to establish
full coverage without another listing.

**Terminal failure to create a processing lease.** Stop issuing creates
and retries. Do not attempt to publish `.info`. Return the original
creation failure from `start()`. If other processing lease creates are
already in flight, the worker need not wait for their responses in this
case. Those writes can still commit. Preserve partial records and repeat
the coverage checks on the next attempt.

<a id="5-bootstrap-lock-release"></a>

**Finish initialization.** Stop scheduling renewals and retries. Outside
shutdown, let issued writes settle within their individual budgets, with
only the processing lease exception above. In particular, do not cancel
an already dispatched `.lock` renewal when initialization finishes. Let it
settle within its timeout and the lock deadline. If shutdown starts, stop
waiting for remote confirmation.

Delete `.lock` only if still held with no unresolved lock write. Use
`IfMatch` on the latest confirmed token under a separate budget. Absence
is success. Never refresh the token to retry or delete unconditionally.
Report cleanup errors alongside any original failure.

### 4.4 Discover and claim leases

<a id="54-supervisor"></a>
<a id="4-discovery-and-actor-lifetime"></a>
<a id="6-supervisor-lease-discovery"></a>

The run derives `workload_key` once from the resolved identity and shares
it through `LeaseActorFactory`.
[Discovery][discovery] lists leases immediately without a routing lookup.
Skip `.info`, `.lock` and tracked IDs. The pure [eligibility decision][claim]
allows acquisition of an unowned lease immediately. Steal an owned lease
only when current UTC is strictly past its persisted heartbeat plus the
expiration interval, even if the worker name matches. This is not the
bootstrap lock's token observation rule.

`ObservedLease` keeps a validated listing entry together with its OCC
token. `try_acquire` consumes that observation without another read:

```rust ignore
let lease_id = observed.lease.id.clone();
if !admission.is_open() {
    break;
}
match try_acquire(store.as_ref(), &workload_key, observed, config, clock, shutdown).await {
    Ok(Some((owned, claim_started_at))) if admission.is_open() => {
        let lease_actor_handle = self.lease_actor_factory.start(owned, claim_started_at);
        self.register_lease_actor(lease_id, lease_actor_handle);
    }
    Ok(Some(_)) => break, // Admission closed while the claim was in flight.
    Ok(None) => continue, // Contention.
    Err(error) => report(lease_id, error),
}
```

Serialize claim initiation and, separately, post-claim registration with
shutdown. The checks illustrate those boundaries, not a lock held across
I/O. End the scan on closure, including between pages. Never process,
renew or release a late claim. A failed page ends only that scan. Schedule
the next scan from completion. Only `LeaseExit::LeaseRetired` brings
discovery forward, after any running scan finishes and never during shutdown.

Track [cancellation and completion][actor] by ID, not a copy of the lease.
Observe each completion once. Keep the ID registered until both tasks have
terminated and cleanup finishes. A failed join or missing result is abnormal
termination, not a clean `LeaseExit::Ended`.

### 4.5 Start one actor for the confirmed claim

<a id="55-lease-actor"></a>

`LeaseActorFactory::start` moves `OwnedLease` into one actor. The supervisor
can see its handle but not the actor's mutable state. The key fields are:

```rust ignore
pub(super) struct LeaseActorHandle {
    pub(super) cancellation: CancellationSource,
    pub(super) completion: LeaseActorCompletion,
}

struct LeaseActor {
    run: Arc<LeaseActorFactory>,
    owned: OwnedLease,
    ownership: Arc<AtomicBool>,
    next_renewal_at: Instant,
}
```

Set `next_renewal_at` from `claim_started_at + renew_interval`. The actor
alone publishes [ownership][ownership] before starting the partition task.
Give the task the lease ID, range, shared source and polling pool, but
only a handle to this ownership period. `LeaseHandle::is_owned()` reads
the actor's flag. Cancellation wakes waits independently of that flag.
The processor and recovery borrow the same command sender. With
`mpsc::channel(0)`, its reserved slot buffers one request.
`async move` transfers its inputs, not the actor's `OwnedLease`.

```rust ignore
let initial_checkpoint = lease_actor.owned.lease().checkpoint.clone();
let partition_task = azure_core::async_runtime::get_async_runtime().spawn(Box::pin(async move {
    let partition_processor = PartitionProcessor::new(
        &run, id, range, lease_handle, initial_checkpoint, cancellation,
    );
    let result = partition_processor.run().await;
    processor_completed.send(result);
}));
```

## 5. Processing one batch

Send the orders to the SDK but keep `C120` in the driver so the handler
cannot advance the read position itself.

### 5.1 Poll the lease's feed range

<a id="56-partition-processor"></a>
<a id="5-processing-and-persistence"></a>

In `PartitionProcessor::run`, initialize `position` once from `initial_checkpoint`.
For `-80` it starts as `None`, so `Beginning` applies. After obtaining
a [permit][polling], recheck ownership and cancellation before each read.
Classify the [read result][reads] rather than propagating every failure
out of `run`:

```rust ignore
let read = source.poll_range(
    &container, &feed_range, config.feed_mode, &config.start_from,
    position.as_deref(), config.max_item_count,
).await;
```

| Result | Next action |
| --- | --- |
| Valid nonempty page | Keep the continuation in the partition task. Transfer the same permit with the [batch](#52-hand-the-batch-to-the-sdk). |
| Empty `200` or `304` | Return capacity immediately. Skip the handler, apply the policy to any progress and measure idle time from read completion. |
| Topology signal, such as `410/1002` | Return capacity before [recovery](#7-splits-and-merges). |
| Malformed success, including a missing, blank, invalid or wrong-range continuation | Return capacity, report the error, discard pending progress and end only this lease's processing. Attempt one release if eligible. |
| Ordinary failure or timeout | Return capacity. If retries are exhausted or ineligible, report the failure and poll again from the same position after `feed_poll_delay`. |

Keep the permit during driver-internal retries. For [CFP read retries][source-retry],
allow six attempts total with six seconds **per attempt**. Only `429` or
`5xx` with a positive `Retry-After` qualifies. Wait the full hint without
a permit or queued request, rejoin the FIFO queue and recheck eligibility
at the same position. Item decoding failure on a valid page abandons the
batch; it is not a malformed feed response.

### 5.2 Hand the batch to the SDK

<a id="57-batch-delivery-and-acknowledgement"></a>

`batch_delivery.rs` pairs a one-use handle with a reply for this ownership period.
Only the validated nonempty branch reaches this handoff. The partition
task retains the validated continuation and rechecks admission and
ownership before delivery.

```rust ignore
let (ack_handle, resolution) = BatchAckHandle::pair(permit, clock.clone());
let batch = ReadyBatch {
    lease_token: lease_id.to_string(),
    items: page.items,
    diagnostics: page.diagnostics,
    ack_handle,
};
select! {
    _ = &mut period_ended => break,
    sent = ready.send(batch) => sent?,
}
```

`lease_token` is the [logical lease ID][batch], not an OCC token. On loss
or stop, wake both send and resolution waits. Invalidate undelivered
batches, including any already queued, and return their permits immediately.
Do not wait for an SDK pull. Once the SDK owns the batch, its handle keeps
the permit until resolution or drop, even if the partition task exits.
Dropping an unresolved handle abandons the batch. A late `ack()` must
finish harmlessly if its receiver is gone, return capacity exactly once
and never advance a later ownership period.

### 5.3 Decode the orders and invoke the handler

<a id="42-dispatch-and-acknowledgement"></a>

`processor.rs` pulls one nonempty batch at a time. `next_batch()` waits
for ready work while running and returns `None` when stopped. The context
exposes only `lease_token()` and source-read `diagnostics()`. The excerpt
shows ordinary results; the SDK also isolates panics as described below.

```rust ignore
while let Some(batch) = runtime.next_batch().await {
    let ctx = ChangeFeedHandlerContext::new(batch.lease_token, batch.diagnostics);
    let decoded = batch.items.into_iter()
        .map(|bytes| serde_json::from_slice::<ChangeFeedItem<T>>(&bytes))
        .collect::<std::result::Result<Vec<_>, _>>();
    let items = match decoded {
        Ok(items) => items,
        Err(error) => {
            report_decode_failure(error);
            batch.ack_handle.abandon();
            continue;
        }
    };
    // Only the branch admitted for this batch's original ownership period.
    match handler(ctx, items).await {
        Ok(()) => batch.ack_handle.ack().await,
        Err(error) => {
            report(error);
            batch.ack_handle.abandon();
        }
    }
}
```

**Open handoff.** After decoding, immediately before invoking the handler,
admit the callback only if shutdown has not begun and the batch's
[original ownership period][ownership] is still active. Otherwise discard
it without advancing progress. A check before enqueue, the lease ID or
reacquisition of the same ID cannot authorize it. How the driver signals
invalidation to the SDK at this point is unresolved. The excerpt shows
only the admitted branch, not a new context or handle API.

### 5.4 Acknowledge or abandon the whole batch

A decode error skips the handler. Isolate unwinding panics both when
invoking `bill_orders` and when polling its future. Report a decode error,
handler error or isolated handler panic and abandon the batch without
exiting the loop. An unexpected panic that unwinds the dispatch loop,
such as a panic in `Deserialize`, instead [stops the run](#81-stop-the-run).

On shutdown, cancel unfinished callbacks without acknowledging success.
On [ownership loss][loss], an already running callback may finish but
cannot advance progress. Neither outcome authorizes a late acknowledgement
to advance the checkpoint.

**Timing assumption.** The SDK immediately awaits [`ack()`][ack] on handler
success, with no intervening scheduling or reporting. Sample UTC at that
handoff for `processed_at`, send it with `ack_completed` and wait for
resolution of any required checkpoint, not replay. A delayed first poll
cannot recover the callback's completion time. Timestamp transport for a
delayed handoff remains open.

## 6. Saving progress and renewing leases

The actor can renew `-80` while `bill_orders` runs. If a checkpoint for
`C120` and a renewal become eligible together, one confirmed checkpoint
can do both jobs.

### 6.1 Serialize mutations on the lease

<a id="8-processing-lease-renewal"></a>

Track `partition_task` and its result instead of awaiting it inline.
The illustrative `next_event` waits on the [request channel][requests],
processor completion, cancellation and the renewal deadline. Follow
[mutation priority][priority] without preempting an in-flight mutation.
While stopping, wait only for requests and completion.

```rust ignore
let mut stopping = false;
let processor_result = loop {
    let deadline = (!stopping).then_some(lease_actor.next_renewal_at);
    let stop_signal = (!stopping).then_some(&shutdown);
    let event = next_event(
        &mut requests, &mut processor_completion, stop_signal, deadline,
    ).await;
    match event {
        Cancel => stopping = true,
        Request(request) if stopping || !admission.is_open() => request.reply_stopped(),
        Request(CheckpointWrite(candidate, reply)) => {
            let outcome = lease_actor.save_checkpoint(candidate).await;
            reply.send(outcome);
        }
        Request(BeginSplit(reply)) => reply.send(lease_actor.begin_split()),
        Request(Retire(reply)) => reply.send(lease_actor.retire().await),
        RenewalDue if admission.is_open() => lease_actor.renew().await,
        RenewalDue => stopping = true,
        ProcessorFinished(result) => break result,
    }
    if stopping || lease_actor.period_ended() {
        stopping = true;
        processor_cancel.cancel();
    }
};
```

Selecting an event does not authorize I/O. Serialize each new mutation's
initiation with admission closure, including a queued parent delete.
Include the read and conflict resolution in the same mutation. Different
leases can proceed concurrently. On loss, retirement or terminal failure,
close admission, cancel the processor and answer outstanding requests so
it can exit. [Cleanup](#8-shutdown-and-recovery) depends on how it exited.

### 6.2 Save the checkpoint with a fresh ownership check

`OwnedLease::checkpoint` in `lease_persistence.rs` takes the candidate.
It owns the fresh read, ownership check, conditional replace and
[conflict loop][conflicts]. For `-80`, `key` contains the workload key
and `"-80"`. Start with `conflicts = 0`. Each pass gets separate read
and replace [budgets][retry]: at most six attempts and 30 seconds per
operation, including delays. The read below shows the final result after
any eligible retries:

```rust ignore
let record = match store.read(&read_ctx, key).await {
    Ok(Some(record)) => record,
    Ok(None) => return Ok(None),
    Err(error) => return Err(read_failure(error, conflicts)),
};
let mut document = decode_lease(key, &record, mode)?;
if document.owner.as_ref() != Some(worker) {
    return Ok(None);
}
document.continuation_token = Some(candidate.continuation_token.clone());
document.processed_at = candidate.processed_at;
let heartbeat_at = clock.utc_now();
document.last_heartbeat_at = Some(heartbeat_at);
let payload = serde_json::to_vec(&document)?;
```

`read_failure` preserves the provider error and whether this was the
initial read or a conflict reread. `?` is enough for local decoding and
encoding failures. Neither is a provider rejection.

For each attempt at the same conditional replace, reuse the payload and
OCC token, update the remaining budget and sample monotonic time
immediately before dispatch:

```rust ignore
let write_started_at = clock.now();
let write = store.replace(&write_ctx, key, &record.concurrency_token, &payload).await;
```

Retry only transient, confirmed `NotApplied` failures within the budget.
If it expires during backoff, preserve `NotApplied` and the retry hint.
A dispatched write that times out without confirmation is `Unknown`.
Carry the final result and **that attempt's** start into the conflict loop:

```rust ignore
match write {
    Ok(ReplaceOutcome::Replaced(token)) => {
        self.0 = observed.confirm_replace(token, candidate)?;
        return Ok(Some(write_started_at));
    }
    Ok(ReplaceOutcome::NotFound) => return Ok(None),
    Ok(ReplaceOutcome::ConcurrencyMismatch) if conflicts < 5 => {
        conflicts += 1;
        continue;
    }
    Ok(ReplaceOutcome::ConcurrencyMismatch) => return Err(conflict_limit),
    Err(error) => return Err(replace_failure(error)),
}
```

`confirm_replace` rejects a blank or unchanged token before installing
the checkpoint for this lease. `continue` repeats the **read** with
fresh operation budgets. Allow at most five conflict retries, six pairs
including the first. Never cache the processing lease's OCC token for
later use.

### 6.3 Apply the result and schedule renewal

`save_checkpoint` asks its `OwnedLease` to persist the candidate. Only
the actor updates the renewal schedule after confirmation:

```rust ignore
let result = self.owned.checkpoint(
    run.store.as_ref(), &run.workload_key, &run.config, &run.clock, &run.shutdown, candidate,
).await;
if let Ok(Some(write_started_at)) = result {
    self.next_renewal_at = write_started_at + run.config.lease_renew_interval;
    return CheckpointOutcome::Persisted;
}
```

Report failures and choose the [processing consequence][checkpoint] here,
not in the provider. `Ok(None)` means loss. Exhausted transient initial
reads and confirmed provider rejections permit replay, even for permanent
`NotApplied` writes. A failed conflict reread, exhausted conflicts,
permanent initial read failure or uncertain checkpoint ends processing
for this ownership period. Never resubmit the candidate during cleanup.

`renew` has its own fresh-read conflict loop and changes only the heartbeat.
For either operation, if the successful attempt started at `8s`, a `10s`
renewal is due at `18s`, regardless of when the first attempt began or
what UTC heartbeat was stored. If renewal fails without confirmed loss,
report it, continue processing and schedule from failure completion.
Expiry alone does not end the ownership period.

### 6.4 Choose the next read position

<a id="7-checkpoint-failure-and-feed-replay"></a>

**Scope of the replay example.** The `Eager` loop below assumes a known
replay position or a repeatable start such as `Beginning`. `continuation`
is the validated nonempty page's token, not the replay position. Abandonment
retains the last accepted position. Recoverable checkpoint failure uses
the last durable position. With neither a usable token nor a repeatable
start, [first-batch replay from `Now`][replay] remains open on **both**
paths. Reapplying `Now` could skip the batch. The restart rule does not
settle same-period replay.

`select!` illustrates cancellation, not a required macro. The
[batch send](#52-hand-the-batch-to-the-sdk) and the wait for resolution
borrow the same `period_ended` signal for ownership loss or shutdown.

```rust ignore
let decision = select! {
    _ = &mut period_ended => break,
    decision = resolution => decision,
};
let Some((callback_completed_at, ack_completed)) = decision else {
    next_poll_at = clock.now() + config.feed_poll_delay;
    continue;
};
let candidate = Checkpoint {
    continuation_token: continuation.clone(),
    processed_at: Some(callback_completed_at),
};
let outcome = lease_handle.checkpoint(candidate).await;
ack_completed.send(());
match outcome {
    CheckpointOutcome::Persisted => position = Some(continuation),
    CheckpointOutcome::Replay { checkpoint, retry_after } => {
        position = checkpoint.map(|saved| saved.into_position().continuation_token);
        next_poll_at = clock.now() + replay_delay(retry_after, config.feed_poll_delay);
    }
    CheckpointOutcome::LeaseOwnershipLost | CheckpointOutcome::Failed
    | CheckpointOutcome::Stopped => break,
}
```

In this `Eager` example only `Persisted` permits reading ahead from `C120`.
On checkpoint replay, discard pending progress, return capacity before
backoff and resume from durable progress when available. Do not retry
just the checkpoint.

With the [`Deferred` policy][policies], persist the first accepted
position immediately if there is no durable continuation. Otherwise accept
progress in memory and check whether a flush is due when accepting progress
and before reading ahead. A required flush waits for confirmation.

## 7. Splits and merges

<a id="58-topology-coordination"></a>

A `410` does not prove that `-80` split. On a [topology signal][topology],
return the permit and call `recover_topology` once inside the processing
task. `TopologyCoordinator::resolve_ranges` forces a routing refresh and
clips overlapping online ranges to `-80`. Retry transient lookup failures
within `30s`. A failed, stale or incomplete lookup or no overlap cannot
establish a change. Preserve the leases and their checkpoints.

**One overlap: remap.** Resume ordinary reads when eligible. Even after
a merge, keep each logical lease, its original range and its checkpoint.
If remaps repeat without a successful page, wait `feed_poll_delay`.

**Multiple overlaps: split.** Request `begin_split()` from the actor.
After outstanding parent mutations settle, the actor rechecks ownership
and admission and fixes the durable starting position. The partition
processor replaces its pending position with `ReadPosition::Splitting`,
so no Deferred flush can advance the parent. `recover_split` creates
only missing children, unowned, with the durable position scoped to each
range and the original `processed_at` if present. Read back and validate
`AlreadyExists` or uncertain creates while recovery is active.

**Interrupted recovery.** Suppose `-40` exists but creating `40-80` was
not applied. While ownership remains valid, resume ordinary polling after
`feed_poll_delay`. After a restart, first confirm a new claim of `-80`.
Recover on a new signal before delivery, not in a private retry loop.
Use a complete validated listing to identify missing coverage. Preserve
existing descendants and their progress. Create `40-80` from the parent's
durable position, never from `-40`.

Do not checkpoint an admitted split parent. Once a child exists or its
create is in flight or uncertain, keep parent progress fixed, including
during the next pre-read Deferred check. Detection when a later merge
hides an incomplete split [remains open][split-return].

**Retire the parent.** Request `retire()` only while admission is open and
durable children cover the parent without gaps or overlaps. The actor
verifies parent ownership before unconditional deletion. Only confirmed
removal or confirmed absence means retirement. An uncertain delete permits
neither retry nor release. Stop parent polling after uncertain deletion,
retirement, loss or shutdown. [Late deletion after reacquisition][retirement]
remains open.

## 8. Shutdown and recovery

`stop()` must confirm that local work has ended. It does not release
processing leases or guarantee that the store committed `C120`.

### 8.1 Stop the run

<a id="6-local-shutdown"></a>

An application call to `stop()` and an unexpected SDK dispatch panic
initiate the same cleanup once for the active run. At the dispatch loop
boundary, catch an unexpected unwinding panic and initiate cancellation
before recording the dispatch failure in safe diagnostics. Signal dispatch completion without
waiting for shutdown from inside dispatch. Do not acknowledge or checkpoint
the failed batch. Cleanup for this run cannot stop a later one.

1. Close admission and cancel dispatch, outstanding calls and scheduled
   waits. Do not drain undelivered batches, accept late pages or start
   checkpoints, retries or new split work.
2. Signal every tracked actor before waiting for any actor to finish.
   Each actor cancels its processor and answers queued requests without
   starting work. Discard pending progress and join the processor. Do not
   start a processing lease release read or write. Keep initialization
   lock cleanup separate.
3. The supervisor observes each completion. The SDK cancels any pending
   alert handler future and joins its own loops without draining alerts.
   Leave no detached worker tasks.

If dispatch initiated shutdown, `stop()` awaits that cleanup. It fails
only if [local termination][shutdown] cannot be confirmed, not because of
the panic itself. Report operational failures, uncertain outcomes and
cleanup errors separately and continue cleanup for unaffected leases.

**Supervisor panic.** Keep the actor registry and completion futures
outside the [supervisor loop's unwind boundary][supervisor-panic]. Cancel
cleanup I/O before signalling the run to stop. Join the tracked tasks
without reading or releasing leases. The task that started the run owns
the supervisor join, so cleanup does not depend on a caller awaiting
`stop()`. The SDK observes run cancellation independently of alert
delivery, even without a handler, and cancels dispatch for that generation.

Each in-flight operation observes shutdown. Do not wait for an outstanding
remote write, its budget or split completion. A dispatched write may
still commit. Treat an unconfirmed outcome as unknown, not as rejection
or loss. Do not retry, roll back or issue another write to resolve it.

Keep cleanup tracked even if the caller drops a [lifecycle future][termination].
Dropping the `start()` future requests cancellation. Dropping the `stop()`
future does not cancel cleanup. Dropping the processor requests best-effort
cancellation without blocking I/O or panicking, even after a provider panic.

### 8.2 Isolate a lease task failure

An [abnormal lease task exit][abnormal] affects that lease, not the whole
run. The supervisor keeps the ID registered through cleanup and never
releases the lease on the actor's behalf.

If the actor catches an unwinding panic in its processing loop, it closes
admission, cancels the processor, closes the request channel and joins
the processor. Discard pending progress without checkpointing. After a
successful join, attempt one release only if the run is still active
and eligibility can be confirmed.
Never retry a release that panics. Report the original panic even if
cleanup fails and never resume that processing loop.

If a lease task is aborted, a panic escapes the actor or the partition
processor panics, cancel and join any surviving task. Report the failure
without starting a release or checkpoint. Outside shutdown, let issued
writes settle within their existing timeouts.

### 8.3 Release an eligible lease

<a id="9-processing-lease-release"></a>

[Release][release] applies to an individual lease while the run is active.
Use the run's cancellation signal for both the fresh read and conditional
replace. Shutdown cancels pending release work without waiting for remote
confirmation. Skip release after loss, retirement, a claim never admitted,
uncertain termination or an unresolved parent delete. An unconfirmed
mutation blocks release during panic cleanup.

During normal recovery, an unknown checkpoint outcome alone does not
block release. For example, if the worker tried to save `C120` over `C100`,
preserve whichever position the fresh read returns. Cancel this recovery
if shutdown begins. Never resubmit the candidate.

For every eligible release, verify ownership on a fresh read, clear only
`owner` and conditionally replace with that read's token. Preserve all
other stored fields. Neither checkpoint policy flushes on release. If the
read fails, write nothing. Never retry a release conflict with a newer token.

### 8.4 Restart from stored progress

Callers serialize `start()` and `stop()`. A failed start cleans up before
returning its error and can be retried. After a supervisor panic, wait
for confirmed local termination and an explicit `start()` on the same
instance. Follow [ordinary startup](#4-startup-and-lease-acquisition)
as after a graceful stop or a crash. If the lease still names an owner,
the restarting worker must wait for expiration and confirm a conditional
steal, just like a different worker. A matching name grants no shortcut.

After confirming ownership, use the [stored checkpoint][position] if
available, otherwise the configured start. If `C120` was only pending,
orders may repeat from an earlier checkpoint even after a successful
stop. With no checkpoint, resolving `Now` again can skip changes since
the earlier start. This restart rule does not resolve same-period replay.

## 9. Monitoring and alerts

<a id="9-monitoring-and-notifications"></a>

Monitoring answers how far `billing` has progressed in storage.
Alerts describe individual events during a run.

### 9.1 Estimate lag without starting a worker

<a id="44-monitoring"></a>
<a id="59-monitoring"></a>

`workload_monitor.rs` binds `ChangeFeedProcessorMonitor` to the resolved source,
workload, mode and store without starting a worker or doing I/O. Keep that
identity even if a container with the same name is recreated. `leases()`
and `estimate_lag()` return SDK views of the driver monitor's results.

`DriverProcessorMonitor` [validates the store](#42-adapt-and-validate-the-lease-store)
and reads the marker and leases as bootstrap does, without taking the lock
or writing.
A confirmed absent marker means no entries and zero lag. Warn on gaps or
overlaps. A recorded owner and heartbeat do not prove the worker is running.

Probe from durable checkpoints, not pending positions. Count `1` without
probing a lease that has no checkpoint. Otherwise read at most one item
per lease and sum estimates with saturating `u64` addition. Follow the
[lag rules][monitor] for empty pages and topology signals; never start
split recovery from a probe. Bound empty pages, probe concurrency and
overall elapsed time. The exact limits remain unspecified.

### 9.2 Deliver alerts independently

<a id="92-deliver-notifications-independently"></a>

`billing` must keep processing orders even while the alert handler is
pending. Use the [four event rules][alerts] at the decision sites:

- The lease actor observes a final renewal or checkpoint failure after
  retries and conflict handling, or a confirmed owner-only release.
- The partition processor knows whether abandonment or checkpoint replay
  would resolve `Now` again. Split recovery knows when the coverage plan
  needs new children without a durable starting position.

Keep status and safe structured logs independent of alerts, including
acquisition, loss and ordinary errors. Store only compact typed records
with occurrence time in the run's single 64-entry queue. Allocate it only
for an opted-in run. Drop the oldest pending record on overflow and
increment the run's drop count. Do not format JSON on the producer path.

On dequeue, use the resolved source and configured names to build the SDK
alert and serialize only the diagnostic fields. One serial consumer races
delivery against cancellation, including while polling the handler future.
Catch unwinding panics around both construction and polling, log without
the panic payload and continue. Never retry or report a handler failure
through the same queue. Discard the old queue on shutdown; a new run gets
its own queue. No alert changes processing or recovery decisions.

[design]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md
[tests]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0035-change-feed-processor-test-plan.md
[abnormal]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#abnormal-task-termination
[position]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#61-determining-the-read-position
[alerts]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#102-processor-alerts
[store]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#14-lease-store-contract
[monitor]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#101-workload-monitoring
[cosmos]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#147-cosmos-db-provider
[records]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#146-persisted-records
[resume]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#43-resuming-an-existing-workload
[safety]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#44-interrupted-initialization
[coverage]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#coverage-planning
[discovery]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#51-discovery
[claim]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#52-acquisition-and-stealing
[actor]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#132-supervisor--leaseactor
[reads]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#62-reading-changes
[batch]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#115-batch
[ack]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#135-partitionprocessor--host-sdk
[retry]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#162-lease-store-operation-timeouts-and-retries
[conflicts]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#164-occ-conflict-resolution
[checkpoint]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#54-checkpointing
[replay]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#66-feed-replay
[topology]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#8-topology-changes
[release]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#55-release
[shutdown]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#93-shutdown-outcomes
[polling]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#155-polling-capacity
[termination]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#156-cancellation-and-task-completion
[supervisor-panic]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#supervisor-panic
[priority]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#152-lease-mutation-serialization
[ownership]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#153-lease-ownership-publication
[requests]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#154-request-coordination
[policies]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#65-checkpoint-policies
[loss]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#56-lease-ownership-loss
[source-retry]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#163-change-feed-read-timeouts-and-retries
[split-return]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#136-partitionprocessor--topologycoordinator
[retirement]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0034-change-feed-processor.md#137-topologycoordinator--leaseactor
