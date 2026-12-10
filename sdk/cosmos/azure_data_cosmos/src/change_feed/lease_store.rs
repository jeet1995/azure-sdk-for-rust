// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! SDK-owned Change Feed Processor lease storage boundary and Cosmos DB backend.
//!
//! All public types here are owned by `azure_data_cosmos` and adapted internally
//! to the driver's `ChangeFeedLeaseStore` trait (Spec 0034 §§3–4).
//!
//! # Layout
//!
//! 1. Public OCC outcomes, records, context, and fail-safe `LeaseStoreError`
//! 2. Public `ChangeFeedLeaseStore` trait
//! 3. `CosmosDbLeaseStore` & `LeaseStoreOptions`
//! 4. Internal SDK-to-driver adapter

use crate::{
    clients::ContainerClient,
    diagnostics::{CosmosOperationContext, DiagnosticsHandlerChain},
};
use async_trait::async_trait;
use azure_core::fmt::SafeDebug;
use azure_data_cosmos_driver::change_feed::processor::{
    ChangeFeedLeaseStore as DriverLeaseStore, ConditionalOutcome as DriverConditionalOutcome,
    CosmosDbLeaseStore as DriverCosmosDbLeaseStore, CreateOutcome as DriverCreateOutcome,
    LeaseStoreContext as DriverLeaseStoreContext, LeaseStoreError as DriverLeaseStoreError,
    LeaseStoreKind as DriverLeaseStoreKind, LeaseStoreListPage as DriverLeaseStoreListPage,
    LeaseStoreRecord as DriverLeaseStoreRecord,
};
use std::{error::Error as StdError, fmt, sync::Arc, time::Duration};

// =============================================================================
// 1. Public OCC Outcomes, Records, Context, & Fail-Safe Error
// =============================================================================

/// Result of an atomic [`ChangeFeedLeaseStore::create`] call.
#[derive(Clone, SafeDebug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CreateOutcome {
    /// Record did not exist and was created; carries the new concurrency token.
    Applied(String),
    /// A record with the same `(workload_key, id)` already existed.
    AlreadyExists,
}

/// Result of an atomic concurrency-checked `replace` or `delete` call.
#[derive(Clone, SafeDebug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConditionalOutcome<T> {
    /// Precondition matched and the mutation succeeded.
    Applied(T),
    /// The record exists, but its concurrency token did not match `expected_concurrency_token`.
    ConcurrencyMismatch,
    /// Confirmed absence: no record exists for `(workload_key, id)`.
    NotFound,
}

/// One stored coordination record returned by [`ChangeFeedLeaseStore::read`] or
/// [`ChangeFeedLeaseStore::list`].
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
        payload: Vec<u8>,
    ) -> Self {
        Self {
            id: id.into(),
            concurrency_token: concurrency_token.into(),
            payload,
        }
    }
}

/// One page returned by [`ChangeFeedLeaseStore::list`].
#[derive(Clone, SafeDebug, PartialEq, Eq)]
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
/// Carries the driver's monotonic remaining budget and cooperative cancellation
/// signal so custom storage implementations can bound I/O cleanly.
#[derive(Clone, SafeDebug)]
pub struct LeaseStoreContext {
    inner: DriverLeaseStoreContext,
}

impl LeaseStoreContext {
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
    /// Creates a transient error with an unknown write outcome.
    pub fn transient(source: impl Into<Box<dyn StdError + Send + Sync + 'static>>) -> Self {
        Self {
            transient: true,
            write_not_applied: false,
            retry_after: None,
            source: Arc::from(source.into()),
        }
    }

    /// Creates a permanent (non-retryable) error with an unknown write outcome.
    pub fn permanent(source: impl Into<Box<dyn StdError + Send + Sync + 'static>>) -> Self {
        Self {
            transient: false,
            write_not_applied: false,
            retry_after: None,
            source: Arc::from(source.into()),
        }
    }

    /// Marks this error as proven not to have mutated storage.
    pub fn with_write_not_applied(mut self) -> Self {
        self.write_not_applied = true;
        self
    }

    /// Attaches a server-supplied retry delay hint (for example from `Retry-After`).
    pub fn with_retry_after(mut self, retry_after: Duration) -> Self {
        self.retry_after = Some(retry_after);
        self
    }

    /// Returns `true` if this error is transient and eligible for retry.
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

