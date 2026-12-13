// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Public [`ChangeFeedProcessorBuilder`] and [`ChangeFeedProcessor`] dispatch loop.
//!
//! Implements Spec 0034: Change feed processor.
//!
//! # Layout
//!
//! 1. `ChangeFeedProcessorBuilder<T>` (local `400 BadRequest` validation only)
//! 2. `ChangeFeedProcessor<T>` (lifecycle `start`, `stop`, `is_started`, `Drop`)
//! 3. Serial 1-permit dispatch loop (`ChangeFeedItem<T>` decode & panic isolation)
//! 4. Optional lease lifecycle notification loop (`catch_unwind` isolation)

use crate::{
    change_feed::{
        lease_store::{resolve_driver_lease_store, LeaseStoreOptions},
        observing_source::ObservingChangeFeedSource,
        status::{mode_to_driver, ChangeFeedCheckpointPolicy, ChangeFeedProcessorContext},
    },
    clients::ContainerClient,
    models::ChangeFeedItem,
    options::{ChangeFeedMode, ChangeFeedStartFrom, MaxItemCountHint},
};
use azure_core::fmt::SafeDebug;
use azure_data_cosmos_driver::change_feed::processor::{
    ChangeFeedProcessorConfig as DriverConfig, DriverProcessorRuntime, ProcessorNotification,
    ReadyBatch,
};
use futures::{
    channel::oneshot,
    future::{self, BoxFuture, Either, Shared},
    pin_mut, FutureExt,
};
use serde::de::DeserializeOwned;
use std::{
    any::Any,
    backtrace::Backtrace,
    error::Error as StdError,
    future::Future,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tracing::instrument::WithSubscriber;

// =============================================================================
// 1. ChangeFeedProcessorBuilder<T>
// =============================================================================

type ChangeFeedHandler<T> = Arc<
    dyn Fn(
            ChangeFeedProcessorContext,
            Vec<ChangeFeedItem<T>>,
        ) -> BoxFuture<'static, crate::Result<()>>
        + Send
        + Sync
        + 'static,
>;

type LeaseEventHandler = Arc<dyn Fn(&str) + Send + Sync + 'static>;
type ErrorEventHandler = Arc<dyn Fn(Option<&str>, &crate::CosmosError) + Send + Sync + 'static>;

#[derive(Clone, Default, SafeDebug)]
struct LeaseLifecycleHandlers {
    lease_acquired: Option<LeaseEventHandler>,
    lease_released: Option<LeaseEventHandler>,
    error: Option<ErrorEventHandler>,
}

impl LeaseLifecycleHandlers {
    fn has_any(&self) -> bool {
        self.lease_acquired.is_some() || self.lease_released.is_some() || self.error.is_some()
    }
}

/// Builder for a single-worker [`ChangeFeedProcessor<T>`].
///
/// [`Self::build()`] validates all options locally and returns `400 BadRequest`
/// on invalid configuration without performing any network I/O or panicking.
#[derive(SafeDebug)]
pub struct ChangeFeedProcessorBuilder<T>
where
    T: DeserializeOwned + Send + 'static,
{
    monitored_container: ContainerClient,
    lease_store: LeaseStoreOptions,
    config: DriverConfig,
    change_feed_handler: ChangeFeedHandler<T>,
    lease_lifecycle_handlers: LeaseLifecycleHandlers,
}

impl<T> ChangeFeedProcessorBuilder<T>
where
    T: DeserializeOwned + Send + 'static,
{
    /// Creates a new processor builder with the required workload parameters.
    ///
    /// - `workload_name`: shared logical workload name across workers reading
    ///   this stream (non-blank, no leading/trailing whitespace, no control
    ///   characters or `/`, `\`, `?`, `#`, `:`, `<= 512` bytes).
    /// - `worker_name`: unique identifier for this running process or pod
    ///   (e.g., Kubernetes pod name or hostname) so monitor `owner()` maps 1:1
    ///   to an individual worker instance.
    /// - `mode`: SDK-owned [`ChangeFeedMode`] (`LatestVersion` or
    ///   `AllVersionsAndDeletes`).
    /// - `change_feed_handler`: async callback invoked serially per batch with
    ///   `Send + Sync + 'static` bounds.
    pub fn new<F, Fut>(
        monitored_container: ContainerClient,
        lease_store: LeaseStoreOptions,
        workload_name: impl Into<String>,
        worker_name: impl Into<String>,
        mode: ChangeFeedMode,
        change_feed_handler: F,
    ) -> Self
    where
        F: Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<T>>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = crate::Result<()>> + Send + 'static,
    {
        let change_feed_handler: ChangeFeedHandler<T> =
            Arc::new(move |ctx, items| Box::pin(change_feed_handler(ctx, items)));
        Self {
            monitored_container,
            lease_store,
            config: DriverConfig::new(workload_name, worker_name, mode_to_driver(mode)),
            change_feed_handler,
            lease_lifecycle_handlers: LeaseLifecycleHandlers::default(),
        }
    }

    /// Sets the initial start position used only when a lease has no saved continuation.
    ///
    /// Defaults to [`ChangeFeedStartFrom::Now`]. [`ChangeFeedStartFrom::Beginning`]
    /// and [`ChangeFeedStartFrom::PointInTime`] are valid for
    /// [`ChangeFeedMode::LatestVersion`] only.
    pub fn with_start_from(mut self, start_from: ChangeFeedStartFrom) -> Self {
        self.config.start_from = start_from;
        self
    }

    /// Registers an optional callback invoked with the canonical lease token
    /// whenever this worker acquires ownership of a lease.
    ///
    /// Invoked asynchronously from a background notification loop inside
    /// `catch_unwind` so callback panics never crash the processor or stall
    /// lease heartbeats.
    pub fn with_lease_acquired_handler<F>(mut self, handler: F) -> Self
    where
        F: Fn(&str) + Send + Sync + 'static,
    {
        self.lease_lifecycle_handlers.lease_acquired = Some(Arc::new(handler));
        self
    }

    /// Registers an optional callback invoked with the canonical lease token
    /// whenever this worker releases or loses ownership of a lease.
    ///
    /// Fires on both graceful shutdown release and unexpected lease loss.
    /// Invoked asynchronously inside `catch_unwind` so callback panics never
    /// crash the processor or stall lease heartbeats.
    pub fn with_lease_released_handler<F>(mut self, handler: F) -> Self
    where
        F: Fn(&str) + Send + Sync + 'static,
    {
        self.lease_lifecycle_handlers.lease_released = Some(Arc::new(handler));
        self
    }

    /// Registers an optional callback invoked whenever an operational error
    /// occurs during lease acquisition, source polling, checkpointing,
    /// partition split recovery, decoding, or user handler execution.
    ///
    /// Receives the associated lease token (if scoped to a specific lease) and
    /// a [`CosmosError`](crate::CosmosError). Invoked asynchronously inside
    /// `catch_unwind` so callback panics never crash the processor or stall
    /// lease heartbeats.
    pub fn with_error_handler<F>(mut self, handler: F) -> Self
    where
        F: Fn(Option<&str>, &crate::CosmosError) + Send + Sync + 'static,
    {
        self.lease_lifecycle_handlers.error = Some(Arc::new(handler));
        self
    }

    /// Sets the checkpointing policy (default: `Deferred { max_interval: 300s }`).
    pub fn with_checkpoint_policy(mut self, policy: ChangeFeedCheckpointPolicy) -> Self {
        self.config.checkpoint_policy = policy.to_driver();
        self
    }

    /// Sets the page-size hint sent via `x-ms-max-item-count` (default: `Limit(100)`).
    pub fn with_max_item_count(mut self, max_item_count: MaxItemCountHint) -> Self {
        self.config.max_item_count = max_item_count;
        self
    }

    /// Sets the monotonic delay between empty (`304`) polls of a lease (default: `5s`; `0` allowed).
    pub fn with_feed_poll_delay(mut self, delay: Duration) -> Self {
        self.config.feed_poll_delay = delay;
        self
    }

    /// Sets the monotonic lease heartbeat renewal interval (default: `10s`, min: `1s`,
    /// must be `<= lease_expiration_interval / 2`).
    pub fn with_lease_renew_interval(mut self, interval: Duration) -> Self {
        self.config.lease_renew_interval = interval;
        self
    }

    /// Sets the monotonic lease expiration interval (default: `90s`, must be
    /// `>= 2 * lease_renew_interval`).
    pub fn with_lease_expiration_interval(mut self, interval: Duration) -> Self {
        self.config.lease_expiration_interval = interval;
        self
    }

    /// Enables full-keyspace lease coverage re-verification on restart even when
    /// the `.info` marker already exists (default: `false`).
    pub fn with_lease_verification_enabled_on_restart(mut self, enabled: bool) -> Self {
        self.config.lease_verification_enabled_on_restart = enabled;
        self
    }

    /// Validates all options locally and constructs the [`ChangeFeedProcessor<T>`].
    ///
    /// Performs zero network I/O.
    ///
    /// # Errors
    ///
    /// Returns `400 BadRequest` if `workload_name` or `worker_name` is invalid,
    /// if `start_from` is incompatible with `mode`, if `max_item_count` is zero,
    /// or if lease renewal, expiration, or deferred checkpoint intervals fail
    /// validation.
    pub fn build(mut self) -> crate::Result<ChangeFeedProcessor<T>> {
        let (driver_store, store_kind) = resolve_driver_lease_store(&self.lease_store);
        self.config.lease_store_kind = store_kind;
        self.config.validate()?;

        let workload_name = self.config.workload_name.clone();
        let worker_name = self.config.worker_name.clone();
        let container_ref = self.monitored_container.container_reference().clone();
        let driver = Arc::clone(&self.monitored_container.client_context().driver);
        let source =
            ObservingChangeFeedSource::new(&self.monitored_container, "change_feed_processor_poll");

        let runtime = DriverProcessorRuntime::for_cosmos_driver_with_source(
            self.config,
            container_ref,
            driver_store,
            driver,
            source,
        )?;

        Ok(ChangeFeedProcessor {
            workload_name,
            worker_name,
            runtime: Arc::new(runtime),
            change_feed_handler: self.change_feed_handler,
            lease_lifecycle_handlers: self.lease_lifecycle_handlers,
            dispatch_state: Arc::new(Mutex::new(ProcessorState::default())),
        })
    }
}

// =============================================================================
// 2. ChangeFeedProcessor<T>
// =============================================================================

#[derive(Clone)]
struct SharedStopError {
    status: crate::CosmosStatus,
    message: String,
}

impl SharedStopError {
    fn from_cosmos_error(err: &crate::CosmosError) -> Self {
        Self {
            status: err.status(),
            message: err.to_string(),
        }
    }

    fn into_cosmos_error(self) -> crate::CosmosError {
        crate::CosmosError::builder()
            .with_status(self.status)
            .with_message(self.message)
            .build()
    }
}

struct ActiveDispatch {
    generation: u64,
    cancel_tx: Option<oneshot::Sender<()>>,
    notification_drop_cancel_tx: Option<oneshot::Sender<()>>,
    join: Shared<BoxFuture<'static, ()>>,
}

#[derive(Default)]
struct ProcessorState {
    generation: u64,
    active: Option<ActiveDispatch>,
    stopping: Option<Shared<BoxFuture<'static, Result<(), SharedStopError>>>>,
}

fn lock_state(state: &Mutex<ProcessorState>) -> MutexGuard<'_, ProcessorState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Single-worker Azure Cosmos DB Change Feed Processor.
///
/// Manages lease bootstrap, ownership acquisition, monotonic heartbeats,
/// partition split/merge recovery, checkpointing, and serial host callback
/// dispatch for one monitored container.
///
/// # Examples
///
/// ```rust,no_run
/// use azure_data_cosmos::{
///     change_feed::{ChangeFeedProcessor, LeaseStoreOptions},
///     clients::ContainerClient,
///     options::{ChangeFeedMode, ChangeFeedStartFrom},
/// };
/// use serde::Deserialize;
///
/// #[derive(Debug, Deserialize)]
/// struct Order {
///     id: String,
/// }
///
/// # async fn example(
/// #     monitored: ContainerClient,
/// #     leases: ContainerClient,
/// # ) -> Result<(), Box<dyn std::error::Error>> {
/// let processor = ChangeFeedProcessor::<Order>::builder(
///     monitored,
///     LeaseStoreOptions::cosmos_db(leases),
///     "orders",
///     "worker-1",
///     ChangeFeedMode::LatestVersion,
///     |ctx, items| async move {
///         println!("lease {} delivered {} items", ctx.lease_token(), items.len());
///         Ok(())
///     },
/// )
/// .with_start_from(ChangeFeedStartFrom::Beginning)
/// .build()?;
///
/// processor.start().await?;
/// // Run until shutdown is signaled, then flush checkpoints and release leases.
/// processor.stop().await?;
/// # Ok(())
/// # }
/// ```
#[derive(SafeDebug)]
pub struct ChangeFeedProcessor<T>
where
    T: DeserializeOwned + Send + 'static,
{
    workload_name: String,
    worker_name: String,
    runtime: Arc<DriverProcessorRuntime>,
    change_feed_handler: ChangeFeedHandler<T>,
    lease_lifecycle_handlers: LeaseLifecycleHandlers,
    dispatch_state: Arc<Mutex<ProcessorState>>,
}

impl<T> ChangeFeedProcessor<T>
where
    T: DeserializeOwned + Send + 'static,
{
    /// Convenience alias for [`ChangeFeedProcessorBuilder::new()`].
    pub fn builder<F, Fut>(
        monitored_container: ContainerClient,
        lease_store: LeaseStoreOptions,
        workload_name: impl Into<String>,
        worker_name: impl Into<String>,
        mode: ChangeFeedMode,
        change_feed_handler: F,
    ) -> ChangeFeedProcessorBuilder<T>
    where
        F: Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<T>>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = crate::Result<()>> + Send + 'static,
    {
        ChangeFeedProcessorBuilder::new(
            monitored_container,
            lease_store,
            workload_name,
            worker_name,
            mode,
            change_feed_handler,
        )
    }

    /// Starts the processor by validating the lease store, bootstrapping
    /// workload leases if needed, and launching background polling and
    /// callback dispatch.
    ///
    /// Calling `start()` while already running is a no-op returning `Ok(())`.
    /// On failure, the processor settles back to stopped before returning `Err`
    /// so an immediate retry can succeed.
    ///
    /// # Errors
    ///
    /// Returns `500 InternalServerError` if a `start()` or `stop()` transition
    /// is already in progress, `408 RequestTimeout` if cancelled by `stop()`,
    /// or the underlying lease store or service error if bootstrap fails.
    pub async fn start(&self) -> crate::Result<()> {
        {
            let guard = lock_state(&self.dispatch_state);
            if guard.stopping.is_some() {
                return Err(crate::CosmosError::builder()
                    .with_status(crate::CosmosStatus::new(
                        azure_core::http::StatusCode::InternalServerError,
                    ))
                    .with_message(
                        "cannot start change feed processor while a stop transition is in progress",
                    )
                    .build());
            }
        }

        self.runtime.start().await?;

        let mut guard = lock_state(&self.dispatch_state);
        if guard.active.is_none() && guard.stopping.is_none() && self.runtime.is_started() {
            guard.generation = guard.generation.wrapping_add(1);
            let generation = guard.generation;
            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
            let (join_tx, join_rx) = oneshot::channel::<()>();
            let runtime = Arc::clone(&self.runtime);
            let change_feed_handler = Arc::clone(&self.change_feed_handler);
            let workload_name = self.workload_name.clone();
            let worker_name = self.worker_name.clone();
            let dispatch = tracing::dispatcher::get_default(Clone::clone);

            drop(
                azure_core::async_runtime::get_async_runtime().spawn(Box::pin(
                    tracing::Instrument::in_current_span(async move {
                        run_dispatch_loop(
                            runtime,
                            change_feed_handler,
                            workload_name,
                            worker_name,
                            cancel_rx,
                        )
                        .await;
                        let _ = join_tx.send(());
                    })
                    .with_subscriber(dispatch.clone()),
                )),
            );

            let (notification_drop_cancel_tx, notification_join_rx) =
                if self.lease_lifecycle_handlers.has_any() {
                    let (drop_tx, drop_rx) = oneshot::channel::<()>();
                    let (notification_done_tx, notification_done_rx) = oneshot::channel::<()>();
                    let notification_runtime = Arc::clone(&self.runtime);
                    let lease_lifecycle_handlers = self.lease_lifecycle_handlers.clone();
                    let notification_wl = self.workload_name.clone();
                    let notification_wk = self.worker_name.clone();

                    drop(
                        azure_core::async_runtime::get_async_runtime().spawn(Box::pin(
                            tracing::Instrument::in_current_span(async move {
                                run_notification_loop(
                                    notification_runtime,
                                    lease_lifecycle_handlers,
                                    notification_wl,
                                    notification_wk,
                                    drop_rx,
                                )
                                .await;
                                let _ = notification_done_tx.send(());
                            })
                            .with_subscriber(dispatch),
                        )),
                    );
                    (Some(drop_tx), Some(notification_done_rx))
                } else {
                    (None, None)
                };

            let join: Shared<BoxFuture<'static, ()>> = async move {
                let _ = join_rx.await;
                if let Some(notification_rx) = notification_join_rx {
                    let _ = notification_rx.await;
                }
            }
            .boxed()
            .shared();

            guard.active = Some(ActiveDispatch {
                generation,
                cancel_tx: Some(cancel_tx),
                notification_drop_cancel_tx,
                join,
            });
        }
        Ok(())
    }

    /// Gracefully stops the processor: closes admission, cooperatively cancels
    /// pending callbacks without advancing progress, atomically flushes dirty
    /// Deferred progress and releases every owned lease, drains pending
    /// lifecycle notifications, and awaits full task join.
    ///
    /// Concurrent and repeated `stop()` calls share one completion future, and
    /// dropping the returned future leaves background cleanup running to completion.
    ///
    /// # Errors
    ///
    /// Returns an error if flushing dirty Deferred progress or releasing the
    /// bootstrap lock fails during shutdown.
    pub async fn stop(&self) -> crate::Result<()> {
        let stop_shared = {
            let mut guard = lock_state(&self.dispatch_state);
            if let Some(existing) = &guard.stopping {
                existing.clone()
            } else {
                let active = guard.active.take();
                let (stop_gen, dispatch_join, notification_drop_guard) = match active {
                    Some(mut handle) => {
                        if let Some(tx) = handle.cancel_tx.take() {
                            let _ = tx.send(());
                        }
                        // Keep `notification_drop_cancel_tx` alive until `join` completes so
                        // `run_notification_loop` drains all `LeaseReleased` / `Error`
                        // notifications emitted during `runtime.stop()` through `Stopped`.
                        (
                            Some(handle.generation),
                            Some(handle.join),
                            handle.notification_drop_cancel_tx.take(),
                        )
                    }
                    None => (None, None, None),
                };

                let runtime = Arc::clone(&self.runtime);
                let dispatch_state = Arc::clone(&self.dispatch_state);
                let (done_tx, done_rx) = oneshot::channel::<Result<(), SharedStopError>>();
                let dispatch = tracing::dispatcher::get_default(Clone::clone);

                // Spawn teardown BEFORE awaiting so dropping `stop().await`
                // still completes driver shutdown, joins the dispatch & notification
                // loops, and clears `stopping` without touching any newer generation.
                drop(
                    azure_core::async_runtime::get_async_runtime().spawn(Box::pin(
                        tracing::Instrument::in_current_span(async move {
                            let stop_result = runtime
                                .stop()
                                .await
                                .map_err(|e| SharedStopError::from_cosmos_error(&e));
                            if let Some(join) = dispatch_join {
                                join.await;
                            }
                            drop(notification_drop_guard);
                            {
                                let mut state = lock_state(&dispatch_state);
                                state.stopping = None;
                                if let Some(target_gen) = stop_gen {
                                    if state
                                        .active
                                        .as_ref()
                                        .is_some_and(|a| a.generation == target_gen)
                                    {
                                        state.active = None;
                                    }
                                }
                            }
                            let _ = done_tx.send(stop_result);
                        })
                        .with_subscriber(dispatch),
                    )),
                );

                let shared: Shared<BoxFuture<'static, Result<(), SharedStopError>>> =
                    async move { done_rx.await.unwrap_or(Ok(())) }
                        .boxed()
                        .shared();
                guard.stopping = Some(shared.clone());
                shared
            }
        };

        stop_shared
            .await
            .map_err(SharedStopError::into_cosmos_error)
    }

    /// Returns `true` when the processor is currently running.
    pub fn is_started(&self) -> bool {
        self.runtime.is_started()
    }
}

