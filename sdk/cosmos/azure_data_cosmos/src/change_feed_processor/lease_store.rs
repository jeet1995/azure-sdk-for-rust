// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! SDK-owned Change Feed Processor lease storage boundary and options.
//!
//! All public types here are owned by `azure_data_cosmos` and adapted internally
//! to the driver's lease store interface.

use crate::{
    clients::ContainerClient,
    diagnostics::{CosmosOperationContext, DiagnosticsHandlerChain},
};
use async_trait::async_trait;
use azure_core::fmt::SafeDebug;
use azure_data_cosmos_driver::change_feed::processor::{
    ChangeFeedLeaseStore as DriverLeaseStore, CosmosDbLeaseStore as DriverCosmosDbLeaseStore,
    CreateOutcome as DriverCreateOutcome, DeleteCondition as DriverDeleteCondition,
    LeaseStoreContext as DriverLeaseStoreContext, LeaseStoreError as DriverLeaseStoreError,
    LeaseStoreKind as DriverLeaseStoreKind, LeaseStoreListPage as DriverLeaseStoreListPage,
    LeaseStoreRecord as DriverLeaseStoreRecord, LeaseStoreRecordKey as DriverLeaseStoreRecordKey,
    ReplaceOutcome as DriverReplaceOutcome,
};
use std::{error::Error as StdError, fmt, sync::Arc, time::Duration};

/// Result of an atomic [`ChangeFeedLeaseStore::create()`] call.
#[derive(Clone, SafeDebug, PartialEq, Eq)]
pub enum CreateOutcome {
    /// Record did not exist and was created; carries the new concurrency token.
    Created(String),
    /// A record with the same `(workload_key, id)` already existed.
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
    /// Precondition matched and the mutation succeeded.
    Replaced(String),
    /// The record exists, but its concurrency token did not match `expected_concurrency_token`.
    ConcurrencyMismatch,
    /// Confirmed absence: no record exists for `(workload_key, id)`.
    NotFound,
}

/// One stored coordination record returned by [`ChangeFeedLeaseStore::read()`] or
/// [`ChangeFeedLeaseStore::list()`].
#[derive(Clone, SafeDebug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeaseStoreRecord {
    /// Logical record identifier (e.g., `.info`, `.lock`, or canonical `<min>-<max>`).
    pub id: String,
    /// Opaque, non-blank concurrency token enforced on conditional `replace` and `delete`.
    pub concurrency_token: String,
    /// Opaque serialized record bytes.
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

/// One page returned by [`ChangeFeedLeaseStore::list()`].
#[derive(Clone, Default, SafeDebug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeaseStoreListPage {
    /// Records returned in this page.
    pub records: Vec<LeaseStoreRecord>,
    /// Continuation token for the next page, or `None` once listing is complete.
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

/// Per-call context passed to every [`ChangeFeedLeaseStore`] method.
///
/// Carries the remaining monotonic budget and cooperative cancellation signal
/// so custom storage implementations can bound I/O cleanly.
#[derive(Clone, SafeDebug)]
pub struct LeaseStoreContext {
    inner: DriverLeaseStoreContext,
}

impl LeaseStoreContext {
    /// Creates an unbounded, non-cancellable context suitable for standalone
    /// calls and unit tests.
    pub fn background() -> Self {
        Self {
            inner: DriverLeaseStoreContext::background(),
        }
    }

    fn from_driver(inner: DriverLeaseStoreContext) -> Self {
        Self { inner }
    }

    /// Returns the remaining monotonic budget for this call, if bounded.
    pub fn remaining_budget(&self) -> Option<Duration> {
        self.inner.remaining_budget()
    }

    /// Returns `true` if cooperative cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    /// Completes when cooperative cancellation is signaled.
    pub async fn cancelled(&self) {
        self.inner.cancelled().await;
    }
}

impl Default for LeaseStoreContext {
    fn default() -> Self {
        Self::background()
    }
}

/// Error returned by a [`ChangeFeedLeaseStore`] implementation.
///
/// Errors are **fail-safe by default**: failed mutations are treated as having
/// an unknown write outcome unless explicitly marked with
/// [`Self::with_write_not_applied()`].
#[derive(Clone)]
pub struct LeaseStoreError {
    inner: DriverLeaseStoreError,
}

impl LeaseStoreError {
    /// Creates a transient error with an unknown write outcome.
    pub fn transient(source: impl Into<Box<dyn StdError + Send + Sync + 'static>>) -> Self {
        Self {
            inner: DriverLeaseStoreError::transient(source),
        }
    }

