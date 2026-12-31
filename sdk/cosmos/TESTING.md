# Writing Azure Cosmos DB tests in Rust

## Name the outcome and the condition

Use `snake_case`. Name the operation, what should happen and the condition
that matters. A reader should understand the failure from the test name.

```rust
// ❌ BAD: Which operation failed? Was a retry expected?
async fn test_429() { /* ... */ }

// ✅ GOOD: The name tells you what the SDK should do after throttling.
async fn throttled_read_is_retried() { /* ... */ }
```

## Structure one story: Setup → Action → Verify

Keep the deciding inputs, the call under test and the expected outcome
together. Use blank lines to separate phases. The labels below are optional.

```rust
// ❌ BAD: The helper hides both the fault and the expected outcome.
assert!(run_read_case("item-11", true, 2).await?);
```

**✅ GOOD:** Two throttled attempts explain why one read should issue
three requests. The seeded item is an independent expectation.
From `cosspec/tests/spec/resilience.rs`:

```rust
use cosspec::{
    assert_http_count,
    faults::{self, Op},
    spec_test,
    testdata::Item,
    HttpTap, SharedContainer, SpecResult,
};

/// A throttled point read retries and returns the stored item.
#[spec_test]
pub async fn throttled_read_is_retried(
    #[profile(basic_items)] container: SharedContainer,
    tap: HttpTap,
) -> SpecResult {
    // Setup
    let throttled_twice = faults::throttle(Op::ReadItem).times(2);
    let client = container.client_with_faults([throttled_twice]).await?;
    let expected = container.dataset().get("item-11");

    // Action
    let response = client
        .read_item(expected.partition_key(), &expected.id, None)
        .await?;

    // Verify
    assert_eq!(response.into_model::<Item>()?, expected);
    assert_http_count!(tap, "ReadItem", 3);
    Ok(())
}
```

## When to introduce a utility

**Keep the decision inline.** Repeat a simple SDK call rather than hide
the operation, option, fault, deadline or expected result. Don't mirror
the Change Feed Processor (CFP) builder in a test fixture.

**Extract the mechanics.** Share provisioning, recording and cleanup.
Even a one-use helper can be worthwhile if it hides a complex task such
as finding a key for each physical partition with a bounded search.

```rust
// ❌ BAD: The reader must open the helper to discover what was written.
prepare_scenario(&source, 10, true).await?;

// ✅ GOOD: The test chooses ten pending orders per partition.
let keys = partition_keys(source.client()).await?;
let pending = wave(&keys, "pending", 10);
insert(source.client(), &pending).await?;
```

**Name and place it by task.** Reuse an existing utility first. Otherwise
start with a private function beside its caller. Move it to the nearest
shared test module when other tests need it. Prefer `wait_for_checkpoint`
over `check_worker`: take a lease ID and deadline, return the observed
position and let the test compare it with the expected position.

### Name states instead of encoding them in flags

```rust
// ❌ BAD: Is the lease absent or unowned? What does true select?
ownership_loss(Some(None));
failed_replace(Op::Replace, 6, Some(true), "e1");

// ✅ GOOD: Set the lease state directly in the recording store.
store.seed_unowned(A, "C100");

// ✅ GOOD: In the retry case, make the fault and attempt limit visible.
for _ in 0..6 {
    let rejection = LeaseStoreError::transient("rejected").with_write_not_applied();
    store.script(Op::Replace, A, Action::Fail(rejection));
}
```

If a helper needs several states, use names like `Missing` and `Unowned`
instead of nested `Option` values. Keep ordinary SDK defaults like `None`
in `read_item`. A table works for a pure decision when each row shows
the input and expected answer. Separate tests when a macro or branch
would hide distinct failures, such as rejection before commit versus a
lost response afterward.

## Verify what matters to the caller

```rust
// ❌ BAD: One duplicate could hide a missing item.
assert_eq!(items.len(), expected.len());

// ✅ GOOD: An ordered query must return the full seeded sequence.
assert_eq!(items, expected, "wrong query results after split and resume");
```

Match the assertion to the guarantee. For CFP delivery from `Beginning`,
billing needs every original order intact, not a specific callback count.
Compare successful deliveries with confirmed writes by `(pk, id)` and
contents. Allow valid redelivery but check every copy. Reject unexpected
orders and empty callbacks. A failed callback doesn't count as success.
Use multiple partitions by default and deterministic key placement.
Use ranges for setup and diagnosis, not as order identities.