impl<T> Drop for ChangeFeedProcessor<T>
where
    T: DeserializeOwned + Send + 'static,
{
    fn drop(&mut self) {
        self.runtime.request_cancel();
        let mut guard = lock_state(&self.dispatch_state);
        if let Some(handle) = guard.active.as_mut() {
            if let Some(tx) = handle.cancel_tx.take() {
                let _ = tx.send(());
            }
            if let Some(tx) = handle.notification_drop_cancel_tx.take() {
                let _ = tx.send(());
            }
        }
    }
}

// =============================================================================
// 3. Serial 1-Permit Dispatch Loop
// =============================================================================

async fn run_dispatch_loop<T>(
    runtime: Arc<DriverProcessorRuntime>,
    change_feed_handler: ChangeFeedHandler<T>,
    workload_name: String,
    worker_name: String,
    cancel_rx: oneshot::Receiver<()>,
) where
    T: DeserializeOwned + Send + 'static,
{
    let cancel_shared = cancel_rx.shared();

    loop {
        let next_batch = {
            let batch_fut = runtime.next_batch();
            let cancel_fut = cancel_shared.clone();
            pin_mut!(batch_fut);
            pin_mut!(cancel_fut);
            match future::select(batch_fut, cancel_fut).await {
                Either::Left((batch, _)) => batch,
                Either::Right((_, _)) => return,
            }
        };

        let Some(batch) = next_batch else {
            return;
        };

        let ReadyBatch {
            lease_token,
            items,
            diagnostics,
            ack_handle,
            ..
        } = batch;
        let container_rid = runtime.status().container_rid.unwrap_or_default();
        let source_activity_id = diagnostics.activity_id().to_string();

        // Decode raw JSON slices and drop the raw `Vec<Bytes>` buffer BEFORE
        // invoking the user callback so HTTP response bytes aren't pinned in RAM
        // while a slow handler runs.
        let decoded: Result<Vec<ChangeFeedItem<T>>, _> = items
            .into_iter()
            .map(|raw_item| serde_json::from_slice::<ChangeFeedItem<T>>(&raw_item))
            .collect();
        let decoded = match decoded {
            Ok(items) => items,
            Err(err) => {
                // Redact raw JSON token fragments from decode errors (privacy boundary):
                // log error classification and line/column only.
                let safe_msg = format!(
                    "JSON {:?} error at line {}, column {}",
                    err.classify(),
                    err.line(),
                    err.column()
                );
                tracing::warn!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.failure",
                    workload_name = %workload_name,
                    worker_name = %worker_name,
                    container_rid = %container_rid,
                    lease_token = %lease_token,
                    phase = "decode",
                    activity_id = %source_activity_id,
                    is_transient = false,
                    error = %safe_msg,
                    "failed to deserialize change feed item; abandoning batch for replay"
                );
                ack_handle.abandon_with_failure(
                    "decode",
                    None,
                    None,
                    Some(source_activity_id),
                    false,
                    safe_msg,
                );
                continue;
            }
        };

        let ctx = ChangeFeedProcessorContext::new(lease_token.clone(), diagnostics);
        let started = Instant::now();

        let fut_result = catch_unwind(AssertUnwindSafe(|| change_feed_handler(ctx, decoded)));
        let callback_fut = match fut_result {
            Ok(fut) => fut,
            Err(payload) => {
                let detail = sanitize_single_line(&panic_payload_message(payload));
                let backtrace = Backtrace::capture();
                tracing::error!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.failure",
                    workload_name = %workload_name,
                    worker_name = %worker_name,
                    container_rid = %container_rid,
                    lease_token = %lease_token,
                    phase = "handler_panic",
                    activity_id = %source_activity_id,
                    is_transient = false,
                    error = %detail,
                    backtrace = %backtrace,
                    "change feed handler panicked synchronously; abandoning batch for replay"
                );
                ack_handle.abandon_with_failure(
                    "handler_panic",
                    None,
                    None,
                    Some(source_activity_id),
                    false,
                    detail,
                );
                continue;
            }
        };

        // Race the user callback against cooperative stop cancellation while
        // isolating asynchronous panics via `catch_unwind`.
        let outcome = {
            let guarded = AssertUnwindSafe(callback_fut).catch_unwind();
            let cancel_fut = cancel_shared.clone();
            pin_mut!(guarded);
            pin_mut!(cancel_fut);
            match future::select(guarded, cancel_fut).await {
                Either::Left((res, _)) => Some(res),
                Either::Right((_, _)) => None,
            }
        };

        let elapsed = started.elapsed();

        match outcome {
            None => {
                // Cooperative shutdown cancelled an in-flight callback: drop
                // `ack_handle` without calling `ack()` so progress does not advance.
                drop(ack_handle);
                return;
            }
            Some(Ok(Ok(()))) => {
                ack_handle.ack(elapsed).await;
            }
            Some(Ok(Err(err))) => {
                let status = err.status();
                let status_code = u16::from(status.status_code());
                let sub_status = status.sub_status().map(|s| u32::from(s.value()));
                let activity_id = err
                    .diagnostics()
                    .map(|d| d.activity_id().to_string())
                    .unwrap_or(source_activity_id);
                let is_transient = status.is_transient();
                let chain = format_error_chain(&err);
                tracing::warn!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.failure",
                    workload_name = %workload_name,
                    worker_name = %worker_name,
                    container_rid = %container_rid,
                    lease_token = %lease_token,
                    phase = "handler",
                    duration_ms = elapsed.as_millis() as u64,
                    status_code,
                    sub_status = sub_status.unwrap_or(0),
                    activity_id = %activity_id,
                    is_transient,
                    error = %chain,
                    "change feed handler returned error; abandoning batch for replay"
                );
                ack_handle.abandon_with_failure(
                    "handler",
                    Some(status_code),
                    sub_status,
                    Some(activity_id),
                    is_transient,
                    chain,
                );
            }
            Some(Err(payload)) => {
                let detail = sanitize_single_line(&panic_payload_message(payload));
                let backtrace = Backtrace::capture();
                tracing::error!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.failure",
                    workload_name = %workload_name,
                    worker_name = %worker_name,
                    container_rid = %container_rid,
                    lease_token = %lease_token,
                    phase = "handler_panic",
                    duration_ms = elapsed.as_millis() as u64,
                    activity_id = %source_activity_id,
                    is_transient = false,
                    error = %detail,
                    backtrace = %backtrace,
                    "change feed handler panicked asynchronously; abandoning batch for replay"
                );
                ack_handle.abandon_with_failure(
                    "handler_panic",
                    None,
                    None,
                    Some(source_activity_id),
                    false,
                    detail,
                );
            }
        }
    }
}

