// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Lease discovery, actor supervision, and processor lifecycle.

#[cfg(all(test, feature = "__internal_in_memory_emulator"))]
use crate::change_feed::processor::test_support::{self, observe, Op};
use crate::{
    change_feed::processor::{
        alerts::AlertQueue,
        batch_delivery::{PendingBatch, ReadyBatch},
        change_feed_source::ChangeFeedSource,
        config::{
            log_store_failure, ChangeFeedProcessorConfig, ProcessorState, ProcessorStatusSnapshot,
            StatusRegistry,
        },
        lease_actor::{LeaseActorCompletion, LeaseActorFactory, LeaseActorHandle, LeaseExit},
        lease_persistence::try_acquire,
        lease_store::{
            execute_lease_store_read, CancellationSource, ChangeFeedLeaseStore, LeaseStoreError,
        },
        lease_store_records::{Lease, ObservedLease},
        workload_bootstrap::{BootstrapConfig, BootstrappedWorkload, Bootstrapper},
    },
    clock::Clock,
    driver::CosmosDriver,
    error::{CosmosError, CosmosStatus},
    models::ContainerReference,
};
use async_lock::Semaphore;
use azure_core::http::StatusCode;
use futures::{
    channel::{mpsc, oneshot},
    future::{BoxFuture, Shared},
    stream::{FuturesUnordered, Stream},
    FutureExt, StreamExt,
};
use std::{
    collections::HashMap,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use time::OffsetDateTime;
use tracing::instrument::WithSubscriber;

struct SupervisorActor {
    lease_actor_factory: Arc<LeaseActorFactory>,
    lease_actor_cancellations: HashMap<String, CancellationSource>,
    lease_actor_completions: FuturesUnordered<LeaseActorCompletion>,
    next_scan_at: Instant,
    stop_errors: Vec<String>,
}

impl SupervisorActor {
    async fn run(mut self, stop: CancellationSource) -> crate::error::Result<()> {
        // Keep both the cancellation registry and the join futures outside the unwind.
        if AssertUnwindSafe(self.supervise())
            .catch_unwind()
            .await
            .is_err()
        {
            let run = &self.lease_actor_factory;
            // Wake cleanup I/O first: an actor observing cancellation must not start release.
            run.abort_cleanup.cancel();
            stop.cancel();
            run.status.set_state(ProcessorState::Stopping);
            tracing::error!(target: "azure_data_cosmos::change_feed", event = "cfp.failure",
                phase = "supervisor_panic",
                "change feed supervisor panicked; stopping local tasks");
        }
        self.shutdown().await
    }

    async fn supervise(&mut self) {
        let run = Arc::clone(&self.lease_actor_factory);
        while !run.shutdown.is_cancelled() {
            let delay = self.next_scan_at.saturating_duration_since(run.clock.now());
            let lease_actor_completion = async {
                if self.lease_actor_completions.is_empty() {
                    return futures::future::pending().await;
                }
                self.lease_actor_completions.select_next_some().await
            };
            futures::select_biased! {
                () = run.shutdown.cancelled().fuse() => break,
                (lease_id, result) = lease_actor_completion.fuse() => self.handle_lease_actor_completion(lease_id, result),
                () = run.clock.sleep(delay).fuse() => {
                    #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
                    tests::panic_if_armed();
                    self.discover().await;
                    #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
                    observe(|store| store.mark(Op::ScanDone, ""));
                    self.next_scan_at = run.clock.now() + run.config.lease_acquire_interval;
                }
            }
        }
    }

    async fn discover(&mut self) {
        let run = Arc::clone(&self.lease_actor_factory);
        let key = run.workload_key.as_str();
        let mut cursor: Option<String> = None;
        let mut leases = Vec::new();
        let report = |phase, lease_id: Option<&str>, error: &LeaseStoreError| {
            log_store_failure(
                &run.config.workload_name,
                &run.config.worker_name,
                Some(run.container.rid()),
                lease_id,
                phase,
                error,
                false,
            );
        };
        while !run.shutdown.is_cancelled() {
            let (store, page_cursor) = (&run.store, cursor.as_deref());
            let page = execute_lease_store_read(
                "acquire_list",
                &run.clock,
                Some(&run.shutdown),
                |ctx| async move { store.list(&ctx, key, page_cursor, None).await },
            )
            .await;
            let page = match page {
                Ok(page) => page,
                Err(err) => {
                    if !run.shutdown.is_cancelled() {
                        report("acquire_list", None, &err);
                    }
                    return;
                }
            };
            for record in page.records {
                if run.shutdown.is_cancelled() {
                    return;
                }
                let id = record.id.clone();
                match ObservedLease::parse(record, run.config.feed_mode) {
                    Ok(Some(observed)) => leases.push(observed),
                    Ok(None) => continue,
                    Err(err) => {
                        report("acquire_list", Some(&id), &LeaseStoreError::permanent(err));
                        continue;
                    }
                };
            }
            match page.continuation {
                None => break,
                Some(next) if next.is_empty() || Some(next.as_str()) == page_cursor => {
                    report(
                        "acquire_list",
                        None,
                        &LeaseStoreError::permanent(std::io::Error::other(
                            "invalid listing continuation",
                        )),
                    );
                    return;
                }
                Some(next) => cursor = Some(next),
            }
        }
        run.status.set_total_leases_seen(leases.len());
        for observed in leases {
            if run.shutdown.is_cancelled() {
                return;
            }
            let lease = &observed.lease;
            if self.lease_actor_cancellations.contains_key(&lease.id)
                || !eligible(
                    lease,
                    #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
                    test_support::discovery_time(OffsetDateTime::now_utc()),
                    #[cfg(not(all(test, feature = "__internal_in_memory_emulator")))]
                    OffsetDateTime::now_utc(),
                    run.config.lease_expiration_interval,
                )
            {
                continue;
            }
            let lease_id = lease.id.clone();
            match try_acquire(
                run.store.as_ref(),
                key,
                observed,
                &run.config,
                &run.clock,
                &run.shutdown,
            )
            .await
            {
                Ok(Some((owned, started))) if !run.shutdown.is_cancelled() => {
                    let lease_actor_handle = run.start(owned, started);
                    self.register_lease_actor(lease_id, lease_actor_handle);
                }
                Ok(_) => {}
                Err(err) => report("acquire_lease", Some(&lease_id), &err),
            }
        }
    }

    fn register_lease_actor(&mut self, lease_id: String, lease_actor_handle: LeaseActorHandle) {
        #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
        observe(|store| store.registered(&lease_id, &lease_actor_handle.cancellation));
        self.lease_actor_cancellations
            .insert(lease_id.clone(), lease_actor_handle.cancellation);
        self.lease_actor_completions
            .push(lease_actor_handle.completion);
        let run = &self.lease_actor_factory;
        tracing::info!(target: "azure_data_cosmos::change_feed", event = "cfp.lease_acquired",
            workload_name = %run.config.workload_name, worker_name = %run.config.worker_name,
            container_rid = %run.container.rid(), lease_token = %lease_id, "acquired change feed lease");
    }

    fn handle_lease_actor_completion(
        &mut self,
        lease_id: String,
        outcome: crate::error::Result<LeaseExit>,
    ) {
        let run = &self.lease_actor_factory;
        run.status.remove_lease(&lease_id);
        self.lease_actor_cancellations.remove(&lease_id);
        #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
        observe(|store| store.mark(Op::Finished, &lease_id));
        let join_failed = outcome.is_err();
        match outcome {
            Ok(LeaseExit::Ended(Ok(()))) => {}
            Ok(LeaseExit::LeaseRetired) => {
                if !run.shutdown.is_cancelled() {
                    self.next_scan_at = run.clock.now();
                }
            }
            Err(error) | Ok(LeaseExit::Ended(Err(error))) => {
                tracing::warn!(target: "azure_data_cosmos::change_feed", event = "cfp.failure",
                    phase = "lease_actor", lease_token = %lease_id, status = ?error.status(), "lease actor failed");
                if join_failed {
                    self.stop_errors
                        .push(format!("lease '{lease_id}': {error}"));
                }
            }
        }
    }

    async fn shutdown(&mut self) -> crate::error::Result<()> {
        for lease_actor_cancellation in self.lease_actor_cancellations.values() {
            lease_actor_cancellation.cancel();
        }
        while let Some((lease_id, outcome)) = self.lease_actor_completions.next().await {
            self.handle_lease_actor_completion(lease_id, outcome);
        }
        let run = &self.lease_actor_factory;
        if let Some(alerts) = &run.alerts {
            alerts.close();
        }
        tracing::info!(target: "azure_data_cosmos::change_feed", event = "cfp.run_stopped",
            workload_name = %run.config.workload_name, worker_name = %run.config.worker_name,
            container_rid = %run.container.rid(), error_count = self.stop_errors.len(),
            "change feed processor stopped");
        if self.stop_errors.is_empty() {
            Ok(())
        } else {
            Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                .with_message(format!(
                    "change feed processor stop completed with errors: {}",
                    self.stop_errors.join("; ")
                ))
                .build())
        }
    }
}