    fn from_driver(err: DriverLeaseStoreError) -> Self {
        let mut out = if err.is_transient() {
            Self::transient(err.clone())
        } else {
            Self::permanent(err.clone())
        };
        if err.is_write_not_applied() {
            out = out.with_write_not_applied();
        }
        if let Some(delay) = err.retry_after() {
            out = out.with_retry_after(delay);
        }
        out
    }

    fn into_driver(self) -> DriverLeaseStoreError {
        let mut out = if self.transient {
            DriverLeaseStoreError::transient(self.clone())
        } else {
            DriverLeaseStoreError::permanent(self.clone())
        };
        if self.write_not_applied {
            out = out.with_write_not_applied();
        }
        if let Some(delay) = self.retry_after {
            out = out.with_retry_after(delay);
        }
        out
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
            .finish()
    }
}

impl StdError for LeaseStoreError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self.source.as_ref())
    }
}

// =============================================================================
// 2. Public ChangeFeedLeaseStore Trait
// =============================================================================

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

// =============================================================================
// 3. CosmosDbLeaseStore & LeaseStoreOptions
// =============================================================================

/// Built-in Cosmos DB lease store backed by an `/id`-partitioned container.
///
/// Can be selected via [`LeaseStoreOptions::CosmosDb`] or wrapped inside
/// [`LeaseStoreOptions::Custom`] (for example when decorating lease operations).
/// Automatically invokes any [`DiagnosticsHandler`](crate::diagnostics::DiagnosticsHandler)
/// registered on the lease container's [`CosmosClient`](crate::CosmosClient).
#[derive(Clone, SafeDebug)]
pub struct CosmosDbLeaseStore {
    inner: DriverCosmosDbLeaseStore,
}

impl CosmosDbLeaseStore {
    /// Creates a Cosmos DB lease store targeting `lease_container`.
    pub fn new(lease_container: ContainerClient) -> Self {
        Self {
            inner: build_driver_cosmos_lease_store(&lease_container),
        }
    }
}

#[async_trait]
impl ChangeFeedLeaseStore for CosmosDbLeaseStore {
    async fn validate(&self, ctx: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
        self.inner
            .validate(&ctx.inner)
            .await
            .map_err(LeaseStoreError::from_driver)
    }

    async fn read(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
    ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
        let rec = self
            .inner
            .read(&ctx.inner, workload_key, id)
            .await
            .map_err(LeaseStoreError::from_driver)?;
        Ok(rec.map(record_from_driver))
    }

    async fn list(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        continuation: Option<&str>,
        limit: Option<u32>,
    ) -> Result<LeaseStoreListPage, LeaseStoreError> {
        let page = self
            .inner
            .list(&ctx.inner, workload_key, continuation, limit)
            .await
            .map_err(LeaseStoreError::from_driver)?;
        Ok(LeaseStoreListPage::new(
            page.records.into_iter().map(record_from_driver).collect(),
            page.continuation,
        ))
    }

    async fn create(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
        payload: &[u8],
    ) -> Result<CreateOutcome, LeaseStoreError> {
        let outcome = self
            .inner
            .create(&ctx.inner, workload_key, id, payload)
            .await
            .map_err(LeaseStoreError::from_driver)?;
        Ok(match outcome {
            DriverCreateOutcome::Applied(token) => CreateOutcome::Applied(token),
            DriverCreateOutcome::AlreadyExists => CreateOutcome::AlreadyExists,
        })
    }

    async fn replace(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
        expected_concurrency_token: &str,
        payload: &[u8],
    ) -> Result<ConditionalOutcome<String>, LeaseStoreError> {
        let outcome = self
            .inner
            .replace(
                &ctx.inner,
                workload_key,
                id,
                expected_concurrency_token,
                payload,
            )
            .await
            .map_err(LeaseStoreError::from_driver)?;
        Ok(match outcome {
            DriverConditionalOutcome::Applied(token) => ConditionalOutcome::Applied(token),
            DriverConditionalOutcome::ConcurrencyMismatch => {
                ConditionalOutcome::ConcurrencyMismatch
            }
            DriverConditionalOutcome::NotFound => ConditionalOutcome::NotFound,
        })
    }