Check prohibited effects too. If validation fails, verify that no write
was attempted. Record attempts, commits and responses separately when a
write's outcome can be unknown.

## Wait for evidence and clean up

```rust
// ❌ BAD: Elapsed time doesn't prove the handler has started.
tokio::time::sleep(Duration::from_secs(1)).await;

// ✅ GOOD: The handler signals entry with notify_one() before blocking.
tokio::time::timeout(WAIT, entered.notified())
    .await
    .expect("billing handler never entered the blocked batch");
```

Scope the signal and records to this run. Bound waits and searches.
Use a gate for races and a controlled clock for deadlines. Report the
missing event, relevant safe IDs and expected versus observed state.
Don't log documents, secrets or raw tokens.

Register bounded cleanup before starting work. On success, error, timeout
or unwinding panic, open gates, stop workers, cancel and join test tasks,
then remove resources. Keep mutable state private to the test. Report
cleanup errors without masking the original failure.

## Choose the layer that proves the outcome

| Layer | Executable example | What proves the behavior |
| --- | --- | --- |
| Unit | [`timeout_drops_unfinished_work`][unit] in `azure_data_cosmos_driver/src/timeout.rs` | Advance the clock and observe the unfinished future being dropped, not just a timeout error. |
| Integration | [`offlining_the_write_region_fails_over`][integration] in `azure_data_cosmos_driver/tests/in_memory_emulator_tests/region_online_offline.rs` | Take the write region offline. A surviving region reports the promoted writer and no longer advertises the old region. |
| End to end | [`continuation_survives_split`][e2e] in `cosspec/tests/spec/query.rs` | Confirm a real split, resume the query and compare the combined pages with the original ordered dataset. |

For `cosspec` resources, attributes and backend capabilities, see
[Writing and reviewing spec tests][spec-tests].

## Review a test batch

A readability refactor preserves inputs, fault timing, actions,
observations and pass/fail conditions. Get separate review and agreement
**before** changing a scenario, removing coverage or changing an expectation.

### Before requesting independent review

The author completes these steps for each meaningful batch:

1. Establish the named baseline. Record existing failures and the
   scenario each changed test is meant to prove.
2. Justify each new or changed abstraction. Inline trivial wrappers,
   remove hidden choices and share only mechanics that clarify the test.
3. Show that representative tests detect the intended defect. Start with
   a passing case, inject a controlled fault or make an isolated reversible
   change, and check that the right assertion fails for the right reason.
   Restore the original behavior, verify no probe edits remain and rerun
   the case to confirm it passes. Report any limits on this evidence.
4. Read the full changed test diff, including new files, helpers, macros
   and affected callers. Look for mechanical duplication, opaque inputs,
   misleading observations and unrelated assertions. Use the checklist below.
5. Fix findings, reread the revised diff and repeat affected checks until
   clean. Repeat a probe if a change affects what it demonstrated.

Only then ask someone who didn't write the tests to review the corrected
revision against the scenario and guide, without relying on the author's
explanation. An earlier review doesn't cover later corrections. Fix
findings and obtain a recheck before handoff.

### Readability checklist

- [ ] Can I name the outcome and condition from the test name?
- [ ] Are setup, direct action and verification visible without opening a utility?
- [ ] Would an independent expectation catch a plausible defect or forbidden effect?
- [ ] Would the test still make sense after a refactor that preserves the contract?
- [ ] Are waits bounded, failures useful and cleanup safe even on failure?

Report `file:line`, impact and correction. If an independent reviewer is
unavailable, apply this checklist and label the result **self-review**,
noting the remaining gap.

[unit]: https://github.com/search?q=repo%3AAzure%2Fazure-sdk-for-rust+path%3Asdk%2Fcosmos%2F+%22fn+timeout_drops_unfinished_work%22&type=code
[integration]: https://github.com/search?q=repo%3AAzure%2Fazure-sdk-for-rust+path%3Asdk%2Fcosmos%2F+%22fn+offlining_the_write_region_fails_over%22&type=code
[e2e]: https://github.com/search?q=repo%3AAzure%2Fazure-sdk-for-rust+path%3Asdk%2Fcosmos%2F+%22fn+continuation_survives_split%22&type=code
[spec-tests]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/SpecTests.md