fn eligible(lease: &Lease, now: OffsetDateTime, expiration: Duration) -> bool {
    lease.owner.is_none()
        || lease
            .last_heartbeat_at
            .is_some_and(|heartbeat| now - heartbeat > expiration)
}

#[derive(Clone, Debug)]
struct SharedStopError {
    status: CosmosStatus,
    message: String,
}

impl SharedStopError {
    fn missing_completion(_: oneshot::Canceled) -> Self {
        Self {
            status: CosmosStatus::new(StatusCode::InternalServerError),
            message: "processor task exited without confirming termination".into(),
        }
    }

    fn from_cosmos_error(err: &CosmosError) -> Self {
        Self {
            status: err.status(),
            message: err.to_string(),
        }
    }

    fn into_cosmos_error(self) -> CosmosError {
        CosmosError::builder()
            .with_status(self.status)
            .with_message(self.message)
            .build()
    }
}

type BatchReceiver = Arc<async_lock::Mutex<mpsc::UnboundedReceiver<PendingBatch>>>;
type RunCompletion = Shared<BoxFuture<'static, Result<(), SharedStopError>>>;

struct RunningHandle {
    stop_source: CancellationSource,
    supervisor_actor_join: BoxFuture<'static, crate::error::Result<()>>,
    batch_rx: BatchReceiver,
}

enum RuntimeLifecycle {
    Stopped,
    Starting {
        cancel: CancellationSource,
        done: RunCompletion,
    },
    Running {
        stop_source: CancellationSource,
        batch_rx: BatchReceiver,
        done: RunCompletion,
    },
    Stopping {
        done: RunCompletion,
    },
}

/// Drop guard that cancels an in-progress `start().await` if its future is
/// dropped before startup finishes.
struct StartFutureCancelGuard {
    cancel: CancellationSource,
    armed: bool,
}

impl StartFutureCancelGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartFutureCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cancel.cancel();
        }
    }
}

/// Driver-level runtime coordinating bootstrap, lease ownership, bounded
/// polling, batch delivery, and non-blocking status snapshots.
pub struct DriverProcessorRuntime {
    config: Arc<ChangeFeedProcessorConfig>,
    monitored_container: ContainerReference,
    store: Arc<dyn ChangeFeedLeaseStore>,
    bootstrapper: Arc<Bootstrapper>,
    source: Arc<dyn ChangeFeedSource>,
    clock: Clock,
    status: StatusRegistry,
    lifecycle: Arc<Mutex<RuntimeLifecycle>>,
}

impl std::fmt::Debug for DriverProcessorRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DriverProcessorRuntime")
            .field("config", &self.config.summary())
            .field("state", &self.status.snapshot().state)
            .finish_non_exhaustive()
    }
}

impl DriverProcessorRuntime {
    /// Constructs a validated driver runtime wired directly to a [`CosmosDriver`](crate::driver::CosmosDriver).
    pub fn for_cosmos_driver(
        config: ChangeFeedProcessorConfig,
        monitored_container: ContainerReference,
        store: Arc<dyn ChangeFeedLeaseStore>,
        driver: Arc<crate::driver::CosmosDriver>,
    ) -> crate::error::Result<Self> {
        let source: Arc<dyn ChangeFeedSource> = Arc::clone(&driver) as _;
        Self::for_cosmos_driver_with_source(config, monitored_container, store, driver, source)
    }

