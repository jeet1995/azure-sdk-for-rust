// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Lease storage contract, cancellation, and driver-side store operation policy.

use crate::{change_feed::processor::panic_payload_message, clock::Clock, timeout::with_timeout};
use async_trait::async_trait;
use azure_core::fmt::SafeDebug;
use futures::{
    channel::oneshot,
    future::{self, Either, FutureExt, Shared},
    pin_mut,
};
use std::{
    any::Any,
    error::Error as StdError,
    fmt,
    future::Future,
    io,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// A single persisted coordination record returned by [`ChangeFeedLeaseStore`].
#[derive(Clone, PartialEq, Eq, SafeDebug)]
#[non_exhaustive]
pub struct LeaseStoreRecord {
    /// Logical record identifier within its workload (for example `.info`, `.lock`, or `<min>-<max>`).
    pub id: String,
    /// Opaque optimistic concurrency token assigned by the backing store.
    pub concurrency_token: String,
    /// Opaque record payload bytes.
    pub payload: Vec<u8>,
}

impl LeaseStoreRecord {
    /// Creates a new lease store record.
    pub fn new(
        id: impl Into<String>,
        concurrency_token: impl Into<String>,
        payload: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            id: id.into(),
            concurrency_token: concurrency_token.into(),
            payload: payload.into(),
        }
    }
}

/// A single page of coordination records returned by [`ChangeFeedLeaseStore::list()`].
#[derive(Clone, Default, PartialEq, Eq, SafeDebug)]
#[non_exhaustive]
pub struct LeaseStoreListPage {
    /// Records returned in this page.
    pub records: Vec<LeaseStoreRecord>,
    /// Continuation token for fetching the next page, or `None` when listing is complete.
    pub continuation: Option<String>,
}

impl LeaseStoreListPage {
    /// Creates a new list page.
    pub fn new(records: Vec<LeaseStoreRecord>, continuation: Option<String>) -> Self {
        Self {
            records,
            continuation,
        }
    }
}

/// Result of an atomic create-if-absent operation on [`ChangeFeedLeaseStore::create()`].
#[derive(Clone, SafeDebug, PartialEq, Eq)]
pub enum CreateOutcome {
    /// The record did not exist and was created with the returned concurrency token.
    Created(String),
    /// A record with the same `(workload_key, id)` already exists; storage was not mutated.
    AlreadyExists,
}

/// Identifies a single record within its workload.
#[derive(Clone, Copy, SafeDebug)]
pub struct LeaseStoreRecordKey<'a> {
    /// Workload that owns the record.
    pub workload_key: &'a str,
    /// Logical record identifier.
    pub id: &'a str,
}

/// Condition the provider enforces when deleting a record.
#[derive(Clone, Copy, SafeDebug)]
pub enum DeleteCondition<'a> {
    /// Delete only if the current version matches this token.
    IfMatch(&'a str),
    /// Delete by key without a version check.
    Unconditional,
}

/// Result of [`ChangeFeedLeaseStore::replace()`].
#[derive(Clone, SafeDebug, PartialEq, Eq)]
pub enum ReplaceOutcome {
    /// The concurrency token matched and the mutation committed.
    Replaced(String),
    /// The record exists with a different concurrency token; storage was not mutated.
    ConcurrencyMismatch,
    /// The record does not exist; storage was not mutated.
    NotFound,
}

/// Cooperative cancellation trigger paired with one or more [`LeaseStoreContext`] instances.
#[derive(Clone, Debug)]
pub(crate) struct CancellationSource {
    inner: Arc<CancellationSourceInner>,
    signal: CancellationSignal,
}

#[derive(Debug)]
struct CancellationSourceInner {
    cancelled: Arc<AtomicBool>,
    sender: Mutex<Option<oneshot::Sender<()>>>,
}

impl Drop for CancellationSourceInner {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Ok(mut guard) = self.sender.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(());
            }
        }
    }
}