    /// Creates a permanent (non-retryable) error with an unknown write outcome.
    pub fn permanent(source: impl Into<Box<dyn StdError + Send + Sync + 'static>>) -> Self {
        Self {
            inner: DriverLeaseStoreError::permanent(source),
        }
    }

    /// Marks this error as proven not to have mutated storage.
    pub fn with_write_not_applied(mut self) -> Self {
        self.inner = self.inner.with_write_not_applied();
        self
    }

    /// Attaches a server-supplied retry delay hint (for example from `Retry-After`).
    pub fn with_retry_after(mut self, retry_after: Duration) -> Self {
        self.inner = self.inner.with_retry_after(retry_after);
        self
    }

    /// Returns `true` if this error is transient and eligible for retry.
    pub fn is_transient(&self) -> bool {
        self.inner.is_transient()
    }

    /// Returns `true` if the backing store proved this call did not mutate storage.
    pub fn is_write_not_applied(&self) -> bool {
        self.inner.is_write_not_applied()
    }

    /// Returns the retry delay hint attached to this error, if any.
    pub fn retry_after(&self) -> Option<Duration> {
        self.inner.retry_after()
    }

    fn into_driver(self) -> DriverLeaseStoreError {
        self.inner
    }
}

impl fmt::Display for LeaseStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.inner, f)
    }
}

impl fmt::Debug for LeaseStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LeaseStoreError")
            .field("transient", &self.inner.is_transient())
            .field("write_not_applied", &self.inner.is_write_not_applied())
            .field("retry_after", &self.inner.retry_after())
            .finish_non_exhaustive()
    }
}

impl StdError for LeaseStoreError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.inner.source()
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

/// Selects the lease storage backend for a Change Feed Processor or monitor.
#[derive(Clone, SafeDebug)]
#[non_exhaustive]
pub enum LeaseStoreOptions {
    /// Built-in Cosmos DB lease store using any [`ContainerClient`] (including
    /// a different account or credential than the monitored container).
    ///
    /// Automatically invokes any [`DiagnosticsHandler`](crate::diagnostics::DiagnosticsHandler)
    /// registered on the lease container's [`CosmosClient`](crate::CosmosClient).
    CosmosDb {
        /// `/id`-partitioned container storing workload lease records.
        lease_container: ContainerClient,
    },
    /// Caller-supplied custom non-Cosmos [`ChangeFeedLeaseStore`] implementation.
    Custom(Arc<dyn ChangeFeedLeaseStore>),
}

impl LeaseStoreOptions {
    /// Selects the built-in Cosmos DB lease store targeting `lease_container`.
    pub fn cosmos_db(lease_container: ContainerClient) -> Self {
        Self::CosmosDb { lease_container }
    }

    /// Selects a custom [`ChangeFeedLeaseStore`] backend.
    pub fn custom(store: Arc<dyn ChangeFeedLeaseStore>) -> Self {
        Self::Custom(store)
    }
}

fn build_driver_cosmos_lease_store(lease_container: &ContainerClient) -> DriverCosmosDbLeaseStore {
    let client_ctx = lease_container.client_context();
    let container_ref = lease_container.container_reference().clone();
    let store =
        DriverCosmosDbLeaseStore::new(Arc::clone(&client_ctx.driver), container_ref.clone());

    if client_ctx.diagnostics_handlers.is_empty() {
        return store;
    }

    let handlers: DiagnosticsHandlerChain = client_ctx.diagnostics_handlers.clone();
    let db_name = container_ref.database_name().map(str::to_owned);
    let container_name = container_ref.name().to_owned();
    store.with_diagnostics_observer(Arc::new(move |op_name, diagnostics| {
        let mut op_ctx = CosmosOperationContext::new()
            .with_operation_name(op_name.to_owned())
            .with_container_name(container_name.clone());
        if let Some(db) = &db_name {
            op_ctx = op_ctx.with_database_name(db.clone());
        }
        crate::feed::dispatch_page_diagnostics(&handlers, &op_ctx, diagnostics, None);
    }))
}

pub(crate) fn resolve_driver_lease_store(
    options: &LeaseStoreOptions,
) -> (Arc<dyn DriverLeaseStore>, DriverLeaseStoreKind) {
    match options {
        LeaseStoreOptions::CosmosDb { lease_container } => (
            Arc::new(build_driver_cosmos_lease_store(lease_container)),
            DriverLeaseStoreKind::CosmosDb,
        ),
        LeaseStoreOptions::Custom(store) => (
            Arc::new(SdkToDriverLeaseStore {
                inner: Arc::clone(store),
            }),
            DriverLeaseStoreKind::Custom,
        ),
    }
}