    /// Constructs a validated driver runtime wired to a [`CosmosDriver`](crate::driver::CosmosDriver)
    /// for bootstrap topology discovery and a custom [`ChangeFeedSource`] wrapper
    /// (for example to observe source-read diagnostics in the SDK layer).
    pub fn for_cosmos_driver_with_source(
        config: ChangeFeedProcessorConfig,
        monitored_container: ContainerReference,
        store: Arc<dyn ChangeFeedLeaseStore>,
        driver: Arc<crate::driver::CosmosDriver>,
        source: Arc<dyn ChangeFeedSource>,
    ) -> crate::error::Result<Self> {
        Self::new(
            config,
            monitored_container,
            store,
            driver,
            source,
            Clock::default(),
        )
    }

    /// Constructs a validated driver runtime in [`ProcessorState::Stopped`]
    /// with injectable topology, source, and clock seams.
    pub(crate) fn new(
        config: ChangeFeedProcessorConfig,
        monitored_container: ContainerReference,
        store: Arc<dyn ChangeFeedLeaseStore>,
        driver: Arc<CosmosDriver>,
        source: Arc<dyn ChangeFeedSource>,
        clock: Clock,
    ) -> crate::error::Result<Self> {
        config.validate()?;
        let status = StatusRegistry::new(&config, clock.clone());
        Ok(Self {
            config: Arc::new(config),
            monitored_container,
            bootstrapper: Arc::new(Bootstrapper::new(store.clone(), driver, clock.clone())),
            store,
            source,
            clock,
            status,
            lifecycle: Arc::new(Mutex::new(RuntimeLifecycle::Stopped)),
        })
    }

    /// Returns `true` when the runtime is currently [`ProcessorState::Running`].
    pub fn is_started(&self) -> bool {
        let guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        matches!(&*guard, RuntimeLifecycle::Running { stop_source, .. } if !stop_source.is_cancelled())
    }

    /// Captures a non-blocking, zero-I/O worker health snapshot.
    pub fn status(&self) -> ProcessorStatusSnapshot {
        self.status.snapshot()
    }