impl CancellationSource {
    pub(crate) fn new() -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (tx, rx) = oneshot::channel();
        let signal = CancellationSignal {
            cancelled: Arc::clone(&cancelled),
            waiter: rx.shared(),
        };
        Self {
            inner: Arc::new(CancellationSourceInner {
                cancelled,
                sender: Mutex::new(Some(tx)),
            }),
            signal,
        }
    }

    pub(crate) fn signal(&self) -> CancellationSignal {
        self.signal.clone()
    }

    pub(crate) fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
        if let Ok(mut guard) = self.inner.sender.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(());
            }
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CancellationSignal {
    cancelled: Arc<AtomicBool>,
    waiter: Shared<oneshot::Receiver<()>>,
}

impl CancellationSignal {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) async fn cancelled(&self) {
        let _ = self.waiter.clone().await;
    }
}

pub(super) enum TimedOutcome<T> {
    Completed(T),
    TimedOut,
    Cancelled,
}

pub(super) async fn await_with_timeout_and_cancel<F: Future>(
    fut: F,
    timeout: Duration,
    clock: &Clock,
    cancellation: Option<&CancellationSignal>,
) -> TimedOutcome<F::Output> {
    let timed = with_timeout(timeout, fut, clock.clone());
    let raced = match cancellation {
        Some(signal) => {
            let cancel = signal.cancelled();
            pin_mut!(timed, cancel);
            match future::select(timed, cancel).await {
                Either::Left((res, _)) => res,
                Either::Right(((), _)) => return TimedOutcome::Cancelled,
            }
        }
        None => timed.await,
    };

    match raced {
        Ok(output) => TimedOutcome::Completed(output),
        Err(_) => TimedOutcome::TimedOut,
    }
}

/// Sleeps for `delay` on `clock`, aborting early if `cancellation` triggers.
///
/// Returns `true` if the sleep completed normally, or `false` if cancelled.
pub(super) async fn sleep_or_cancel(
    clock: &Clock,
    delay: Duration,
    cancellation: Option<&CancellationSignal>,
) -> bool {
    if delay.is_zero() {
        return !cancellation.is_some_and(CancellationSignal::is_cancelled);
    }
    let sleep = clock.sleep(delay);
    match cancellation {
        Some(signal) => {
            if signal.is_cancelled() {
                return false;
            }
            let cancel = signal.cancelled();
            pin_mut!(sleep, cancel);
            matches!(future::select(sleep, cancel).await, Either::Left(((), _)))
        }
        None => {
            sleep.await;
            true
        }
    }
}

/// Per-call context passed to every [`ChangeFeedLeaseStore`] method.
///
/// Carries the driver's monotonic deadline hint and cooperative cancellation
/// signal so storage implementations can bound I/O cleanly.
#[derive(Clone, SafeDebug)]
#[non_exhaustive]
pub struct LeaseStoreContext {
    clock: Clock,
    deadline: Option<Instant>,
    cancellation: Option<CancellationSignal>,
}

impl Default for LeaseStoreContext {
    fn default() -> Self {
        Self::background()
    }
}

impl LeaseStoreContext {
    /// Creates a context with no deadline or cancellation signal.
    pub fn background() -> Self {
        Self {
            clock: Clock::default(),
            deadline: None,
            cancellation: None,
        }
    }

    /// Creates a context bounded by `deadline` on `clock` and linked to `cancellation`.
    pub(crate) fn with_deadline(
        clock: Clock,
        deadline: Option<Instant>,
        cancellation: Option<CancellationSignal>,
    ) -> Self {
        Self {
            clock,
            deadline,
            cancellation,
        }
    }

    /// Returns the monotonic deadline for this store call, if one was set.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Returns the remaining monotonic time budget before [`Self::deadline()`], if set.
    pub fn remaining_budget(&self) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(self.clock.now()))
    }

    /// Returns `true` if cooperative cancellation has been signaled for this call.
    pub fn is_cancelled(&self) -> bool {
        self.cancellation
            .as_ref()
            .is_some_and(CancellationSignal::is_cancelled)
    }

    /// Waits until cooperative cancellation is signaled.
    ///
    /// If this context has no cancellation signal attached, this future remains pending.
    pub async fn cancelled(&self) {
        match &self.cancellation {
            Some(signal) => signal.cancelled().await,
            None => futures::future::pending::<()>().await,
        }
    }
}

