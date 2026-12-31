// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Public [`ChangeFeedProcessorBuilder`] and [`ChangeFeedProcessor`] dispatch loop.

use crate::{
    change_feed::{
        alert::{AlertHandler, AlertSubscription},
        batch_handling::{mode_to_driver, ChangeFeedCheckpointPolicy, ChangeFeedHandlerContext},
        change_feed_diagnostics::ObservingChangeFeedSource,
        lease_store::{resolve_driver_lease_store, LeaseStoreOptions},
        ChangeFeedProcessorAlert,
    },
    clients::ContainerClient,
    models::ChangeFeedItem,
    options::{ChangeFeedMode, ChangeFeedStartFrom, MaxItemCountHint},
};
use azure_core::fmt::SafeDebug;
use azure_data_cosmos_driver::change_feed::processor::{
    ChangeFeedProcessorConfig as DriverConfig, DriverProcessorRuntime,
};
use futures::{
    channel::oneshot,
    future::{self, BoxFuture, Shared},
    pin_mut, FutureExt,
};
use serde::de::DeserializeOwned;
use std::{
    future::Future,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tracing::instrument::WithSubscriber;

type ChangeFeedHandler<T> = Arc<
    dyn Fn(
            ChangeFeedHandlerContext,
            Vec<ChangeFeedItem<T>>,
        ) -> BoxFuture<'static, crate::Result<()>>
        + Send
        + Sync
        + 'static,
>;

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
    alert_handler: Option<AlertHandler>,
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
        F: Fn(ChangeFeedHandlerContext, Vec<ChangeFeedItem<T>>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = crate::Result<()>> + Send + 'static,
    {
        let change_feed_handler: ChangeFeedHandler<T> =
            Arc::new(move |ctx, items| Box::pin(change_feed_handler(ctx, items)));
        Self {
            monitored_container,
            lease_store,
            config: DriverConfig::new(workload_name, worker_name, mode_to_driver(mode)),
            change_feed_handler,
            alert_handler: None,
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

    /// Registers an asynchronous handler for [`ChangeFeedProcessorAlert`] values.
    ///
    /// Alerts run serially and independently of change feed batches. The processor
    /// discards the oldest pending alert when the queue of 64 fills. It does not
    /// retry a panicking handler. Shutdown cancels pending delivery without
    /// draining the queue, so a confirmed release can go unreported.
    ///
    /// Avoid blocking the executor. The handler's future should yield while waiting for work.
    pub fn with_alert_handler<F, Fut>(mut self, handler: F) -> Self
    where
        F: Fn(ChangeFeedProcessorAlert) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.alert_handler = Some(Arc::new(move |alert| Box::pin(handler(alert))));
        self
    }

    /// Sets the checkpoint policy. The default defers persistence for up to five minutes.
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

    /// Sets the delay from the end of a lease discovery scan to the next scheduled scan.
    ///
    /// The default is 10 seconds. [`Self::build()`] rejects intervals shorter than
    /// 1 second or too large for the monotonic clock. The first scan is immediate.
    pub fn with_lease_acquire_interval(mut self, interval: Duration) -> Self {
        self.config.lease_acquire_interval = interval;
        self
    }

    /// Sets the monotonic lease heartbeat renewal interval (default: `10s`, min: `1s`,
    /// must be `<= lease_expiration_interval / 2`).
    pub fn with_lease_renew_interval(mut self, interval: Duration) -> Self {
        self.config.lease_renew_interval = interval;
        self
    }

    /// Sets the lease expiration interval (default: `90s`, must be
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
    /// or if lease discovery, renewal, expiration, or deferred checkpoint intervals fail
    /// validation.
    pub fn build(mut self) -> crate::Result<ChangeFeedProcessor<T>> {
        let (driver_store, store_kind) = resolve_driver_lease_store(&self.lease_store);
        self.config.lease_store_kind = store_kind;
        self.config.validate()?;

        let container_ref = self.monitored_container.container_reference().clone();
        let alerts = self.alert_handler.map(|handler| {
            Arc::new(AlertSubscription {
                handler,
                database_name: container_ref.database_name().map(str::to_owned),
                container_name: container_ref.name().to_owned(),
                workload_name: self.config.workload_name.clone(),
                worker_name: self.config.worker_name.clone(),
            })
        });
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
            runtime: Arc::new(runtime),
            change_feed_handler: self.change_feed_handler,
            alerts,
            dispatch_state: Arc::new(Mutex::new(ProcessorState::default())),
        })
    }
}

struct ActiveDispatch {
    generation: u64,
    cancel_dispatch: Option<oneshot::Sender<()>>,
    all_loops_stopped: BoxFuture<'static, StopResult>,
}

type StopResult = Result<(), (crate::CosmosStatus, String)>;
type StopCompletion = Shared<BoxFuture<'static, StopResult>>;

#[derive(Default)]
struct ProcessorState {
    generation: u64,
    active: Option<ActiveDispatch>,
    stopping: Option<StopCompletion>,
}

fn lock_state(state: &Mutex<ProcessorState>) -> MutexGuard<'_, ProcessorState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

fn stop_in_progress_error() -> crate::CosmosError {
    crate::CosmosError::builder()
        .with_status(crate::CosmosStatus::new(
            azure_core::http::StatusCode::InternalServerError,
        ))
        .with_message("cannot start change feed processor while a stop transition is in progress")
        .build()
}

fn spawn_traced(future: impl Future<Output = ()> + Send + 'static) {
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    drop(
        azure_core::async_runtime::get_async_runtime().spawn(Box::pin(
            tracing::Instrument::in_current_span(future).with_subscriber(dispatch),
        )),
    );
}

// Publish one completion before releasing the lifecycle lock. The independent
// task also finishes shutdown if the caller drops its stop future.
fn begin_shutdown(
    runtime: &Arc<DriverProcessorRuntime>,
    dispatch_state: &Arc<Mutex<ProcessorState>>,
    mut state: MutexGuard<'_, ProcessorState>,
) -> StopCompletion {
    if let Some(stopping) = &state.stopping {
        return stopping.clone();
    }

    runtime.request_cancel();
    let generation = state.generation;
    let mut active = state.active.take();
    if let Some(cancel) = active
        .as_mut()
        .and_then(|handle| handle.cancel_dispatch.take())
    {
        let _ = cancel.send(());
    }
    let (signal_stop_complete, stop_complete) = oneshot::channel::<StopResult>();
    let completion = async move { stop_complete.await.map_err(|_| missing_completion())? }
        .boxed()
        .shared();
    state.stopping = Some(completion.clone());
    drop(state);

    let runtime = Arc::clone(runtime);
    let dispatch_state = Arc::clone(dispatch_state);
    spawn_traced(async move {
        let mut result = runtime
            .stop()
            .await
            .map_err(|e| (e.status(), e.to_string()));
        if let Some(handle) = active {
            result = result.and(handle.all_loops_stopped.await);
        }
        {
            let mut state = lock_state(&dispatch_state);
            if state.generation == generation {
                state.stopping = None;
            }
        }
        let _ = signal_stop_complete.send(result);
    });
    completion
}