    /// Waits for cancellation of the current run, independently of batch and alert delivery.
    #[doc(hidden)]
    pub async fn cancelled(&self) {
        let signal = {
            let guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                RuntimeLifecycle::Running { stop_source, .. } => stop_source.signal(),
                _ => return,
            }
        };
        signal.cancelled().await;
    }

    /// Starts an SDK worker and returns its source account ID and single alert stream.
    #[doc(hidden)]
    pub async fn start_with_alerts(
        &self,
    ) -> crate::error::Result<(
        String,
        impl Stream<Item = (String, String)> + Send + 'static + use<>,
    )> {
        let alerts = Arc::new(AlertQueue::new(self.status.clone()));
        let account_id = self
            .start_run(Some(Arc::clone(&alerts)))
            .await?
            .ok_or_else(|| {
                CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                    .with_message("cannot attach alerts to an existing run")
                    .build()
            })?;
        Ok((account_id, alerts.into_stream()))
    }

    /// Starts the processor by validating the lease store, bootstrapping
    /// workload leases if needed, and launching background polling tasks.
    ///
    /// Calling `start()` while already running is a no-op returning `Ok(())`.
    /// On failure, the runtime settles back to [`ProcessorState::Stopped`]
    /// before returning `Err` so an immediate retry can succeed.
    ///
    /// # Errors
    ///
    /// Returns `500 InternalServerError` if a `start()` or `stop()` transition
    /// is already in progress, `408 RequestTimeout` if cancelled by `stop()`,
    /// or the underlying lease store or service error if bootstrap fails.
    pub async fn start(&self) -> crate::error::Result<()> {
        self.start_run(None).await.map(|_| ())
    }

    async fn start_run(
        &self,
        alerts: Option<Arc<AlertQueue>>,
    ) -> crate::error::Result<Option<String>> {
        let (start_cancel, result_rx) = {
            let mut guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                RuntimeLifecycle::Running { stop_source, .. } if !stop_source.is_cancelled() => {
                    return Ok(None)
                }
                RuntimeLifecycle::Running { .. }
                | RuntimeLifecycle::Starting { .. }
                | RuntimeLifecycle::Stopping { .. } => {
                    return Err(CosmosError::builder()
                        .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                        .with_message(
                            "cannot start change feed processor while a start or stop transition is in progress",
                        )
                        .build());
                }
                RuntimeLifecycle::Stopped => {}
            }

            let start_cancel = CancellationSource::new();
            let (done_tx, done_rx) = oneshot::channel::<Result<(), SharedStopError>>();
            let (result_tx, result_rx) = oneshot::channel::<crate::error::Result<Option<String>>>();

            let done_shared: RunCompletion =
                async move { done_rx.await.map_err(SharedStopError::missing_completion)? }
                    .boxed()
                    .shared();

            *guard = RuntimeLifecycle::Starting {
                cancel: start_cancel.clone(),
                done: done_shared.clone(),
            };
            self.status.set_state(ProcessorState::Starting);

            // Spawn startup on the async runtime so dropping the caller's
            // `start().await` future cancels cleanly while keeping cleanup tracked.
            let lifecycle = Arc::clone(&self.lifecycle);
            let config = Arc::clone(&self.config);
            let monitored_container = self.monitored_container.clone();
            let store = Arc::clone(&self.store);
            let bootstrapper = Arc::clone(&self.bootstrapper);
            let source = Arc::clone(&self.source);
            let clock = self.clock.clone();
            let status = self.status.clone();
            let cancel_sig = start_cancel.signal();
            let dispatch = tracing::dispatcher::get_default(Clone::clone);

            drop(
                azure_core::async_runtime::get_async_runtime().spawn(Box::pin(
                    tracing::Instrument::in_current_span(async move {
                        let boot_cfg = BootstrapConfig {
                            workload_name: config.workload_name.clone(),
                            worker_name: config.worker_name.clone(),
                            feed_mode: config.feed_mode,
                            container: monitored_container,
                            lease_verification_enabled_on_restart: config
                                .lease_verification_enabled_on_restart,
                        };

                        let boot_res = bootstrapper.bootstrap(&boot_cfg, Some(&cancel_sig)).await;

                        match boot_res {
                            Ok(bootstrapped) if !cancel_sig.is_cancelled() => {
                                let account_id = alerts
                                    .as_ref()
                                    .map(|_| bootstrapped.workload_identity.account_id.clone());
                                let running = spawn_running_runtime(
                                    Arc::clone(&config),
                                    bootstrapped,
                                    store,
                                    source,
                                    status.clone(),
                                    alerts,
                                    clock,
                                );

                                let admitted = {
                                    let mut lc =
                                        lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                                    if matches!(*lc, RuntimeLifecycle::Starting { .. })
                                        && !cancel_sig.is_cancelled()
                                    {
                                        *lc = RuntimeLifecycle::Running {
                                            stop_source: running.stop_source.clone(),
                                            batch_rx: Arc::clone(&running.batch_rx),
                                            done: done_shared.clone(),
                                        };
                                        if !running.stop_source.is_cancelled() {
                                            status.set_state(ProcessorState::Running);
                                        }
                                        true
                                    } else {
                                        false
                                    }
                                };

                                let cancelled_start = if admitted {
                                    let _ = result_tx.send(Ok(account_id));
                                    None
                                } else {
                                    running.stop_source.cancel();
                                    Some(result_tx)
                                };
                                // The startup task owns the join even when no caller asks to stop.
                                let result = finish_run(running)
                                    .await
                                    .map_err(|err| SharedStopError::from_cosmos_error(&err));
                                {
                                    let mut lc =
                                        lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                                    if result.is_ok() {
                                        *lc = RuntimeLifecycle::Stopped;
                                        status.set_state(ProcessorState::Stopped);
                                    } else {
                                        *lc = RuntimeLifecycle::Stopping { done: done_shared };
                                        status.set_state(ProcessorState::Stopping);
                                    }
                                }
                                let _ = done_tx.send(result);
                                if let Some(result_tx) = cancelled_start {
                                    let _ = result_tx.send(Err(CosmosError::builder()
                                        .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
                                        .with_message(
                                            "change feed processor startup cancelled by stop",
                                        )
                                        .build()));
                                }
                            }
                            Ok(_) => {
                                // Cancelled just after bootstrap returned Ok.
                                {
                                    let mut lc =
                                        lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                                    *lc = RuntimeLifecycle::Stopped;
                                    status.set_state(ProcessorState::Stopped);
                                }
                                let _ = done_tx.send(Ok(()));
                                let _ = result_tx.send(Err(CosmosError::builder()
                                    .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
                                    .with_message("change feed processor startup cancelled")
                                    .build()));
                            }
                            Err(err) => {
                                // A bootstrap error belongs to start, not to a concurrent
                                // stop waiting for confirmation that startup terminated.
                                {
                                    let mut lc =
                                        lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                                    *lc = RuntimeLifecycle::Stopped;
                                    status.set_state(ProcessorState::Stopped);
                                }
                                let _ = done_tx.send(Ok(()));
                                let _ = result_tx.send(Err(err));
                            }
                        }
                    })
                    .with_subscriber(dispatch),
                )),
            );

            (start_cancel, result_rx)
        };

        let mut cancel_guard = StartFutureCancelGuard {
            cancel: start_cancel,
            armed: true,
        };
        let res = result_rx.await.unwrap_or_else(|_| {
            Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                .with_message("change feed processor startup task terminated unexpectedly")
                .build())
        });
        cancel_guard.disarm();
        res
    }

    /// Cancels processing and waits for local tasks to terminate.
    ///
    /// Stopping does not release processing leases or flush deferred checkpoints.
    /// Concurrent or repeated calls share the same completion future.
    ///
    /// # Errors
    ///
    /// Returns an error if local task termination cannot be confirmed.
    pub async fn stop(&self) -> crate::error::Result<()> {
        let shared_done = {
            let mut guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            let done = match &*guard {
                RuntimeLifecycle::Stopped => return Ok(()),
                RuntimeLifecycle::Stopping { done } => done.clone(),
                RuntimeLifecycle::Starting { cancel, done } => {
                    tracing::info!(
                        target: "azure_data_cosmos::change_feed",
                        event = "cfp.stop_requested",
                        workload_name = %self.config.workload_name,
                        worker_name = %self.config.worker_name,
                        "stop requested during startup; cancelling bootstrap"
                    );
                    cancel.cancel();
                    done.clone()
                }
                RuntimeLifecycle::Running {
                    stop_source, done, ..
                } => {
                    stop_source.cancel();
                    tracing::info!(
                        target: "azure_data_cosmos::change_feed",
                        event = "cfp.stop_requested",
                        workload_name = %self.config.workload_name,
                        worker_name = %self.config.worker_name,
                        "stop requested; shutting down supervisor, pollers, and lease actors"
                    );
                    done.clone()
                }
            };
            *guard = RuntimeLifecycle::Stopping { done: done.clone() };
            self.status.set_state(ProcessorState::Stopping);
            done
        };

        shared_done
            .await
            .map_err(SharedStopError::into_cosmos_error)
    }

    /// Receives the next buffered [`ReadyBatch`] from a partition processor.
    ///
    /// Returns `None` once the processor stops or is not running.
    pub async fn next_batch(&self) -> Option<ReadyBatch> {
        let (batch_rx, stop) = {
            let guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                RuntimeLifecycle::Running {
                    batch_rx,
                    stop_source,
                    ..
                } => (Arc::clone(batch_rx), stop_source.signal()),
                _ => return None,
            }
        };
        let mut rx = batch_rx.lock().await;
        loop {
            futures::select_biased! {
                () = stop.cancelled().fuse() => return None,
                batch = rx.next().fuse() => {
                    if let Some(batch) = batch?.take() {
                        return Some(batch);
                    }
                }
            }
        }
    }

    /// Requests best-effort non-blocking cancellation of startup or active
    /// polling without performing blocking I/O or panicking.
    pub fn request_cancel(&self) {
        let guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            RuntimeLifecycle::Starting { cancel, .. } => cancel.cancel(),
            RuntimeLifecycle::Running { stop_source, .. } => stop_source.cancel(),
            RuntimeLifecycle::Stopped | RuntimeLifecycle::Stopping { .. } => {}
        }
    }
}

impl Drop for DriverProcessorRuntime {
    fn drop(&mut self) {
        self.request_cancel();
    }
}