fn record_to_driver(rec: LeaseStoreRecord) -> DriverLeaseStoreRecord {
    DriverLeaseStoreRecord::new(rec.id, rec.concurrency_token, rec.payload)
}

struct SdkToDriverLeaseStore {
    inner: Arc<dyn ChangeFeedLeaseStore>,
}

fn sdk_key(key: DriverLeaseStoreRecordKey<'_>) -> LeaseStoreRecordKey<'_> {
    LeaseStoreRecordKey {
        workload_key: key.workload_key,
        id: key.id,
    }
}

#[async_trait]
impl DriverLeaseStore for SdkToDriverLeaseStore {
    async fn validate(&self, ctx: &DriverLeaseStoreContext) -> Result<(), DriverLeaseStoreError> {
        let sdk_ctx = LeaseStoreContext::from_driver(ctx.clone());
        self.inner
            .validate(&sdk_ctx)
            .await
            .map_err(LeaseStoreError::into_driver)
    }

    async fn read(
        &self,
        ctx: &DriverLeaseStoreContext,
        key: DriverLeaseStoreRecordKey<'_>,
    ) -> Result<Option<DriverLeaseStoreRecord>, DriverLeaseStoreError> {
        let sdk_ctx = LeaseStoreContext::from_driver(ctx.clone());
        let rec = self
            .inner
            .read(&sdk_ctx, sdk_key(key))
            .await
            .map_err(LeaseStoreError::into_driver)?;
        Ok(rec.map(record_to_driver))
    }

    async fn list(
        &self,
        ctx: &DriverLeaseStoreContext,
        workload_key: &str,
        continuation: Option<&str>,
        limit: Option<u32>,
    ) -> Result<DriverLeaseStoreListPage, DriverLeaseStoreError> {
        let sdk_ctx = LeaseStoreContext::from_driver(ctx.clone());
        let page = self
            .inner
            .list(&sdk_ctx, workload_key, continuation, limit)
            .await
            .map_err(LeaseStoreError::into_driver)?;
        Ok(DriverLeaseStoreListPage::new(
            page.records.into_iter().map(record_to_driver).collect(),
            page.continuation,
        ))
    }

    async fn create(
        &self,
        ctx: &DriverLeaseStoreContext,
        key: DriverLeaseStoreRecordKey<'_>,
        payload: &[u8],
    ) -> Result<DriverCreateOutcome, DriverLeaseStoreError> {
        let sdk_ctx = LeaseStoreContext::from_driver(ctx.clone());
        let outcome = self
            .inner
            .create(&sdk_ctx, sdk_key(key), payload)
            .await
            .map_err(LeaseStoreError::into_driver)?;
        Ok(match outcome {
            CreateOutcome::Created(token) => DriverCreateOutcome::Created(token),
            CreateOutcome::AlreadyExists => DriverCreateOutcome::AlreadyExists,
        })
    }

    async fn replace(
        &self,
        ctx: &DriverLeaseStoreContext,
        key: DriverLeaseStoreRecordKey<'_>,
        expected_concurrency_token: &str,
        payload: &[u8],
    ) -> Result<DriverReplaceOutcome, DriverLeaseStoreError> {
        let sdk_ctx = LeaseStoreContext::from_driver(ctx.clone());
        let outcome = self
            .inner
            .replace(&sdk_ctx, sdk_key(key), expected_concurrency_token, payload)
            .await
            .map_err(LeaseStoreError::into_driver)?;
        Ok(match outcome {
            ReplaceOutcome::Replaced(token) => DriverReplaceOutcome::Replaced(token),
            ReplaceOutcome::ConcurrencyMismatch => DriverReplaceOutcome::ConcurrencyMismatch,
            ReplaceOutcome::NotFound => DriverReplaceOutcome::NotFound,
        })
    }

    async fn delete(
        &self,
        ctx: &DriverLeaseStoreContext,
        key: DriverLeaseStoreRecordKey<'_>,
        condition: DriverDeleteCondition<'_>,
    ) -> Result<(), DriverLeaseStoreError> {
        let sdk_ctx = LeaseStoreContext::from_driver(ctx.clone());
        let condition = match condition {
            DriverDeleteCondition::IfMatch(token) => DeleteCondition::IfMatch(token),
            DriverDeleteCondition::Unconditional => DeleteCondition::Unconditional,
        };
        self.inner
            .delete(&sdk_ctx, sdk_key(key), condition)
            .await
            .map_err(LeaseStoreError::into_driver)
    }
}