// Dispatch can discover a failed run, but must never await its own join.
fn stop_active_generation(
    runtime: &Arc<DriverProcessorRuntime>,
    dispatch_state: &Arc<Mutex<ProcessorState>>,
    generation: u64,
) {
    let state = lock_state(dispatch_state);
    if state
        .active
        .as_ref()
        .is_some_and(|run| run.generation == generation)
    {
        drop(begin_shutdown(runtime, dispatch_state, state));
    }
}

/// Single-worker Azure Cosmos DB Change Feed Processor.
///
/// Manages lease ownership, durable progress, and serial callback dispatch
/// for one monitored container.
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
/// // Run until shutdown is signaled, then stop local processing.
/// processor.stop().await?;
/// # Ok(())
/// # }
/// ```
#[derive(SafeDebug)]
pub struct ChangeFeedProcessor<T>
where
    T: DeserializeOwned + Send + 'static,
{
    runtime: Arc<DriverProcessorRuntime>,
    change_feed_handler: ChangeFeedHandler<T>,
    alerts: Option<Arc<AlertSubscription>>,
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
        F: Fn(ChangeFeedHandlerContext, Vec<ChangeFeedItem<T>>) -> Fut + Send + Sync + 'static,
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
            let state = lock_state(&self.dispatch_state);
            if state.stopping.is_some() {
                return Err(stop_in_progress_error());
            }
            // An active dispatcher can initiate shutdown without a caller's stop().
            // Don't let a redundant start race that shutdown and restart only the driver.
            if state.active.is_some() {
                return if self.runtime.is_started() {
                    Ok(())
                } else {
                    Err(stop_in_progress_error())
                };
            }
        }

        let delivery = if let Some(subscription) = &self.alerts {
            let (account_id, alerts) = self.runtime.start_with_alerts().await?;
            let subscription = Arc::clone(subscription);
            let runtime = Arc::clone(&self.runtime);
            Some(async move { subscription.deliver(&runtime, account_id, alerts).await })
        } else {
            self.runtime.start().await?;
            None
        };

        let mut guard = lock_state(&self.dispatch_state);
        if guard.active.is_none() && guard.stopping.is_none() && self.runtime.is_started() {
            guard.generation = guard.generation.wrapping_add(1);
            let generation = guard.generation;
            guard.active = Some(self.launch_background_loops(generation, delivery));
        }
        Ok(())
    }

    /// Stops accepting work and waits for local tasks to terminate.
    ///
    /// Stopping doesn't release processing leases or save pending deferred progress.
    /// An outstanding write may still commit after this call returns. If a lease
    /// still names an owner, even a worker restarting with the same name must
    /// wait for the lease to expire before it can claim it.
    /// The processor cancels the alert handler future and discards queued alerts.
    ///
    /// # Errors
    ///
    /// Returns an error if local termination cannot be confirmed.
    pub async fn stop(&self) -> crate::Result<()> {
        let stop_shared = begin_shutdown(
            &self.runtime,
            &self.dispatch_state,
            lock_state(&self.dispatch_state),
        );

        stop_shared.await.map_err(|(status, message)| {
            crate::CosmosError::builder()
                .with_status(status)
                .with_message(message)
                .build()
        })
    }

    /// Returns `true` when the processor is currently running.
    pub fn is_started(&self) -> bool {
        self.runtime.is_started()
    }

    fn launch_background_loops(
        &self,
        generation: u64,
        delivery: Option<impl Future<Output = ()> + Send + 'static>,
    ) -> ActiveDispatch {
        let (cancel_dispatch, dispatch_stopped) = self.spawn_dispatch_loop(generation);
        let alerts_stopped = delivery.map(|deliver| {
            let (finished, stopped) = oneshot::channel();
            spawn_traced(async move {
                deliver.await;
                let _ = finished.send(());
            });
            stopped
        });

        let all_loops_stopped = async move {
            let dispatch = dispatch_stopped.await;
            if let Some(stopped) = alerts_stopped {
                stopped.await.map_err(|_| missing_completion())?;
            }
            dispatch.map_err(|_| missing_completion())
        }
        .boxed();

        ActiveDispatch {
            generation,
            cancel_dispatch: Some(cancel_dispatch),
            all_loops_stopped,
        }
    }

    fn spawn_dispatch_loop(&self, generation: u64) -> (oneshot::Sender<()>, oneshot::Receiver<()>) {
        let (cancel_dispatch, dispatch_cancelled) = oneshot::channel::<()>();
        let (signal_stopped, dispatch_stopped) = oneshot::channel::<()>();
        let runtime = Arc::clone(&self.runtime);
        let dispatch_state = Arc::clone(&self.dispatch_state);
        let change_feed_handler = Arc::clone(&self.change_feed_handler);

        spawn_traced(async move {
            let dispatch = run_dispatch_loop(&runtime, change_feed_handler, dispatch_cancelled);
            let outcome = AssertUnwindSafe(dispatch).catch_unwind().await;
            stop_active_generation(&runtime, &dispatch_state, generation);
            if outcome.is_err() {
                tracing::error!(target: "azure_data_cosmos::change_feed", event = "cfp.failure",
                    phase = "dispatch_panic", "change feed dispatch task panicked");
            }
            let _ = signal_stopped.send(());
        });

        (cancel_dispatch, dispatch_stopped)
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
            if let Some(cancel) = handle.cancel_dispatch.take() {
                let _ = cancel.send(());
            }
        }
    }
}

fn missing_completion() -> (crate::CosmosStatus, String) {
    (
        crate::CosmosStatus::new(azure_core::http::StatusCode::InternalServerError),
        "processor task exited without reporting completion".into(),
    )
}