fn spawn_running_runtime(
    config: Arc<ChangeFeedProcessorConfig>,
    bootstrapped: BootstrappedWorkload,
    store: Arc<dyn ChangeFeedLeaseStore>,
    source: Arc<dyn ChangeFeedSource>,
    status: StatusRegistry,
    alerts: Option<Arc<AlertQueue>>,
    clock: Clock,
) -> RunningHandle {
    let container = bootstrapped.container;
    let workload_identity = bootstrapped.workload_identity;
    status.set_container_rid(Some(container.rid().to_owned()));

    tracing::info!(
        target: "azure_data_cosmos::change_feed",
        event = "cfp.run_started",
        workload_name = %config.workload_name,
        worker_name = %config.worker_name,
        container_rid = %container.rid(),
        feed_mode = %config.feed_mode.as_str(),
        lease_store_kind = %config.lease_store_kind.as_str(),
        lease_acquire_interval_ms = config.lease_acquire_interval.as_millis() as u64,
        lease_renew_interval_ms = config.lease_renew_interval.as_millis() as u64,
        lease_expiration_interval_ms = config.lease_expiration_interval.as_millis() as u64,
        feed_poll_delay_ms = config.feed_poll_delay.as_millis() as u64,
        poller_count = config.poller_count,
        "change feed processor started"
    );

    let stop_source = CancellationSource::new();
    let poll_capacity = Arc::new(Semaphore::new(config.poller_count));
    let (batch_tx, batch_rx) = mpsc::unbounded();
    let lease_actor_factory = LeaseActorFactory {
        #[cfg(test)]
        renewal_panic: None,
        workload_key: workload_identity.workload_key(),
        shutdown: stop_source.signal(),
        abort_cleanup: CancellationSource::new(),
        config,
        container,
        store,
        source,
        poll_capacity,
        batch_tx,
        status,
        alerts,
        clock: clock.clone(),
    };
    let supervisor_actor = SupervisorActor {
        lease_actor_factory: Arc::new(lease_actor_factory),
        next_scan_at: clock.now(),
        lease_actor_cancellations: HashMap::new(),
        lease_actor_completions: FuturesUnordered::new(),
        stop_errors: Vec::new(),
    };
    let (supervisor_actor_completed, supervisor_actor_result) = oneshot::channel();
    let supervisor_stop = stop_source.clone();
    let supervisor_actor_task = azure_core::async_runtime::get_async_runtime().spawn(Box::pin(
        tracing::Instrument::in_current_span(async move {
            let _ = supervisor_actor_completed.send(supervisor_actor.run(supervisor_stop).await);
        })
        .with_current_subscriber(),
    ));
    let supervisor_actor_join = async move {
        supervisor_actor_task.await.map_err(|err| {
            CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                .with_message(format!("supervisor join failed: {err}"))
                .build()
        })?;
        supervisor_actor_result.await.map_err(|_| {
            CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                .with_message("supervisor returned no stop result")
                .build()
        })?
    }
    .boxed();
    RunningHandle {
        stop_source,
        supervisor_actor_join,
        batch_rx: Arc::new(async_lock::Mutex::new(batch_rx)),
    }
}

async fn finish_run(running: RunningHandle) -> crate::error::Result<()> {
    let stop_result = running.supervisor_actor_join.await;
    running.stop_source.cancel();
    {
        let mut rx = running.batch_rx.lock().await;
        while let Ok(batch) = rx.try_recv() {
            drop(batch);
        }
    }

    stop_result
}

#[cfg(all(test, feature = "__internal_in_memory_emulator"))]
pub(super) mod tests {
    use super::{
        eligible, ChangeFeedLeaseStore, ChangeFeedProcessorConfig, ChangeFeedSource, Clock,
        ContainerReference, DriverProcessorRuntime, Lease, LeaseStoreError, ProcessorState,
    };
    use crate::{
        change_feed::processor::{
            lease_store_records::{info_payload, parse_coordination_record, CoordinationRecord},
            test_support::{
                config, deferred, record as stored, secs, with_test_runtime, Action, ClaimResponse,
                LeaseDiagnostic, Op, TestRuntime, A, B, TICK,
            },
            ChangeFeedPage, ChangeFeedProcessorMode, CreateOutcome, DeleteCondition,
            LeaseStoreContext, LeaseStoreListPage, LeaseStoreRecord, LeaseStoreRecordKey,
            ReplaceOutcome,
        },
        in_memory_emulator::{
            ContainerConfig, InMemoryEmulatorHttpClient, VirtualAccountConfig, VirtualRegion,
        },
        models::{AccountReference, ChangeFeedStartFrom, FeedRange, MaxItemCountHint},
        options::{DriverOptions, OperationOptions},
    };
    use async_trait::async_trait;
    use futures::FutureExt;
    use std::{
        cell::RefCell,
        future::pending,
        panic::{resume_unwind, AssertUnwindSafe},
        sync::{Arc, Mutex},
        time::Duration,
    };
    use time::OffsetDateTime;
    use tokio::{sync::Notify, time::timeout};
    use tracing::instrument::WithSubscriber;
    use url::Url;

    const WAIT: Duration = Duration::from_secs(10);
    const SCAN: Duration = Duration::from_secs(1);
    const RENEW: Duration = Duration::from_secs(10);
    const MODE: ChangeFeedProcessorMode = ChangeFeedProcessorMode::LatestVersion;

    #[test]
    fn eligibility_requires_strict_utc_expiration_even_for_a_matching_name() {
        for owner in [None, Some("worker-a"), Some("worker-b")] {
            let CoordinationRecord::Lease(lease) =
                parse_coordination_record(&stored(A, "e1", owner, Some("C100")), MODE).unwrap()
            else {
                unreachable!()
            };
            let heartbeat = lease
                .last_heartbeat_at
                .unwrap_or(OffsetDateTime::UNIX_EPOCH);
            for (now, expired) in [
                (heartbeat - secs(1), false),
                (heartbeat + secs(89), false),
                (heartbeat + secs(90), false),
                (heartbeat + secs(90) + TICK, true),
            ] {
                assert_eq!(
                    eligible(&lease, now, secs(90)),
                    owner.is_none() || expired,
                    "{owner:?} at {now}"
                );
            }
        }
    }