fn format_error_chain(err: &dyn StdError) -> String {
    let mut out = sanitize_single_line(&err.to_string());
    let mut last = out.clone();
    let mut current = err.source();
    let mut depth = 0usize;
    while let Some(source) = current {
        depth += 1;
        if depth > 6 {
            out.push_str(": ...");
            break;
        }
        let seg = sanitize_single_line(&source.to_string());
        if !seg.is_empty() && seg != last {
            out.push_str(": ");
            out.push_str(&seg);
            last = seg;
        }
        current = source.source();
    }
    out
}

fn panic_payload_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_owned()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

fn sanitize_single_line(input: &str) -> String {
    input
        .chars()
        .map(|c| if matches!(c, '\r' | '\n') { ' ' } else { c })
        .collect()
}

// =============================================================================
// 4. Optional Lease Lifecycle Notification Loop
// =============================================================================

async fn run_notification_loop(
    runtime: Arc<DriverProcessorRuntime>,
    lease_lifecycle_handlers: LeaseLifecycleHandlers,
    workload_name: String,
    worker_name: String,
    drop_cancel_rx: oneshot::Receiver<()>,
) {
    let cancel_shared = drop_cancel_rx.shared();

    loop {
        let next = {
            let notification_fut = runtime.next_notification();
            let cancel_fut = cancel_shared.clone();
            pin_mut!(notification_fut);
            pin_mut!(cancel_fut);
            match future::select(notification_fut, cancel_fut).await {
                Either::Left((notification, _)) => notification,
                Either::Right((_, _)) => return,
            }
        };

        let Some(notification) = next else {
            return;
        };

        match notification {
            ProcessorNotification::LeaseAcquired { lease_token } => {
                if let Some(cb) = &lease_lifecycle_handlers.lease_acquired {
                    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| cb(&lease_token))) {
                        let detail = sanitize_single_line(&panic_payload_message(payload));
                        let backtrace = Backtrace::capture();
                        tracing::error!(
                            target: "azure_data_cosmos::change_feed",
                            event = "cfp.failure",
                            workload_name = %workload_name,
                            worker_name = %worker_name,
                            lease_token = %lease_token,
                            phase = "lease_acquired_handler_panic",
                            is_transient = false,
                            error = %detail,
                            backtrace = %backtrace,
                            "lease_acquired_handler panicked; isolating panic"
                        );
                    }
                }
            }
            ProcessorNotification::LeaseReleased { lease_token }
            | ProcessorNotification::LeaseLost { lease_token, .. } => {
                if let Some(cb) = &lease_lifecycle_handlers.lease_released {
                    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| cb(&lease_token))) {
                        let detail = sanitize_single_line(&panic_payload_message(payload));
                        let backtrace = Backtrace::capture();
                        tracing::error!(
                            target: "azure_data_cosmos::change_feed",
                            event = "cfp.failure",
                            workload_name = %workload_name,
                            worker_name = %worker_name,
                            lease_token = %lease_token,
                            phase = "lease_released_handler_panic",
                            is_transient = false,
                            error = %detail,
                            backtrace = %backtrace,
                            "lease_released_handler panicked; isolating panic"
                        );
                    }
                }
            }
            ProcessorNotification::Error {
                lease_token,
                phase,
                status,
                is_transient,
                message,
            } => {
                if let Some(cb) = &lease_lifecycle_handlers.error {
                    let cosmos_status = status.unwrap_or_else(|| {
                        crate::CosmosStatus::new(if is_transient {
                            azure_core::http::StatusCode::ServiceUnavailable
                        } else {
                            azure_core::http::StatusCode::InternalServerError
                        })
                    });
                    let err = crate::CosmosError::builder()
                        .with_status(cosmos_status)
                        .with_message(format!("{phase}: {message}"))
                        .build();
                    if let Err(payload) =
                        catch_unwind(AssertUnwindSafe(|| cb(lease_token.as_deref(), &err)))
                    {
                        let detail = sanitize_single_line(&panic_payload_message(payload));
                        let backtrace = Backtrace::capture();
                        tracing::error!(
                            target: "azure_data_cosmos::change_feed",
                            event = "cfp.failure",
                            workload_name = %workload_name,
                            worker_name = %worker_name,
                            lease_token = lease_token.as_deref().unwrap_or(""),
                            phase = "error_handler_panic",
                            is_transient = false,
                            error = %detail,
                            backtrace = %backtrace,
                            "error_handler panicked; isolating panic"
                        );
                    }
                }
            }
            ProcessorNotification::Stopped => return,
            _ => {}
        }
    }
}