async fn run_dispatch_loop<T: DeserializeOwned + Send + 'static>(
    runtime: &DriverProcessorRuntime,
    handler: ChangeFeedHandler<T>,
    cancelled: oneshot::Receiver<()>,
) {
    let dispatch = async {
        while let Some(batch) = runtime.next_batch().await {
            let token = batch.lease_token;
            let decoded = batch
                .items
                .into_iter()
                .map(|item| serde_json::from_slice::<ChangeFeedItem<T>>(&item))
                .collect::<Result<Vec<_>, _>>();
            let Ok(items) = decoded else {
                batch.ack_handle.abandon();
                tracing::warn!(target: "azure_data_cosmos::change_feed", event = "cfp.failure",
                    phase = "decode", lease_token = token.as_str(), "cannot decode change feed batch");
                continue;
            };
            if !runtime.is_started() {
                return;
            }
            let ctx = ChangeFeedHandlerContext::new(token.clone(), batch.diagnostics);
            // The async block covers both synchronous invocation and future polling.
            match AssertUnwindSafe(async { handler(ctx, items).await })
                .catch_unwind()
                .await
            {
                Ok(Ok(())) => batch.ack_handle.ack().await,
                Ok(Err(error)) => {
                    batch.ack_handle.abandon();
                    tracing::warn!(target: "azure_data_cosmos::change_feed", event = "cfp.failure",
                        phase = "handler", lease_token = token.as_str(), status = ?error.status(), "abandoned change feed batch");
                }
                Err(_) => {
                    batch.ack_handle.abandon();
                    tracing::warn!(target: "azure_data_cosmos::change_feed", event = "cfp.failure",
                        phase = "handler_panic", lease_token = token.as_str(), "change feed handler panicked");
                }
            }
        }
    };
    // A supervisor can stop a run while the application is still handling a batch.
    let stopped = runtime.cancelled();
    pin_mut!(dispatch, stopped);
    let _ = future::select(future::select(cancelled, stopped), dispatch).await;
}