    async fn delete(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
        expected_concurrency_token: &str,
    ) -> Result<ConditionalOutcome<()>, LeaseStoreError> {
        let outcome = self
            .inner
            .delete(&ctx.inner, workload_key, id, expected_concurrency_token)
            .await
            .map_err(LeaseStoreError::from_driver)?;
        Ok(match outcome {
            DriverConditionalOutcome::Applied(()) => ConditionalOutcome::Applied(()),
            DriverConditionalOutcome::ConcurrencyMismatch => {
                ConditionalOutcome::ConcurrencyMismatch
            }
            DriverConditionalOutcome::NotFound => ConditionalOutcome::NotFound,
        })
    }
}

/// Selects the lease storage backend for a Change Feed Processor or monitor.
#[derive(Clone, SafeDebug)]
#[non_exhaustive]
pub enum LeaseStoreOptions {
    /// Built-in Cosmos DB lease store using any [`ContainerClient`] (including
    /// a different account or credential than the monitored container).
    CosmosDb {
        /// `/id`-partitioned container storing workload lease records.
        lease_container: ContainerClient,
    },
    /// Caller-supplied custom [`ChangeFeedLeaseStore`] implementation.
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

// =============================================================================
// 4. Internal SDK-to-Driver Adapter
// =============================================================================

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

fn record_from_driver(rec: DriverLeaseStoreRecord) -> LeaseStoreRecord {
    LeaseStoreRecord {
        id: rec.id,
        concurrency_token: rec.concurrency_token,
        payload: rec.payload,
    }
}

fn record_to_driver(rec: LeaseStoreRecord) -> DriverLeaseStoreRecord {
    DriverLeaseStoreRecord::new(rec.id, rec.concurrency_token, rec.payload)
}

struct SdkToDriverLeaseStore {
    inner: Arc<dyn ChangeFeedLeaseStore>,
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
        workload_key: &str,
        id: &str,
    ) -> Result<Option<DriverLeaseStoreRecord>, DriverLeaseStoreError> {
        let sdk_ctx = LeaseStoreContext::from_driver(ctx.clone());
        let rec = self
            .inner
            .read(&sdk_ctx, workload_key, id)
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
        workload_key: &str,
        id: &str,
        payload: &[u8],
    ) -> Result<DriverCreateOutcome, DriverLeaseStoreError> {
        let sdk_ctx = LeaseStoreContext::from_driver(ctx.clone());
        let outcome = self
            .inner
            .create(&sdk_ctx, workload_key, id, payload)
            .await
            .map_err(LeaseStoreError::into_driver)?;
        Ok(match outcome {
            CreateOutcome::Applied(token) => DriverCreateOutcome::Applied(token),
            CreateOutcome::AlreadyExists => DriverCreateOutcome::AlreadyExists,
        })
    }

    async fn replace(
        &self,
        ctx: &DriverLeaseStoreContext,
        workload_key: &str,
        id: &str,
        expected_concurrency_token: &str,
        payload: &[u8],
    ) -> Result<DriverConditionalOutcome<String>, DriverLeaseStoreError> {
        let sdk_ctx = LeaseStoreContext::from_driver(ctx.clone());
        let outcome = self
            .inner
            .replace(
                &sdk_ctx,
                workload_key,
                id,
                expected_concurrency_token,
                payload,
            )
            .await
            .map_err(LeaseStoreError::into_driver)?;
        Ok(match outcome {
            ConditionalOutcome::Applied(token) => DriverConditionalOutcome::Applied(token),
            ConditionalOutcome::ConcurrencyMismatch => {
                DriverConditionalOutcome::ConcurrencyMismatch
            }
            ConditionalOutcome::NotFound => DriverConditionalOutcome::NotFound,
        })
    }

    async fn delete(
        &self,
        ctx: &DriverLeaseStoreContext,
        workload_key: &str,
        id: &str,
        expected_concurrency_token: &str,
    ) -> Result<DriverConditionalOutcome<()>, DriverLeaseStoreError> {
        let sdk_ctx = LeaseStoreContext::from_driver(ctx.clone());
        let outcome = self
            .inner
            .delete(&sdk_ctx, workload_key, id, expected_concurrency_token)
            .await
            .map_err(LeaseStoreError::into_driver)?;
        Ok(match outcome {
            ConditionalOutcome::Applied(()) => DriverConditionalOutcome::Applied(()),
            ConditionalOutcome::ConcurrencyMismatch => {
                DriverConditionalOutcome::ConcurrencyMismatch
            }
            ConditionalOutcome::NotFound => DriverConditionalOutcome::NotFound,
        })
    }
}
