---
name: test-readability-review
description: Review Rust Cosmos DB test readability and scenario fidelity under sdk/cosmos. Use after a meaningful batch of unit, integration or end-to-end test or fixture changes, or when asked to review Cosmos Rust tests.
---

# Review Rust Cosmos tests

Review without editing. Use the current checkout, not a published copy
of the guide or the author's explanation of what the tests prove.

For independent review, first confirm the author completed **Before
requesting independent review** in `sdk/cosmos/TESTING.md` for this
revision. If not, return the batch for those checks. Review the corrected
revision afresh, even if an earlier pass already ran.

1. Establish the scope. Use the requested files, diff or revision range.
   For local changes include staged, unstaged and untracked tests, inline
   test modules and affected callers of shared fixtures. Stay under
   `sdk/cosmos`. Identify removed cases as well as additions.
2. Read `sdk/cosmos/AGENTS.md` and `sdk/cosmos/TESTING.md` from the
   checkout. Apply the guide's **Readability checklist**. Read the relevant
   approved scenario and design or public API contract. For `cosspec`,
   also read `sdk/cosmos/docs/SpecTests.md` and the local instructions.
   If a required source is missing or conflicts with another, report the
   gap instead of inferring intent from production behavior.
3. Read each test before its helpers. State the outcome and a defect that
   should make it fail. Trace setup through assertions and cleanup, then
   inspect helpers, macros and before/after versions to check that reading.
   Compare actual evidence with the agreed scenario. Treat tokens such as
   `None`, booleans, sleeps and waits as prompts to inspect context, not
   violations by themselves. Flag a concrete hidden decision or unreliable
   observation, not a pattern match.
4. Separate readability fixes from changes to scenarios, expectations or
   coverage. Send the latter for explicit review before implementation.
   Do not weaken an assertion or treat a passing run as proof of readability.

## Report and recheck

State **independent review** only if the reviewer did not author the
changes. Otherwise label it **self-review** and note the missing independent
review. Name the scope and scenario reviewed.

- Give each finding as `file:line` (test name), what is obscured or could
  pass incorrectly, why it matters and the smallest concrete correction.
- Decide **ready**, **needs changes** or **needs scenario review**.
  List remaining gaps, including evidence not checked. If there are no
  findings, say so without inventing style changes.
- Require the author to correct findings and have the revised diff and
  affected callers rechecked against the same guide and scenario. Keep
  unresolved findings open; don't mark an unseen revision ready.