#[cfg(all(test, feature = "__internal_in_memory_emulator", feature = "reqwest"))]
mod tests {
    use super::{
        lock_state, ChangeFeedCheckpointPolicy, ChangeFeedMode, ChangeFeedProcessor,
        ChangeFeedStartFrom, ContainerClient, LeaseStoreOptions,
    };
    use crate::{
        change_feed::{
            ChangeFeedLeaseStore, CreateOutcome, DeleteCondition, LeaseStoreContext,
            LeaseStoreError, LeaseStoreListPage, LeaseStoreRecord, LeaseStoreRecordKey,
            ReplaceOutcome,
        },
        options::Region,
        AccountEndpoint, AccountReference, CosmosClient, CosmosClientBuilder, CosmosRuntimeBuilder,
        RoutingStrategy,
    };
    use async_trait::async_trait;
    use azure_core::{
        credentials::Secret,
        http::{Request, StatusCode, Url},
        time::OffsetDateTime,
    };
    use azure_data_cosmos_driver::{
        change_feed::processor::ProcessorState,
        in_memory_emulator::{
            ContainerConfig, InMemoryEmulatorHttpClient, RequestObserver, VirtualAccountConfig,
            VirtualRegion,
        },
    };
    use futures::FutureExt;
    use serde::{Deserialize, Deserializer};
    use serde_json::{json, Value};
    use std::{
        collections::{HashMap, VecDeque},
        panic::{resume_unwind, AssertUnwindSafe},
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::{sync::Notify, time::timeout};
    use tracing::{
        field::{Field, Visit},
        instrument::WithSubscriber,
        Event, Subscriber,
    };
    use tracing_subscriber::{
        layer::{Context, SubscriberExt},
        Layer,
    };

    const PANIC_MARKER: &str = "billing order deserializer panic";
    const RENEWAL: Duration = Duration::from_secs(1);
    const WAIT: Duration = Duration::from_secs(10);

    #[derive(Default, Debug)]
    struct ServiceRequests(Mutex<Vec<String>>);

    impl RequestObserver for ServiceRequests {
        fn on_request(&self, request: &Request) {
            self.0.lock().unwrap().push(request.url().path().into());
        }
    }

    #[tokio::test]
    async fn full_fidelity_rejects_historical_starts_without_service_requests() {
        let requests = Arc::new(ServiceRequests::default());
        let (orders, leases) = timeout(WAIT, orders_and_leases(requests.clone()))
            .await
            .expect("orders and leases setup timed out");
        requests.0.lock().unwrap().clear();

        for start in [
            ChangeFeedStartFrom::Beginning,
            ChangeFeedStartFrom::PointInTime(OffsetDateTime::UNIX_EPOCH),
        ] {
            let result = ChangeFeedProcessor::<Value>::builder(
                orders.clone(),
                LeaseStoreOptions::cosmos_db(leases.clone()),
                "billing",
                "worker-a",
                ChangeFeedMode::AllVersionsAndDeletes,
                |_, _| async { Ok(()) },
            )
            .with_start_from(start.clone())
            .build();

            assert_eq!(
                result.unwrap_err().status().status_code(),
                StatusCode::BadRequest,
                "unexpected status for {start:?}"
            );
            assert!(
                requests.0.lock().unwrap().is_empty(),
                "service request for {start:?}"
            );
        }
    }

    async fn orders_and_leases(
        requests: Arc<ServiceRequests>,
    ) -> (ContainerClient, ContainerClient) {
        let client = emulator_client(requests, &[("orders", "/pk"), ("leases", "/id")]).await;
        let db = client.database_client("db");
        (
            db.container_client("orders", None).await.unwrap(),
            db.container_client("leases", None).await.unwrap(),
        )
    }

    async fn emulator_client(
        requests: Arc<ServiceRequests>,
        containers: &[(&str, &str)],
    ) -> CosmosClient {
        let endpoint = "https://eastus.emulator.local";
        let account = VirtualAccountConfig::new(vec![VirtualRegion::new(
            "East US",
            Url::parse(endpoint).unwrap(),
        )])
        .unwrap();
        let emulator =
            Arc::new(InMemoryEmulatorHttpClient::new(account).with_request_observer(requests));
        emulator.store().create_database("db");
        for &(name, path) in containers {
            emulator.store().create_container_with_config(
                "db",
                name,
                path.into(),
                ContainerConfig::new()
                    .with_partition_count(1)
                    .build()
                    .unwrap(),
            );
        }
        let runtime = CosmosRuntimeBuilder::from(emulator.runtime_builder())
            .build()
            .await
            .unwrap();
        CosmosClientBuilder::new()
            .with_runtime(runtime)
            .build(
                AccountReference::with_authentication_key(
                    endpoint.parse::<AccountEndpoint>().unwrap(),
                    Secret::new("dGVzdGtleQ=="),
                ),
                RoutingStrategy::ProximityTo(Region::EAST_US),
            )
            .await
            .unwrap()
    }

    #[derive(Clone, Default)]
    struct DispatchPanic(Arc<std::sync::atomic::AtomicBool>);

    impl Visit for DispatchPanic {
        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "phase" && value == "dispatch_panic" {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
    }

    impl<S: Subscriber> Layer<S> for DispatchPanic {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            if event.metadata().target() == "azure_data_cosmos::change_feed" {
                event.record(&mut self.clone());
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dispatch_task_panic_stops_the_processor() {
        let (_, orders) = timeout(WAIT, orders_with_one_item(Arc::default()))
            .await
            .expect("orders setup timed out");
        let store = Arc::new(RecordingStore::default());
        let reported = DispatchPanic::default();
        let subscriber = tracing_subscriber::registry().with(reported.clone());
        let unwound = DESERIALIZER_UNWOUND.with(Arc::clone);
        let processor = ChangeFeedProcessor::<PanickingOrder>::builder(
            orders,
            LeaseStoreOptions::custom(store.clone()),
            "billing",
            "worker-a",
            ChangeFeedMode::LatestVersion,
            |_, _| async { Ok(()) },
        )
        .with_start_from(ChangeFeedStartFrom::Beginning)
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_lease_renew_interval(RENEWAL)
        .build()
        .unwrap();

        let exercise = async {
            processor
                .start()
                .with_subscriber(subscriber)
                .await
                .expect("billing startup failed");
            unwound.notified().await;
            let dispatch_receiver_dropped = lock_state(&processor.dispatch_state)
                .active
                .as_ref()
                .and_then(|active| active.cancel_dispatch.as_ref())
                .is_some_and(|sender| sender.is_canceled());
            let reads_at_unwind = store.activity().reads;
            eprintln!(
                "Witness: {PANIC_MARKER}; dispatch receiver dropped={dispatch_receiver_dropped}"
            );

            // The SDK owns the driver's clock. Advance its Tokio timers only after
            // the actual panic, and observe state rather than inferring it from a timer.
            tokio::time::pause();
            let _ = timeout(RENEWAL * 3, async {
                while processor.runtime.status().state != ProcessorState::Stopped {
                    store.changed.notified().await;
                }
            })
            .await;
            let state = processor.runtime.status().state;
            let activity = store.activity();
            let renewed_after_stop = if state == ProcessorState::Stopped {
                Some(
                    timeout(RENEWAL * 2, async {
                        while store.activity().renewals == activity.renewals {
                            store.changed.notified().await;
                        }
                    })
                    .await
                    .is_ok(),
                )
            } else {
                None
            };
            tokio::time::resume();

            // Observe automatic shutdown before an explicit stop can hide a stuck run.
            let diagnostic = reported.0.load(std::sync::atomic::Ordering::Acquire);
            eprintln!(
                "Before cleanup: state={state:?}, activity={activity:?}, fresh renewal after unwind={}, \
                 renewal after Stopped={renewed_after_stop:?}, dispatch panic diagnostic={diagnostic}",
                activity.last_renewal_read > reads_at_unwind
            );
            assert_eq!(
                state,
                ProcessorState::Stopped,
                "dispatch panic left the processor active"
            );
            assert!(
                !activity.checkpoint_advanced,
                "failed batch advanced the durable checkpoint"
            );
            assert!(!activity.release_attempted, "shutdown tried to release -FF");
            assert_eq!(
                activity.reads, reads_at_unwind,
                "shutdown issued another processing lease read"
            );
            assert_eq!(
                renewed_after_stop,
                Some(false),
                "renewed a lease after shutdown"
            );
            assert!(
                diagnostic,
                "SDK did not report phase=dispatch_panic for this run"
            );
        };

        let outcome = AssertUnwindSafe(timeout(WAIT, exercise))
            .catch_unwind()
            .await;
        let cleanup = timeout(WAIT, processor.stop()).await;
        eprintln!(
            "Explicit cleanup: stopped cleanly={}, state={:?}, activity={:?}",
            matches!(cleanup, Ok(Ok(()))),
            processor.runtime.status().state,
            store.activity()
        );
        outcome
            .unwrap_or_else(|panic| resume_unwind(panic))
            .expect("timed out observing the dispatch panic");
        cleanup.expect("stop timed out").expect("stop failed");
    }

    // Serde supplies no per-call context. The current-thread executor keeps this
    // passive unwind witness local to the test, without a process-wide panic hook.
    thread_local! {
        static DESERIALIZER_UNWOUND: Arc<Notify> = Arc::new(Notify::new());
    }

    struct PanickingOrder;

    impl<'de> Deserialize<'de> for PanickingOrder {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            let document = Value::deserialize(deserializer)?;
            if document["id"] == "order-1" {
                let _witness = UnwindWitness;
                panic!("{PANIC_MARKER}");
            }
            Ok(Self)
        }
    }

    struct UnwindWitness;

    impl Drop for UnwindWitness {
        fn drop(&mut self) {
            if std::thread::panicking() {
                DESERIALIZER_UNWOUND.with(|signal| signal.notify_one());
            }
        }
    }

    async fn orders_with_one_item(
        requests: Arc<ServiceRequests>,
    ) -> (CosmosClient, ContainerClient) {
        let client = emulator_client(requests, &[("orders", "/pk")]).await;
        let orders = client
            .database_client("db")
            .container_client("orders", None)
            .await
            .unwrap();
        orders
            .create_item(
                "customer-1",
                "order-1",
                &json!({"id": "order-1", "pk": "customer-1"}),
                None,
            )
            .await
            .unwrap();
        (client, orders)
    }

    #[derive(Clone, Debug, Default)]
    struct LeaseActivity {
        reads: u32,
        renewals: u32,
        last_renewal_read: u32,
        checkpoint_advanced: bool,
        release_attempted: bool,
    }

    #[derive(Default)]
    struct RecordingStore {
        records: Mutex<HashMap<String, LeaseStoreRecord>>,
        activity: Mutex<LeaseActivity>,
        changed: Notify,
        checkpoint_failures: Mutex<VecDeque<LeaseStoreError>>,
    }

    impl RecordingStore {
        fn activity(&self) -> LeaseActivity {
            self.activity.lock().unwrap().clone()
        }

        async fn wait_for_checkpoint(&self) {
            while !self.activity().checkpoint_advanced {
                self.changed.notified().await;
            }
        }

        fn processing_lease(&self) -> LeaseStoreRecord {
            self.records.lock().unwrap()["-FF"].clone()
        }
    }

    mod alerts {
        use super::{
            orders_with_one_item, ChangeFeedCheckpointPolicy, ChangeFeedMode, ChangeFeedProcessor,
            ChangeFeedStartFrom, LeaseStoreError, LeaseStoreOptions, RecordingStore,
            ServiceRequests, RENEWAL, WAIT,
        };
        use crate::{change_feed::ChangeFeedProcessorAlert, CosmosError, CosmosStatus, ResourceId};
        use azure_core::{
            http::StatusCode,
            time::{parse_rfc3339, OffsetDateTime},
        };
        use azure_data_cosmos_driver::{diagnostics::DiagnosticsContext, models::ActivityId};
        use futures::FutureExt;
        use serde_json::Value;
        use std::{
            future::Future,
            panic::{resume_unwind, AssertUnwindSafe},
            sync::{
                atomic::{AtomicBool, AtomicUsize, Ordering},
                Arc, Mutex,
            },
            time::Duration,
        };
        use tokio::{
            sync::{mpsc, Notify},
            time::timeout,
        };

        fn checkpoint_rejection(sub_status: u16, retry_after: Duration) -> LeaseStoreError {
            let diagnostics = DiagnosticsContext::for_testing(ActivityId::from_static(
                "00112233-4455-4677-8899-aabbccddeeff",
            ));
            let error = CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::BadRequest).with_sub_status(sub_status))
                .with_message(
                    "private-error order-1 customer-1 private-continuation private-session private-occ",
                )
                .with_diagnostics(Arc::new(diagnostics))
                .build();
            LeaseStoreError::permanent(error)
                .with_write_not_applied()
                .with_retry_after(retry_after)
        }

        struct PendingDelivery(Arc<Notify>);
        impl Drop for PendingDelivery {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        async fn stop_after(
            worker: &ChangeFeedProcessor<Value>,
            store: &RecordingStore,
            gate: Option<&Notify>,
            wait: Duration,
            run: impl Future<Output = ()>,
        ) {
            let outcome = AssertUnwindSafe(timeout(wait, run)).catch_unwind().await;
            if let Some(gate) = gate {
                gate.notify_one();
            }
            let cleanup = timeout(wait, worker.stop()).await;
            if !matches!(outcome, Ok(Ok(()))) {
                eprintln!(
                    "billing worker-a lease -FF: activity={:?}, remaining checkpoint faults={}, dropped alerts={}",
                    store.activity(),
                    store.checkpoint_failures.lock().unwrap().len(),
                    worker.runtime.status().dropped_alerts,
                );
            }
            if !matches!(cleanup, Ok(Ok(()))) {
                eprintln!(
                    "billing worker-a cleanup failed; state={:?}",
                    worker.runtime.status().state
                );
            }
            outcome
                .unwrap_or_else(|e| resume_unwind(e))
                .expect("billing worker-a timed out waiting for delivery or checkpoint on -FF");
            cleanup.expect("alert cleanup timed out").unwrap();
        }

        fn details(alert: &ChangeFeedProcessorAlert) -> Value {
            serde_json::from_str(alert.details()).unwrap()
        }

        #[tokio::test]
        async fn no_handler_has_no_subscription() {
            let (_, orders) = timeout(WAIT, orders_with_one_item(Arc::default()))
                .await
                .expect("orders setup timed out");
            let store = Arc::new(RecordingStore::default());
            store
                .checkpoint_failures
                .lock()
                .unwrap()
                .push_back(checkpoint_rejection(1, Duration::from_millis(25)));
            let worker = ChangeFeedProcessor::<Value>::builder(
                orders,
                LeaseStoreOptions::custom(store.clone()),
                "billing",
                "worker-a",
                ChangeFeedMode::LatestVersion,
                |_, _| async { Ok(()) },
            )
            .with_start_from(ChangeFeedStartFrom::Beginning)
            .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
            .with_feed_poll_delay(Duration::from_millis(200))
            .with_lease_renew_interval(RENEWAL)
            .build()
            .unwrap();

            stop_after(&worker, &store, None, WAIT, async {
                worker.start().await.unwrap();

                assert!(worker.alerts.is_none());
                store.wait_for_checkpoint().await;
                assert!(store.checkpoint_failures.lock().unwrap().is_empty());
                assert_eq!(worker.runtime.status().dropped_alerts, 0);
            })
            .await;
        }

        #[tokio::test]
        async fn delayed_delivery_uses_occurrence_time_and_safe_source_identity() {
            enum Source {
                ByName,
                ByRid,
            }

            for (source, expected_database) in [(Source::ByName, Some("db")), (Source::ByRid, None)]
            {
                let requests = Arc::new(ServiceRequests::default());
                let (client, orders) = timeout(WAIT, orders_with_one_item(requests.clone()))
                    .await
                    .expect("orders setup timed out");
                let store = Arc::new(RecordingStore::default());
                let retry_after = Duration::from_millis(25);
                store.checkpoint_failures.lock().unwrap().extend([
                    checkpoint_rejection(1, retry_after),
                    checkpoint_rejection(2, retry_after),
                    LeaseStoreError::permanent("private-error private-session")
                        .with_write_not_applied()
                        .with_retry_after(retry_after),
                ]);
                let (tx, mut entered) = mpsc::unbounded_channel();
                let resume = Arc::new(Notify::new());
                let gate = resume.clone();
                let first = AtomicBool::new(true);
                let hold_first_alert = move |alert| {
                    tx.send(alert).unwrap();
                    let block = first.swap(false, Ordering::SeqCst);
                    let gate = gate.clone();
                    async move {
                        if block {
                            gate.notified().await;
                        }
                    }
                };
                let builder = ChangeFeedProcessor::<Value>::builder(
                    orders.clone(),
                    LeaseStoreOptions::custom(store.clone()),
                    "billing",
                    "worker-a",
                    ChangeFeedMode::LatestVersion,
                    |_, _| async { Ok(()) },
                )
                .with_start_from(ChangeFeedStartFrom::Beginning)
                .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
                .with_feed_poll_delay(Duration::from_millis(200))
                .with_lease_renew_interval(RENEWAL);
                let worker = match source {
                    Source::ByName => builder
                        .with_alert_handler(hold_first_alert)
                        .build()
                        .unwrap(),
                    Source::ByRid => {
                        // The emulator cannot refresh routing by RID. Use the real RID
                        // subscription with the same container's name-based runtime.
                        let reference = orders.container_reference();
                        let db = client.database_client(ResourceId::from(reference.database_rid()));
                        let by_rid = timeout(
                            WAIT,
                            db.container_client(ResourceId::from(reference.rid()), None),
                        )
                        .await
                        .expect("RID lookup timed out")
                        .unwrap();
                        assert_eq!(by_rid.container_reference().rid(), reference.rid());
                        let mut by_id = ChangeFeedProcessor::<Value>::builder(
                            by_rid,
                            LeaseStoreOptions::custom(store.clone()),
                            "billing",
                            "worker-a",
                            ChangeFeedMode::LatestVersion,
                            |_, _| async { Ok(()) },
                        )
                        .with_alert_handler(hold_first_alert)
                        .build()
                        .unwrap();
                        let mut worker = builder.build().unwrap();
                        worker.alerts = by_id.alerts.take();
                        worker
                    }
                };

                stop_after(&worker, &store, Some(&resume), WAIT, async {
                    worker.start().await.unwrap();
                    let first = entered.recv().await.expect("missing first alert");
                    let first = details(&first);
                    assert_eq!(first["subStatusCode"], 1);
                    let first_occurrence =
                        parse_rfc3339(first["timestamp"].as_str().unwrap()).unwrap();
                    store.wait_for_checkpoint().await;
                    let before_delivery = OffsetDateTime::now_utc();
                    let calls = requests.0.lock().unwrap().len();
                    let reads = store.activity().reads;
                    assert!(entered.try_recv().is_err(), "delivery was not serial");

                    resume.notify_one();
                    let with_metadata = entered.recv().await.expect("missing Cosmos failure");
                    let without_metadata = entered.recv().await.expect("missing plain failure");
                    let metadata = details(&with_metadata);
                    assert_eq!(metadata["statusCode"], 400);
                    assert_eq!(metadata["subStatusCode"], 2);
                    assert_eq!(
                        metadata["activityId"],
                        "00112233-4455-4677-8899-aabbccddeeff"
                    );
                    let plain = details(&without_metadata);
                    for key in ["statusCode", "subStatusCode", "activityId"] {
                        assert!(
                            plain.get(key).is_none(),
                            "unexpected {key} on plain failure"
                        );
                    }
                    for (alert, data) in [(&with_metadata, metadata), (&without_metadata, plain)] {
                        // The emulator takes AccountProperties.id from the endpoint's first label.
                        assert_eq!(alert.account_id(), "eastus");
                        assert_eq!(alert.database_name(), expected_database);
                        assert_eq!(alert.container_name(), "orders");
                        assert_eq!(alert.workload_name(), "billing");
                        assert_eq!(alert.worker_name(), "worker-a");
                        assert_eq!(alert.lease_token(), "-FF");
                        assert_eq!(data["event"], "lease_checkpoint_failed");
                        assert_eq!(data["errorKind"], "permanent");
                        let occurred = parse_rfc3339(data["timestamp"].as_str().unwrap()).unwrap();
                        assert!(
                            (first_occurrence..=before_delivery).contains(&occurred),
                            "occurrence {occurred} outside {first_occurrence}..={before_delivery}"
                        );
                        let debug = format!("{alert:?}");
                        for value in [
                            "private-",
                            "order-1",
                            "customer-1",
                            "billing",
                            "worker-a",
                            "orders",
                            "eastus",
                            "-FF",
                        ] {
                            assert!(!alert.details().contains(value), "sensitive alert details");
                            assert!(!debug.contains(value), "sensitive alert debug output");
                        }
                        assert!(data.as_object().unwrap().keys().all(|key| matches!(
                            key.as_str(),
                            "event"
                                | "timestamp"
                                | "errorKind"
                                | "statusCode"
                                | "subStatusCode"
                                | "activityId"
                        )));
                    }
                    assert_eq!(requests.0.lock().unwrap().len(), calls);
                    assert_eq!(store.activity().reads, reads);
                })
                .await;
            }
        }

        #[tokio::test]
        async fn blocked_delivery_drops_only_the_oldest_pending_alert() {
            let (_, orders) = timeout(WAIT, orders_with_one_item(Arc::default()))
                .await
                .expect("orders setup timed out");
            let store = Arc::new(RecordingStore::default());
            store.checkpoint_failures.lock().unwrap().extend(
                (1..=66).map(|sequence| checkpoint_rejection(sequence, Duration::from_millis(25))),
            );
            let processed = Arc::new(AtomicUsize::new(0));
            let calls = processed.clone();
            let (tx, mut entered) = mpsc::unbounded_channel();
            let first = AtomicBool::new(true);
            let resume = Arc::new(Notify::new());
            let gate = resume.clone();
            let worker = ChangeFeedProcessor::<Value>::builder(
                orders,
                LeaseStoreOptions::custom(store.clone()),
                "billing",
                "worker-a",
                ChangeFeedMode::LatestVersion,
                move |_, _| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { Ok(()) }
                },
            )
            .with_start_from(ChangeFeedStartFrom::Beginning)
            .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
            .with_feed_poll_delay(Duration::from_millis(200))
            .with_lease_renew_interval(RENEWAL)
            .with_alert_handler(move |alert| {
                let block = first.swap(false, Ordering::SeqCst);
                tx.send(alert).unwrap();
                let gate = gate.clone();
                async move {
                    if block {
                        gate.notified().await;
                    }
                }
            })
            .build()
            .unwrap();

            stop_after(&worker, &store, Some(&resume), WAIT, async {
                worker.start().await.unwrap();
                let first = entered.recv().await.expect("missing first alert");
                assert_eq!(details(&first)["subStatusCode"], 1);
                store.wait_for_checkpoint().await;

                assert!(processed.load(Ordering::SeqCst) >= 67);
                assert!(store.activity().renewals > 0);
                assert_eq!(worker.runtime.status().dropped_alerts, 1);
                assert!(entered.try_recv().is_err(), "delivery was not serial");
                resume.notify_one();
                for expected in 3..=66 {
                    let alert = entered.recv().await.expect("missing pending alert");
                    assert_eq!(details(&alert)["subStatusCode"], expected);
                }
                assert!(entered.try_recv().is_err(), "unexpected extra alert");
            })
            .await;
        }

        #[tokio::test]
        async fn invocation_panic_does_not_retry_or_stop_delivery() {
            let (_, orders) = timeout(WAIT, orders_with_one_item(Arc::default()))
                .await
                .expect("orders setup timed out");
            let store = Arc::new(RecordingStore::default());
            let retry_after = Duration::from_millis(25);
            store.checkpoint_failures.lock().unwrap().extend([
                checkpoint_rejection(1, retry_after),
                checkpoint_rejection(2, retry_after),
            ]);
            let (tx, mut entered) = mpsc::unbounded_channel();
            let first = AtomicBool::new(true);
            let worker = ChangeFeedProcessor::<Value>::builder(
                orders,
                LeaseStoreOptions::custom(store.clone()),
                "billing",
                "worker-a",
                ChangeFeedMode::LatestVersion,
                |_, _| async { Ok(()) },
            )
            .with_start_from(ChangeFeedStartFrom::Beginning)
            .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
            .with_feed_poll_delay(Duration::from_millis(200))
            .with_lease_renew_interval(RENEWAL)
            .with_alert_handler(move |alert| {
                tx.send(alert).unwrap();
                if first.swap(false, Ordering::SeqCst) {
                    panic!("injected invocation panic");
                }
                async {}
            })
            .build()
            .unwrap();

            stop_after(&worker, &store, None, WAIT, async {
                worker.start().await.unwrap();

                for expected in [1, 2] {
                    let alert = entered.recv().await.expect("missing checkpoint alert");
                    assert_eq!(details(&alert)["subStatusCode"], expected);
                }
                store.wait_for_checkpoint().await;
                assert!(
                    entered.try_recv().is_err(),
                    "unexpected alert after invocation panic"
                );
            })
            .await;
        }

        #[tokio::test]
        async fn polling_panic_does_not_retry_or_stop_delivery() {
            let (_, orders) = timeout(WAIT, orders_with_one_item(Arc::default()))
                .await
                .expect("orders setup timed out");
            let store = Arc::new(RecordingStore::default());
            let retry_after = Duration::from_millis(25);
            store.checkpoint_failures.lock().unwrap().extend([
                checkpoint_rejection(1, retry_after),
                checkpoint_rejection(2, retry_after),
            ]);
            let (tx, mut entered) = mpsc::unbounded_channel();
            let first = AtomicBool::new(true);
            let polled = Arc::new(Notify::new());
            let first_poll = polled.clone();
            let worker = ChangeFeedProcessor::<Value>::builder(
                orders,
                LeaseStoreOptions::custom(store.clone()),
                "billing",
                "worker-a",
                ChangeFeedMode::LatestVersion,
                |_, _| async { Ok(()) },
            )
            .with_start_from(ChangeFeedStartFrom::Beginning)
            .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
            .with_feed_poll_delay(Duration::from_millis(200))
            .with_lease_renew_interval(RENEWAL)
            .with_alert_handler(move |alert| {
                tx.send(alert).unwrap();
                let panic_on_poll = first.swap(false, Ordering::SeqCst);
                let first_poll = first_poll.clone();
                async move {
                    if panic_on_poll {
                        first_poll.notify_one();
                        panic!("injected polling panic");
                    }
                }
            })
            .build()
            .unwrap();

            stop_after(&worker, &store, None, WAIT, async {
                worker.start().await.unwrap();
                polled.notified().await;

                for expected in [1, 2] {
                    let alert = entered.recv().await.expect("missing checkpoint alert");
                    assert_eq!(details(&alert)["subStatusCode"], expected);
                }
                store.wait_for_checkpoint().await;
                assert!(
                    entered.try_recv().is_err(),
                    "unexpected alert after polling panic"
                );
            })
            .await;
        }

        #[tokio::test]
        async fn handler_rejection_alone_does_not_alert() {
            let (_, orders) = timeout(WAIT, orders_with_one_item(Arc::default()))
                .await
                .expect("orders setup timed out");
            let store = Arc::new(RecordingStore::default());
            store
                .checkpoint_failures
                .lock()
                .unwrap()
                .push_back(checkpoint_rejection(1, Duration::from_millis(25)));
            let processed = Arc::new(AtomicUsize::new(0));
            let calls = processed.clone();
            let (tx, mut entered) = mpsc::unbounded_channel();
            let worker = ChangeFeedProcessor::<Value>::builder(
                orders,
                LeaseStoreOptions::custom(store.clone()),
                "billing",
                "worker-a",
                ChangeFeedMode::LatestVersion,
                move |_, _| {
                    let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
                    async move {
                        if first {
                            return Err(CosmosError::builder()
                                .with_status(CosmosStatus::new(StatusCode::BadRequest))
                                .with_message("handler rejected batch")
                                .build());
                        }
                        Ok(())
                    }
                },
            )
            .with_start_from(ChangeFeedStartFrom::Beginning)
            .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
            .with_feed_poll_delay(Duration::from_millis(200))
            .with_lease_renew_interval(RENEWAL)
            .with_alert_handler(move |alert| {
                tx.send(alert).unwrap();
                async {}
            })
            .build()
            .unwrap();

            stop_after(&worker, &store, None, WAIT, async {
                worker.start().await.unwrap();

                let first = entered.recv().await.expect("missing checkpoint alert");
                assert_eq!(details(&first)["event"], "lease_checkpoint_failed");
                store.wait_for_checkpoint().await;
                assert!(processed.load(Ordering::SeqCst) >= 3);
                assert!(
                    entered.try_recv().is_err(),
                    "handler rejection generated an alert"
                );
            })
            .await;
        }

        #[tokio::test]
        async fn stop_cancels_pending_delivery_and_restart_discards_old_alerts() {
            let (_, orders) = timeout(WAIT, orders_with_one_item(Arc::default()))
                .await
                .expect("orders setup timed out");
            let store = Arc::new(RecordingStore::default());
            let retry_after = Duration::from_millis(25);
            store.checkpoint_failures.lock().unwrap().extend([
                checkpoint_rejection(1, retry_after),
                checkpoint_rejection(2, retry_after),
            ]);
            let expiration = Duration::from_secs(2);
            let leases_at_dispatch = Arc::new(Mutex::new(Vec::new()));
            let observed = leases_at_dispatch.clone();
            let callback_store = store.clone();
            let (tx, mut entered) = mpsc::unbounded_channel();
            let first = AtomicBool::new(true);
            let resume = Arc::new(Notify::new());
            let gate = resume.clone();
            let dropped = Arc::new(Notify::new());
            let cancelled = dropped.clone();
            let worker = ChangeFeedProcessor::<Value>::builder(
                orders.clone(),
                LeaseStoreOptions::custom(store.clone()),
                "billing",
                "worker-a",
                ChangeFeedMode::LatestVersion,
                move |_, _| {
                    observed.lock().unwrap().push((
                        callback_store.processing_lease(),
                        callback_store.activity().reads,
                        OffsetDateTime::now_utc(),
                    ));
                    async { Ok(()) }
                },
            )
            .with_start_from(ChangeFeedStartFrom::Beginning)
            .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
            .with_feed_poll_delay(Duration::from_millis(200))
            .with_lease_renew_interval(RENEWAL)
            .with_lease_expiration_interval(expiration)
            .with_lease_acquire_interval(Duration::from_secs(1))
            .with_alert_handler(move |alert| {
                let block = first.swap(false, Ordering::SeqCst);
                tx.send(alert).unwrap();
                let gate = gate.clone();
                let cancelled = cancelled.clone();
                async move {
                    if block {
                        let _pending = PendingDelivery(cancelled);
                        gate.notified().await;
                    }
                }
            })
            .build()
            .unwrap();

            stop_after(&worker, &store, Some(&resume), WAIT, async {
                worker.start().await.unwrap();
                let first = entered.recv().await.expect("missing first alert");
                assert_eq!(details(&first)["subStatusCode"], 1);
                store.wait_for_checkpoint().await;
                assert!(
                    entered.try_recv().is_err(),
                    "second alert bypassed the gate"
                );

                worker.stop().await.unwrap();
                dropped.notified().await;
                let retained = store.processing_lease();
                let saved: Value = serde_json::from_slice(&retained.payload).unwrap();
                assert_eq!(saved["owner"], "worker-a");
                assert!(!saved["continuation_token"].is_null());
                assert!(!store.activity().release_attempted);
                let heartbeat =
                    parse_rfc3339(saved["last_heartbeat_at"].as_str().unwrap()).unwrap();
                let reads_before_restart = store.activity().reads;
                leases_at_dispatch.lock().unwrap().clear();

                orders
                    .create_item(
                        "customer-1",
                        "order-2",
                        &serde_json::json!({"id":"order-2","pk":"customer-1"}),
                        None,
                    )
                    .await
                    .unwrap();
                store
                    .checkpoint_failures
                    .lock()
                    .unwrap()
                    .push_back(checkpoint_rejection(3, retry_after));
                worker.start().await.unwrap();
                let next = entered.recv().await.expect("missing new-run alert");
                assert_eq!(details(&next)["subStatusCode"], 3);
                assert!(
                    entered.try_recv().is_err(),
                    "unexpected old alert on restart"
                );
                assert_eq!(worker.runtime.status().dropped_alerts, 0);

                // A claim uses the listed version. A renewal or checkpoint would need a point read.
                let snapshots = leases_at_dispatch.lock().unwrap();
                let (claim, reads, dispatched_at) = snapshots.first().expect("no new-run batch");
                assert_eq!(*reads, reads_before_restart);
                assert!(
                    claim.concurrency_token != retained.concurrency_token,
                    "no fresh claim before dispatch"
                );
                let claimed: Value = serde_json::from_slice(&claim.payload).unwrap();
                assert_eq!(claimed["owner"], "worker-a");
                assert!(claimed["continuation_token"] == saved["continuation_token"]);
                assert_eq!(claimed["processed_at"], saved["processed_at"]);
                let claimed_at =
                    parse_rfc3339(claimed["last_heartbeat_at"].as_str().unwrap()).unwrap();
                assert!(
                    claimed_at > heartbeat + expiration && claimed_at <= *dispatched_at,
                    "lease -FF: heartbeat={heartbeat}, claim={claimed_at}, dispatch={dispatched_at}"
                );
            })
            .await;
        }
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for RecordingStore {
        async fn read(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
        ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
            if key.id == "-FF" {
                self.activity.lock().unwrap().reads += 1;
            }
            Ok(self.records.lock().unwrap().get(key.id).cloned())
        }

        async fn list(
            &self,
            _: &LeaseStoreContext,
            _: &str,
            _: Option<&str>,
            _: Option<u32>,
        ) -> Result<LeaseStoreListPage, LeaseStoreError> {
            let records = self.records.lock().unwrap().values().cloned().collect();
            Ok(LeaseStoreListPage::new(records, None))
        }

        async fn create(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
            payload: &[u8],
        ) -> Result<CreateOutcome, LeaseStoreError> {
            let mut records = self.records.lock().unwrap();
            if records.contains_key(key.id) {
                return Ok(CreateOutcome::AlreadyExists);
            }
            records.insert(key.id.into(), LeaseStoreRecord::new(key.id, "1", payload));
            Ok(CreateOutcome::Created("1".into()))
        }

        async fn replace(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
            token: &str,
            payload: &[u8],
        ) -> Result<ReplaceOutcome, LeaseStoreError> {
            let mut records = self.records.lock().unwrap();
            let Some(record) = records.get_mut(key.id) else {
                return Ok(ReplaceOutcome::NotFound);
            };
            let mut activity = self.activity.lock().unwrap();
            if key.id == "-FF" {
                let old: Value = serde_json::from_slice(&record.payload).unwrap();
                let new: Value = serde_json::from_slice(payload).unwrap();
                if old["owner"] == "worker-a"
                    && new["owner"] == "worker-a"
                    && old["continuation_token"] != new["continuation_token"]
                    && record.concurrency_token == token
                {
                    if let Some(failure) = self.checkpoint_failures.lock().unwrap().pop_front() {
                        return Err(failure);
                    }
                }
                if old["owner"] == "worker-a" && new["owner"].is_null() {
                    activity.release_attempted = true;
                } else if old["owner"] == "worker-a"
                    && new["owner"] == "worker-a"
                    && old["continuation_token"] == new["continuation_token"]
                    && old["processed_at"] == new["processed_at"]
                {
                    activity.renewals += 1;
                    activity.last_renewal_read = activity.reads;
                }
                if record.concurrency_token == token && !new["continuation_token"].is_null() {
                    activity.checkpoint_advanced = true;
                }
                self.changed.notify_one();
            }
            if record.concurrency_token != token {
                return Ok(ReplaceOutcome::ConcurrencyMismatch);
            }
            let next = (token.parse::<u64>().unwrap() + 1).to_string();
            *record = LeaseStoreRecord::new(key.id, next.clone(), payload);
            Ok(ReplaceOutcome::Replaced(next))
        }

        async fn delete(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
            condition: DeleteCondition<'_>,
        ) -> Result<(), LeaseStoreError> {
            let mut records = self.records.lock().unwrap();
            if let (Some(record), DeleteCondition::IfMatch(token)) =
                (records.get(key.id), condition)
            {
                if record.concurrency_token != token {
                    return Err(LeaseStoreError::permanent("stale token").with_write_not_applied());
                }
            }
            records.remove(key.id);
            Ok(())
        }
    }
}