/// Error returned by a [`ChangeFeedLeaseStore`] implementation.
///
/// Errors are **fail-safe by default**: failed mutations are treated as having
/// an unknown write outcome unless explicitly marked with
/// [`Self::with_write_not_applied()`].
#[derive(Clone)]
pub struct LeaseStoreError {
    transient: bool,
    write_not_applied: bool,
    retry_after: Option<Duration>,
    source: Arc<dyn StdError + Send + Sync + 'static>,
}

impl LeaseStoreError {
    /// Creates a transient store error with an unknown write outcome.
    ///
    /// Reads and list calls may be retried; mutations are not blindly retried
    /// unless [`Self::with_write_not_applied()`] is also set.
    pub fn transient(source: impl Into<Box<dyn StdError + Send + Sync + 'static>>) -> Self {
        Self {
            transient: true,
            write_not_applied: false,
            retry_after: None,
            source: Arc::from(source.into()),
        }
    }

    /// Creates a permanent (non-retryable) store error with an unknown write outcome.
    pub fn permanent(source: impl Into<Box<dyn StdError + Send + Sync + 'static>>) -> Self {
        Self {
            transient: false,
            write_not_applied: false,
            retry_after: None,
            source: Arc::from(source.into()),
        }
    }

    /// Marks this error as proven not to have mutated storage.
    ///
    /// Call this only when the backing store guarantees the write was not
    /// applied (for example HTTP `429`, `449`, `410`, service `503`, pre-send
    /// connection failures, or definitive `400`/`401`/`403`/`413` rejections).
    pub fn with_write_not_applied(mut self) -> Self {
        self.write_not_applied = true;
        self
    }

    /// Attaches a server-supplied retry delay hint (for example from `Retry-After`).
    pub fn with_retry_after(mut self, retry_after: Duration) -> Self {
        self.retry_after = Some(retry_after);
        self
    }

    /// Returns `true` if this failure is transient and eligible for retry.
    pub fn is_transient(&self) -> bool {
        self.transient
    }

    /// Returns `true` if the backing store proved this call did not mutate storage.
    pub fn is_write_not_applied(&self) -> bool {
        self.write_not_applied
    }

    /// Returns the retry delay hint attached to this error, if any.
    pub fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }
}

impl fmt::Display for LeaseStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.source)
    }
}

impl fmt::Debug for LeaseStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LeaseStoreError")
            .field("transient", &self.transient)
            .field("write_not_applied", &self.write_not_applied)
            .field("retry_after", &self.retry_after)
            .finish_non_exhaustive()
    }
}

impl StdError for LeaseStoreError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Pluggable, schema-blind lease storage backend for the Change Feed Processor.
///
/// Implementations must enforce atomic optimistic concurrency control using
/// non-reused `concurrency_token` values for each `(workload_key, id)` record
/// and distinguish confirmed absence (`NotFound`) from token mismatch
/// (`ConcurrencyMismatch`).
#[async_trait]
pub trait ChangeFeedLeaseStore: Send + Sync + 'static {
    /// Validates the provider before bootstrap and monitoring.
    async fn validate(&self, _ctx: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
        Ok(())
    }

    /// Reads one coordination record, returning `Ok(None)` only on confirmed absence.
    async fn read(
        &self,
        ctx: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
    ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError>;

    /// Lists coordination records for `workload_key`, returning at most `limit` records per page.
    async fn list(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        continuation: Option<&str>,
        limit: Option<u32>,
    ) -> Result<LeaseStoreListPage, LeaseStoreError>;

    /// Atomically creates a record only if no record exists for `(workload_key, id)`.
    async fn create(
        &self,
        ctx: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
        payload: &[u8],
    ) -> Result<CreateOutcome, LeaseStoreError>;

    /// Atomically replaces a record only if its concurrency token matches `expected_concurrency_token`.
    async fn replace(
        &self,
        ctx: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
        expected_concurrency_token: &str,
        payload: &[u8],
    ) -> Result<ReplaceOutcome, LeaseStoreError>;

    /// Deletes a record under the supplied condition. Confirmed absence is success.
    /// A token mismatch is a permanent failure with no write applied.
    async fn delete(
        &self,
        ctx: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
        condition: DeleteCondition<'_>,
    ) -> Result<(), LeaseStoreError>;
}

