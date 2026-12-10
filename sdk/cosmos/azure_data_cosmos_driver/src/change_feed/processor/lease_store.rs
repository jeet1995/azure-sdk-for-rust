// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Pluggable lease storage trait, request context, and error classification.

use crate::clock::Clock;
use async_trait::async_trait;
use azure_core::fmt::SafeDebug;
use futures::{
    channel::oneshot,
    future::{FutureExt, Shared},
};
use std::{
    error::Error as StdError,
    fmt,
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

/// A single page of coordination records returned by [`ChangeFeedLeaseStore::list`].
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

/// Result of an atomic create-if-absent operation on [`ChangeFeedLeaseStore::create`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreateOutcome {
    /// The record did not exist and was created with the returned concurrency token.
    Applied(String),
    /// A record with the same `(workload_key, id)` already exists; storage was not mutated.
    AlreadyExists,
}

/// Result of an ETag-conditional mutation on [`ChangeFeedLeaseStore::replace`] or [`ChangeFeedLeaseStore::delete`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConditionalOutcome<T> {
    /// The concurrency token matched and the mutation committed.
    Applied(T),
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

/// Per-call context passed to every [`ChangeFeedLeaseStore`] method.
///
/// Carries the driver's monotonic deadline hint and cooperative cancellation
/// signal so storage implementations can bound I/O cleanly.
#[derive(Clone, Debug)]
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

    /// Returns the remaining monotonic time budget before [`Self::deadline`], if set.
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
/// [`Self::with_write_not_applied`].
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
    /// unless [`Self::with_write_not_applied`] is also set.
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
            .field("source", &self.source)
            .finish()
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
    /// Optional safety precheck invoked during bootstrap and monitoring.
    async fn validate(&self, _ctx: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
        Ok(())
    }

    /// Reads one coordination record, returning `Ok(None)` only on confirmed absence.
    async fn read(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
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
        workload_key: &str,
        id: &str,
        payload: &[u8],
    ) -> Result<CreateOutcome, LeaseStoreError>;

    /// Atomically replaces a record only if its concurrency token matches `expected_concurrency_token`.
    async fn replace(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
        expected_concurrency_token: &str,
        payload: &[u8],
    ) -> Result<ConditionalOutcome<String>, LeaseStoreError>;

    /// Atomically deletes a record only if its concurrency token matches `expected_concurrency_token`.
    async fn delete(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
        expected_concurrency_token: &str,
    ) -> Result<ConditionalOutcome<()>, LeaseStoreError>;
}

// Keep unused helper removed if never constructed; verify `CancellationSignal::never` is omitted.
#[cfg(test)]
mod tests {
    use super::{
        CancellationSource, ChangeFeedLeaseStore, ConditionalOutcome, CreateOutcome,
        LeaseStoreContext, LeaseStoreError,
    };
    use crate::clock::Clock;
    use std::{error::Error as StdError, io, sync::Arc, time::Duration};

    #[test]
    fn lease_store_error_defaults_fail_safe_and_preserves_source() {
        let transient = LeaseStoreError::transient(io::Error::other("timeout"));
        assert!(transient.is_transient());
        assert!(!transient.is_write_not_applied());
        assert_eq!(transient.retry_after(), None);
        assert!(transient
            .source()
            .and_then(|s| s.downcast_ref::<io::Error>())
            .is_some());

        let throttled = LeaseStoreError::transient(io::Error::other("429"))
            .with_write_not_applied()
            .with_retry_after(Duration::from_millis(250));
        assert!(throttled.is_transient());
        assert!(throttled.is_write_not_applied());
        assert_eq!(throttled.retry_after(), Some(Duration::from_millis(250)));

        let permanent = LeaseStoreError::permanent(io::Error::other("forbidden"));
        assert!(!permanent.is_transient());
        assert!(!permanent.is_write_not_applied());

        let rejected = permanent.with_write_not_applied();
        assert!(!rejected.is_transient());
        assert!(rejected.is_write_not_applied());
    }

    #[tokio::test]
    async fn lease_store_context_tracks_monotonic_budget_and_cancellation() {
        let clock = Clock::new_test();
        let source = CancellationSource::new();
        let deadline = clock.now() + Duration::from_secs(30);
        let ctx =
            LeaseStoreContext::with_deadline(clock.clone(), Some(deadline), Some(source.signal()));

        assert_eq!(ctx.deadline(), Some(deadline));
        assert_eq!(ctx.remaining_budget(), Some(Duration::from_secs(30)));
        assert!(!ctx.is_cancelled());

        clock.advance(Duration::from_secs(12));
        assert_eq!(ctx.remaining_budget(), Some(Duration::from_secs(18)));

        clock.advance(Duration::from_secs(25));
        assert_eq!(ctx.remaining_budget(), Some(Duration::ZERO));

        source.cancel();
        assert!(ctx.is_cancelled());
        ctx.cancelled().await;

        let _: fn(Arc<dyn ChangeFeedLeaseStore>) = |_| {};
        assert_ne!(
            CreateOutcome::Applied("e1".into()),
            CreateOutcome::AlreadyExists
        );
        assert_ne!(
            ConditionalOutcome::<()>::NotFound,
            ConditionalOutcome::ConcurrencyMismatch
        );
    }
}