    #[test]
    fn release_at_four_seconds_does_not_reschedule_discovery() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            store.seed_unowned(B, "C100");
            let worker =
                runtime.worker(config(deferred(300)).with_lease_acquire_interval(secs(10)));
            worker.start().await.expect("start billing worker");
            runtime.settle().await;
            runtime.feed.deliver(B, "C120");
            let peer = worker.next_batch().await.expect("expected orders batch");
            assert_eq!(peer.lease_token, B);
            runtime.advance(secs(4)).await;
            runtime.tasks.cancel_lease(A);
            runtime.settle().await;
            assert_eq!(runtime.trace.times(Op::Finished, A), [secs(4)]);
            assert!(store.body(A)["owner"].is_null());
            runtime.advance(secs(6) - TICK).await;
            assert_eq!(runtime.trace.times(Op::List, ""), [secs(0)]);
            runtime.advance(TICK).await;
            assert_eq!(runtime.trace.times(Op::Started, A), [secs(0), secs(10)]);
            assert_eq!(
                runtime.trace.calls(Op::Replace, A).last().unwrap().token,
                "e2"
            );
            runtime.advance(secs(4)).await;
            assert_eq!(runtime.trace.times(Op::List, ""), [secs(0), secs(10)]);
            peer.ack_handle.ack().await;
            runtime.settle().await;
            verify_continuing_peer(runtime);
        });
    }

    fn verify_continuing_peer(runtime: &TestRuntime) {
        assert_eq!(runtime.trace.times(Op::Started, B), [secs(0)]);
        assert_eq!(
            runtime
                .trace
                .calls(Op::Replace, B)
                .iter()
                .filter(|e| e.token == "e0")
                .count(),
            1
        );
        assert_eq!(
            runtime.trace.calls(Op::Poll, B).last().unwrap().token,
            "C120"
        );
        assert!(runtime.tasks.owns_lease_locally(B));
    }

    #[test]
    fn retirement_discovers_both_children_immediately_and_restarts_the_scan_interval() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            store.seed_unowned(B, "C100");
            let worker =
                runtime.worker(config(deferred(300)).with_lease_acquire_interval(secs(10)));
            worker.start().await.expect("start billing worker");
            runtime.settle().await;
            runtime.feed.deliver(B, "C120");
            let peer = worker.next_batch().await.expect("expected orders batch");
            assert_eq!(peer.lease_token, B);
            runtime.advance(secs(4)).await;
            runtime.feed.split(A);
            runtime.settle().await;
            assert_eq!(runtime.trace.times(Op::Finished, A), [secs(4)]);
            assert_eq!(runtime.trace.times(Op::ScanDone, ""), [secs(0), secs(4)]);
            let events = runtime.trace.events();
            let exit = events
                .iter()
                .position(|e| e.op == Op::Finished && e.id == A)
                .unwrap();
            assert!(events[exit + 1..]
                .iter()
                .any(|e| e.op == Op::List && e.at == secs(4)));
            for child in ["-40", "40-80"] {
                assert_eq!(runtime.trace.times(Op::Started, child), [secs(4)]);
                assert_eq!(runtime.trace.calls(Op::Replace, child)[0].token, "e0");
            }
            runtime.advance(secs(10) - TICK).await;
            assert_eq!(runtime.trace.times(Op::ScanDone, ""), [secs(0), secs(4)]);
            runtime.advance(TICK).await;
            assert_eq!(
                runtime.trace.times(Op::ScanDone, ""),
                [secs(0), secs(4), secs(14)]
            );
            assert_eq!(runtime.trace.times(Op::List, "").last(), Some(&secs(14)));
            peer.ack_handle.ack().await;
            runtime.settle().await;
            verify_continuing_peer(runtime);
        });
    }

    #[test]
    fn panicked_actor_only_restarts_after_a_confirmed_claim() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            store.seed_unowned(B, "C100");
            let panic = LeaseDiagnostic::failure(A, "lease_actor_panic");
            let worker = runtime.worker(
                config(deferred(300))
                    .with_lease_acquire_interval(secs(10))
                    .with_lease_renew_interval(secs(4)),
            );
            worker
                .start()
                .with_subscriber(panic.subscriber())
                .await
                .expect("start billing worker");
            runtime.settle().await;
            runtime.feed.deliver(B, "C120");
            let peer = worker.next_batch().await.expect("expected orders batch");
            assert_eq!(peer.lease_token, B);
            runtime.tasks.panic_on_renewal(A);
            runtime.advance(secs(4)).await;
            panic.assert_reported();
            assert_eq!(runtime.trace.times(Op::Finished, A), [secs(4)]);
            store.script(Op::Replace, A, Action::Conflict);
            runtime.advance(secs(6)).await;
            assert_eq!(
                runtime.trace.calls(Op::Replace, A).last().unwrap().token,
                "e2"
            );
            assert_eq!(runtime.trace.times(Op::Started, A), [secs(0)]);
            assert_eq!(runtime.trace.times(Op::Poll, A), [secs(0)]);
            runtime.advance(secs(10)).await;
            assert_eq!(runtime.trace.times(Op::Started, A), [secs(0), secs(20)]);
            assert_eq!(runtime.trace.times(Op::Poll, A), [secs(0), secs(20)]);
            assert_eq!(
                runtime.trace.calls(Op::Replace, A).last().unwrap().token,
                "e3"
            );
            peer.ack_handle.ack().await;
            runtime.settle().await;
            verify_continuing_peer(runtime);
        });
    }

    #[test]
    fn cancelled_actor_stays_registered_until_release_completes() {
        with_test_runtime(async |runtime, store| {
            let id = "40-80";
            store.seed_unowned(id, "C100");
            store.seed_unowned(B, "C100");
            store.seed(stored("-40", "e1", Some("peer"), Some("C100")));
            runtime
                .tasks
                .set_discovery_utc("2026-01-01T00:00:00Z", secs(1));
            let worker =
                runtime.worker(config(deferred(300)).with_lease_acquire_interval(secs(10)));
            worker.start().await.expect("start billing worker");
            runtime.settle().await;
            runtime.feed.deliver(B, "C120");
            let peer = worker.next_batch().await.expect("expected orders batch");
            assert_eq!(peer.lease_token, B);
            let release = store.hold(Op::Commit, id);
            runtime.tasks.cancel_lease(id);
            runtime.settle().await;
            assert!(store.body(id)["owner"].is_null());
            let listing = store.hold(Op::List, "");
            runtime.advance(secs(10)).await;
            assert_eq!(runtime.trace.times(Op::List, ""), [secs(0), secs(10)]);
            runtime.advance(secs(3)).await;
            listing.notify_one();
            runtime.settle().await;
            assert_eq!(runtime.trace.times(Op::ScanDone, ""), [secs(0), secs(13)]);
            assert!(runtime.trace.times(Op::Finished, id).is_empty());
            release.notify_one();
            runtime.settle().await;
            assert_eq!(runtime.trace.times(Op::Finished, id), [secs(13)]);
            runtime.advance(secs(7)).await;
            assert_eq!(runtime.trace.times(Op::Started, id), [secs(0)]);
            assert_eq!(runtime.trace.times(Op::Replace, id), [secs(0), secs(0)]);
            runtime.advance(secs(3)).await;
            assert_eq!(
                runtime.trace.times(Op::List, ""),
                [secs(0), secs(10), secs(23)]
            );
            assert_eq!(runtime.trace.times(Op::Started, id), [secs(0), secs(23)]);
            assert_eq!(
                runtime.trace.times(Op::Replace, id),
                [secs(0), secs(0), secs(23)]
            );
            peer.ack_handle.ack().await;
            runtime.settle().await;
            verify_continuing_peer(runtime);
        });
    }

    async fn assert_peer_resumes_after_expiration(
        runtime: &TestRuntime,
        mut second: ChangeFeedProcessorConfig,
        heartbeat: &str,
    ) {
        runtime.trace.clear();
        second.worker_name = "worker-b".into();
        runtime.tasks.set_discovery_utc(heartbeat, secs(0));
        let worker = runtime.worker(second);
        worker.start().await.expect("start worker B");
        runtime.settle().await;
        for scan in 1..=9 {
            runtime.tasks.set_discovery_utc(heartbeat, secs(10 * scan));
            runtime.advance(secs(10)).await;
            assert!(
                runtime.trace.writes(A).is_empty(),
                "early claim at scan {scan}"
            );
        }
        assert_eq!(
            runtime.trace.times(Op::List, ""),
            (0..=9).map(|n| secs(n * 10)).collect::<Vec<_>>()
        );
        runtime.tasks.set_discovery_utc(heartbeat, secs(90) + TICK);
        runtime.advance(secs(10)).await;

        assert_eq!(runtime.trace.times(Op::Replace, A), [secs(100)]);
        assert_eq!(runtime.trace.calls(Op::Replace, A)[0].token, "e1");
        assert_eq!(runtime.trace.calls(Op::Poll, A)[0].token, "C100");
        assert_eq!(runtime.store.body(A)["owner"], "worker-b");
        assert_eq!(runtime.store.body(A)["continuation_token"], "C100");
        runtime.feed.deliver(A, "C120");
        let batch = worker
            .next_batch()
            .await
            .expect("B must resume after the steal");
        assert_eq!(batch.lease_token, A);
        batch.ack_handle.ack().await;
        runtime.settle().await;
    }

    #[test]
    fn stop_finishes_while_the_committed_claim_response_is_still_withheld() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let response = store.hold(Op::Commit, A);
            let worker = runtime.worker(config(deferred(300)));
            worker.start().await.expect("start worker A");
            runtime.settle().await;
            assert_eq!(runtime.trace.operations(A), [Op::Replace, Op::Commit]);
            let claimed = store.stored(A);
            assert_eq!(store.body(A)["owner"], "worker-a");

            // The runtime bounds this wait. Neither the store clock nor the gate advances.
            worker
                .stop()
                .await
                .expect("stop with claim response pending");
            assert_eq!(worker.status().state, ProcessorState::Stopped);
            response.notify_one();
            runtime.settle().await;

            assert_eq!(runtime.trace.operations(A), [Op::Replace, Op::Commit]);
            assert_eq!(store.stored(A), claimed);
        });
    }

    #[test]
    fn shutdown_during_a_committed_claim_with_late_success() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let cfg = config(deferred(300))
                .with_lease_acquire_interval(secs(10))
                .with_lease_expiration_interval(secs(90));
            let gate = store.hold_claim(A, ClaimResponse::Confirmed);
            let first = runtime.worker(cfg.clone());
            first.start().await.expect("start worker A");
            runtime.settle().await;
            let claimed = store.stored(A);
            assert_eq!(claimed.concurrency_token, "e1");
            let heartbeat = store.body(A)["last_heartbeat_at"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut stop = std::pin::pin!(first.stop());
            assert!(futures::poll!(&mut stop).is_pending());
            gate.notify_one();
            stop.await.unwrap();
            assert_eq!(
                runtime.trace.operations(A),
                [Op::Replace, Op::Commit, Op::LateClaimConfirmed]
            );
            assert_eq!(store.stored(A), claimed);
            assert_eq!(store.body(A)["continuation_token"], "C100");
            assert_peer_resumes_after_expiration(runtime, cfg, &heartbeat).await;
        });
    }

    #[test]
    fn shutdown_during_a_committed_claim_with_lost_response() {
        with_test_runtime(async |runtime, store| {
            store.seed_unowned(A, "C100");
            let cfg = config(deferred(300))
                .with_lease_acquire_interval(secs(10))
                .with_lease_expiration_interval(secs(90));
            let gate = store.hold_claim(A, ClaimResponse::Lost);
            let first = runtime.worker(cfg.clone());
            first.start().await.expect("start worker A");
            runtime.settle().await;
            let claimed = store.stored(A);
            assert_eq!(claimed.concurrency_token, "e1");
            let heartbeat = store.body(A)["last_heartbeat_at"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut stop = std::pin::pin!(first.stop());
            assert!(futures::poll!(&mut stop).is_pending());
            gate.notify_one();
            stop.await.unwrap();
            assert_eq!(
                runtime.trace.operations(A),
                [Op::Replace, Op::Commit, Op::LateClaimLost]
            );
            assert_eq!(store.stored(A), claimed);
            assert_eq!(store.body(A)["continuation_token"], "C100");
            assert_peer_resumes_after_expiration(runtime, cfg, &heartbeat).await;
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn supervisor_panic_joins_lease_tasks_without_io_before_stopped() {
        let clock = Clock::new_test();
        let probe = Arc::new(Probe::default());
        let runtime = timeout(WAIT, worker(clock.clone(), probe.clone()))
            .await
            .unwrap();
        let exercise = async {
            runtime.start().await.unwrap();
            probe.read_started.notified().await;
            // Arm only the supervisor's next scan, after the single partition is polling.
            ACTIVE.set(Some(probe.clone()));
            clock.advance(SCAN);
            probe.panicked.notified().await;
            clock.advance(RENEW);
            probe.observed.notified().await;
            (runtime.status().state, probe.events.lock().unwrap().clone())
        };
        let observation = AssertUnwindSafe(timeout(WAIT, exercise))
            .catch_unwind()
            .await;
        // Drain even if the supervisor detached its children or the observation timed out.
        let cleanup = timeout(WAIT, async {
            let result = runtime.stop().await;
            if ACTIVE.with_borrow(Option::is_some) {
                probe.partition_exited.notified().await;
                probe.actor_exited.notified().await;
            }
            result
        })
        .await;
        ACTIVE.set(None);
        eprintln!("Supervisor panic cleanup: {cleanup:?}");
        let (state, events) = observation
            .unwrap_or_else(|e| resume_unwind(e))
            .expect("timed out observing the supervisor panic");
        eprintln!("Before explicit cleanup: state={state:?}, post-panic events={events:?}");
        assert_eq!(state, ProcessorState::Stopped);
        assert_eq!(events, ["partition exited", "actor exited", "stopped"]);
        cleanup
            .expect("timed out draining lease tasks")
            .expect("cleanup failed");
    }

    // The current-thread executor keeps the injected panic and task witnesses local to this test.
    thread_local! {
        static ACTIVE: RefCell<Option<Arc<Probe>>> = const { RefCell::new(None) };
    }

    #[derive(Default)]
    struct Probe {
        record: Mutex<Option<LeaseStoreRecord>>,
        read_started: Notify,
        panicked: Notify,
        observed: Notify,
        partition_exited: Notify,
        actor_exited: Notify,
        events: Mutex<Vec<&'static str>>,
    }

    pub(super) fn panic_if_armed() {
        ACTIVE.with_borrow(|probe| {
            if let Some(probe) = probe {
                probe.panicked.notify_one();
                panic!("injected supervisor loop panic");
            }
        });
    }

    pub(in crate::change_feed::processor) fn record(event: &'static str) {
        ACTIVE.with_borrow(|probe| {
            if let Some(probe) = probe {
                probe.events.lock().unwrap().push(event);
                match event {
                    "partition exited" => probe.partition_exited.notify_one(),
                    "actor exited" => probe.actor_exited.notify_one(),
                    _ => probe.observed.notify_one(),
                }
            }
        });
    }

    async fn worker(clock: Clock, probe: Arc<Probe>) -> DriverProcessorRuntime {
        let endpoint = Url::parse("https://eastus.emulator.local").unwrap();
        let account =
            VirtualAccountConfig::new(vec![VirtualRegion::new("East US", endpoint.clone())])
                .unwrap();
        let emulator = Arc::new(InMemoryEmulatorHttpClient::new(account));
        emulator.store().create_database("db");
        emulator.store().create_container_with_config(
            "db",
            "orders",
            "/pk".into(),
            ContainerConfig::new()
                .with_partition_count(1)
                .build()
                .unwrap(),
        );
        let runtime = emulator.runtime_builder().build().await.unwrap();
        let account = AccountReference::with_account_key(endpoint, "ZW11bGF0b3Ita2V5");
        let driver = runtime
            .create_driver(DriverOptions::builder(account).build())
            .await
            .unwrap();
        let orders = driver
            .resolve_container("db", "orders", OperationOptions::default())
            .await
            .unwrap();
        let lease = Lease::initial(FeedRange::full());
        *probe.record.lock().unwrap() = Some(LeaseStoreRecord::new(
            &lease.id,
            "initial",
            lease.payload(MODE, None).unwrap(),
        ));
        DriverProcessorRuntime::new(
            ChangeFeedProcessorConfig::new("billing", "worker-a", MODE)
                .with_lease_acquire_interval(SCAN)
                .with_lease_renew_interval(RENEW),
            orders,
            probe.clone(),
            driver,
            probe,
            clock,
        )
        .unwrap()
    }

    #[async_trait]
    impl ChangeFeedSource for Probe {
        async fn poll_range(
            &self,
            _: &ContainerReference,
            _: &FeedRange,
            _: ChangeFeedProcessorMode,
            _: &ChangeFeedStartFrom,
            _: Option<&str>,
            _: MaxItemCountHint,
        ) -> crate::error::Result<ChangeFeedPage> {
            record("poll");
            self.read_started.notify_one();
            pending().await
        }

        async fn resolve_overlapping_online_ranges(
            &self,
            _: &ContainerReference,
            _: &FeedRange,
            _: bool,
        ) -> crate::error::Result<Vec<FeedRange>> {
            record("resolve");
            Ok(vec![FeedRange::full()])
        }
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for Probe {
        async fn validate(&self, _: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
            record("validate");
            Ok(())
        }

        async fn read(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
        ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
            record("read");
            if key.id == ".info" {
                return Ok(Some(LeaseStoreRecord::new(
                    ".info",
                    "info",
                    info_payload(MODE).unwrap(),
                )));
            }
            Ok(self.record.lock().unwrap().clone())
        }

        async fn list(
            &self,
            _: &LeaseStoreContext,
            _: &str,
            _: Option<&str>,
            _: Option<u32>,
        ) -> Result<LeaseStoreListPage, LeaseStoreError> {
            record("list");
            Ok(LeaseStoreListPage::new(
                self.record.lock().unwrap().clone().into_iter().collect(),
                None,
            ))
        }

        async fn create(
            &self,
            _: &LeaseStoreContext,
            _: LeaseStoreRecordKey<'_>,
            _: &[u8],
        ) -> Result<CreateOutcome, LeaseStoreError> {
            record("create");
            Ok(CreateOutcome::AlreadyExists)
        }

        async fn replace(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
            token: &str,
            payload: &[u8],
        ) -> Result<ReplaceOutcome, LeaseStoreError> {
            record("replace");
            let next = format!("{token}-next");
            *self.record.lock().unwrap() =
                Some(LeaseStoreRecord::new(key.id, &next, payload.to_vec()));
            Ok(ReplaceOutcome::Replaced(next))
        }

        async fn delete(
            &self,
            _: &LeaseStoreContext,
            _: LeaseStoreRecordKey<'_>,
            _: DeleteCondition<'_>,
        ) -> Result<(), LeaseStoreError> {
            record("delete");
            Ok(())
        }
    }
}