/// Default monotonic per-operation budget for lease-store calls.
pub(super) const LEASE_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum total attempts for a retryable lease-store operation.
const LEASE_OPERATION_MAX_ATTEMPTS: u32 = 6;

/// Default exponential backoff schedule (milliseconds) between lease-store retries.
const LEASE_RETRY_BACKOFF_MS: [u64; 5] = [100, 200, 400, 800, 1600];

#[derive(Clone, Copy)]
enum StoreOperationKind {
    Read,
    Mutation,
}

/// Executes a read-only lease-store operation (`validate`, `read`, `list`)
/// with the unified `30s` monotonic budget and up to 6 retry attempts.
pub(super) async fn execute_lease_store_read<F, Fut, T>(
    operation: &str,
    clock: &Clock,
    cancellation: Option<&CancellationSignal>,
    make_future: F,
) -> Result<T, LeaseStoreError>
where
    F: FnMut(LeaseStoreContext) -> Fut,
    Fut: Future<Output = Result<T, LeaseStoreError>>,
{
    execute_lease_store_op(
        operation,
        StoreOperationKind::Read,
        clock,
        None,
        cancellation,
        make_future,
    )
    .await
}

/// Finishing initialization stops retries. Only shutdown interrupts a dispatched renewal.
pub(super) struct LockRenewal<'a> {
    pub expires_at: Instant,
    pub shutdown: Option<&'a CancellationSignal>,
}

/// Executes a mutation with the `30s` budget capped by lock expiry for renewals.
/// Only proven `NotApplied` errors permit another attempt.
pub(super) async fn execute_lease_store_mutation<F, Fut, T>(
    operation: &str,
    clock: &Clock,
    renewal: Option<LockRenewal<'_>>,
    cancellation: Option<&CancellationSignal>,
    make_future: F,
) -> Result<T, LeaseStoreError>
where
    F: FnMut(LeaseStoreContext) -> Fut,
    Fut: Future<Output = Result<T, LeaseStoreError>>,
{
    execute_lease_store_op(
        operation,
        StoreOperationKind::Mutation,
        clock,
        renewal,
        cancellation,
        make_future,
    )
    .await
}

async fn execute_lease_store_op<F, Fut, T>(
    operation: &str,
    kind: StoreOperationKind,
    clock: &Clock,
    renewal: Option<LockRenewal<'_>>,
    cancellation: Option<&CancellationSignal>,
    mut make_future: F,
) -> Result<T, LeaseStoreError>
where
    F: FnMut(LeaseStoreContext) -> Fut,
    Fut: Future<Output = Result<T, LeaseStoreError>>,
{
    let op_started = clock.now();
    let default_deadline = op_started + LEASE_OPERATION_TIMEOUT;
    let (deadline, cancel_in_flight) = match &renewal {
        Some(lock) => (default_deadline.min(lock.expires_at), lock.shutdown),
        None => (default_deadline, cancellation),
    };

    for attempt in 1..=LEASE_OPERATION_MAX_ATTEMPTS {
        let result = invoke_store_once(
            operation,
            clock,
            deadline,
            cancel_in_flight,
            &mut make_future,
        )
        .await;
        let err = match result {
            Ok(value) => {
                tracing::debug!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.lease_store_op",
                    operation,
                    attempt,
                    duration_ms = clock.now().saturating_duration_since(op_started).as_millis() as u64,
                    outcome = "ok",
                    "lease store operation completed"
                );
                return Ok(value);
            }
            Err(err) => err,
        };

        let retryable = match kind {
            StoreOperationKind::Read => err.is_transient(),
            StoreOperationKind::Mutation => err.is_transient() && err.is_write_not_applied(),
        };

        if !retryable || attempt == LEASE_OPERATION_MAX_ATTEMPTS {
            let outcome = if err.is_write_not_applied() {
                "error_not_applied"
            } else {
                "error_unknown"
            };
            tracing::debug!(
                target: "azure_data_cosmos::change_feed",
                event = "cfp.lease_store_op",
                operation,
                attempt,
                duration_ms = clock.now().saturating_duration_since(op_started).as_millis() as u64,
                is_transient = err.is_transient(),
                write_not_applied = err.is_write_not_applied(),
                outcome,
                "lease store operation failed"
            );
            return Err(err);
        }

        let remaining = deadline.saturating_duration_since(clock.now());
        if remaining.is_zero() {
            // Preserve the confirmed NotApplied error rather than synthesizing an Unknown timeout.
            return Err(err);
        }

        let default_delay = Duration::from_millis(
            LEASE_RETRY_BACKOFF_MS
                .get((attempt - 1) as usize)
                .copied()
                .unwrap_or(1600),
        );
        let wait = err.retry_after().unwrap_or(default_delay).min(remaining);

        tracing::debug!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.retry_scheduled",
            operation,
            attempt,
            delay_ms = wait.as_millis() as u64,
            "scheduling lease store retry"
        );

        // The backoff timer can win a tie with initialization completing.
        if !sleep_or_cancel(clock, wait, cancellation).await
            || (renewal.is_some() && cancellation.is_some_and(CancellationSignal::is_cancelled))
        {
            return Err(err);
        }

        if clock.now() >= deadline {
            // Backoff sleep reached the deadline after a confirmed failure; return it verbatim.
            return Err(err);
        }
    }

    unreachable!("retry loop always returns on attempt == LEASE_OPERATION_MAX_ATTEMPTS")
}

/// Invokes a single lease-store operation with synchronous and asynchronous
/// `catch_unwind` isolation, monotonic timeout enforcement, and cancellation.
async fn invoke_store_once<F, Fut, T>(
    operation: &str,
    clock: &Clock,
    deadline: Instant,
    cancellation: Option<&CancellationSignal>,
    make_future: F,
) -> Result<T, LeaseStoreError>
where
    F: FnOnce(LeaseStoreContext) -> Fut,
    Fut: Future<Output = Result<T, LeaseStoreError>>,
{
    let remaining = deadline.saturating_duration_since(clock.now());
    if remaining.is_zero() {
        return Err(LeaseStoreError::transient(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("lease store '{operation}' monotonic budget elapsed before dispatch"),
        ))
        .with_write_not_applied());
    }
    let ctx =
        LeaseStoreContext::with_deadline(clock.clone(), Some(deadline), cancellation.cloned());
    if ctx.is_cancelled() {
        return Err(LeaseStoreError::transient(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("lease store '{operation}' cancelled before dispatch"),
        ))
        .with_write_not_applied());
    }

    let fut = match catch_unwind(AssertUnwindSafe(|| make_future(ctx))) {
        Ok(fut) => fut,
        Err(payload) => return Err(store_panic_error(operation, payload)),
    };

    let guarded = AssertUnwindSafe(fut).catch_unwind();
    match await_with_timeout_and_cancel(guarded, remaining, clock, cancellation).await {
        TimedOutcome::Completed(Ok(result)) => result,
        TimedOutcome::Completed(Err(payload)) => Err(store_panic_error(operation, payload)),
        TimedOutcome::TimedOut => Err(LeaseStoreError::transient(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("lease store '{operation}' timed out after monotonic budget elapsed"),
        ))),
        TimedOutcome::Cancelled => Err(LeaseStoreError::transient(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("lease store '{operation}' cancelled while in flight"),
        ))),
    }
}

fn store_panic_error(operation: &str, payload: Box<dyn Any + Send>) -> LeaseStoreError {
    let detail = panic_payload_message(payload);
    tracing::error!(
        target: "azure_data_cosmos::change_feed",
        event = "cfp.store_panic",
        operation,
        "lease store provider panicked; treating write outcome as unknown"
    );
    LeaseStoreError::permanent(io::Error::other(format!(
        "lease store '{operation}' panicked: {detail}"
    )))
}
