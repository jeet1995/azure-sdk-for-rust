// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Change Feed Processor workload bootstrapper.
//!
//! Implements the 7-step bootstrap protocol from Spec 0034: Change feed
//! processor §5 using 100% monotonic clock decisions, bounded concurrent lease
//! creation, in-memory full-coverage verification, and refreshed container
//! retention across recreations.
//!
//! # Layout
//!
//! 1. Protocol constants & contract types (`BootstrapConfig`, `BootstrappedWorkload`, `Bootstrapper`)
//! 2. Top-level 7-step orchestration (`bootstrap`, `initialize_under_lock`)
//! 3. `.info` marker read/publish helpers (Steps 2, 4a, 6)
//! 4. `.lock` exclusivity, `15s` renewal, `60s` takeover, and release (Steps 3, 7)
//! 5. Lease listing and atomic creation helpers (Steps 4c, 4e)
//! 6. Pure EPK range-coverage & overlap planner (Steps 4d, 5)
//! 7. Source topology seam (`BootstrapTopologySource`) & error mapping helpers

use crate::{
    change_feed::processor::{
        config::find_cosmos_error_in_chain,
        lease_store::{
            CancellationSignal, CancellationSource, ChangeFeedLeaseStore, ConditionalOutcome,
            CreateOutcome, LeaseStoreError,
        },
        records::{
            bad_request, canonical_lease_id, format_rfc3339_utc, parse_coordination_record,
            validate_worker_name, validate_workload_name, ChangeFeedProcessorMode,
            CoordinationRecord, InfoRecord, InitializationClaimRecord, LeaseDocument,
            WorkloadIdentity, INFO_RECORD_ID, LOCK_RECORD_ID,
        },
        retry::{execute_lease_store_mutation, execute_lease_store_read, sleep_or_cancel},
    },
    clock::Clock,
    driver::{dataflow::validate_exact_coverage, CosmosDriver},
    error::{status_codes, CosmosError, CosmosStatus},
    models::{partition_key_range::PartitionKeyRange, ContainerReference, FeedRange},
    options::OperationOptions,
};
use async_trait::async_trait;
use azure_core::http::StatusCode;
use futures::{
    future::{self, Either},
    pin_mut,
    stream::{self, StreamExt},
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

// =============================================================================
// 1. Protocol Constants & Contract Types
// =============================================================================

/// Monotonic duration a `.lock` concurrency token must remain unchanged before
/// a waiting worker may take it over via conditional `replace`.
pub(crate) const BOOTSTRAP_LOCK_EXPIRATION: Duration = Duration::from_secs(60);

/// Monotonic cadence at which the active bootstrapper renews `.lock`.
pub(crate) const BOOTSTRAP_LOCK_RENEW_INTERVAL: Duration = Duration::from_secs(15);

/// Initial monotonic backoff when polling a peer-held `.lock`.
const BOOTSTRAP_LOCK_WAIT_INITIAL: Duration = Duration::from_secs(1);

/// Maximum monotonic backoff cap when polling a peer-held `.lock`.
const BOOTSTRAP_LOCK_WAIT_MAX: Duration = Duration::from_secs(5);

/// Maximum concurrent atomic lease creates issued during bootstrap.
const BOOTSTRAP_CREATE_CONCURRENCY: usize = 8;

/// Static configuration inputs for one bootstrap run.
#[derive(Clone, Debug)]
pub(crate) struct BootstrapConfig {
    pub workload_name: String,
    pub worker_name: String,
    pub feed_mode: ChangeFeedProcessorMode,
    pub container: ContainerReference,
    pub lease_verification_enabled_on_restart: bool,
}

/// Resolved workload metadata produced by [`Bootstrapper::bootstrap`] and
/// retained by the runtime for subsequent polling, split recovery, and monitoring.
#[derive(Clone, Debug)]
pub(crate) struct BootstrappedWorkload {
    /// Refreshed source container reference (reflecting any pre-start recreation).
    pub container: ContainerReference,
    pub workload_identity: WorkloadIdentity,
    pub workload_key: String,
}

/// Resolved workload and worker identity shared across all steps of one bootstrap run.
struct BootstrapSession<'a> {
    workload_identity: WorkloadIdentity,
    /// Workload-level key (`workload_name_account_id_dbRid_collRid`) passed as
    /// `ChangeFeedLeaseStore`'s `workload_key` so all workers of one logical CFP
    /// workload share the same `.info`/`.lock`/lease records in a shared container.
    workload_key: String,
    feed_mode: ChangeFeedProcessorMode,
    worker_name: &'a str,
}

/// Coordinates safe workload initialization across single or concurrent workers.
pub(crate) struct Bootstrapper {
    store: Arc<dyn ChangeFeedLeaseStore>,
    topology: Arc<dyn BootstrapTopologySource>,
    clock: Clock,
}

/// Failure classification returned by [`Bootstrapper::bootstrap_with_outcome`].
pub(crate) enum BootstrapFailure {
    /// Cooperative cancellation completed cleanly with no `.lock` cleanup or
    /// unknown-outcome mutation failure.
    CancelledCleanly(CosmosError),
    /// Real bootstrap, unknown-outcome mutation, or `.lock` cleanup failure.
    Failed(CosmosError),
}

// =============================================================================
// 2. Top-Level 7-Step Orchestration
// =============================================================================

impl Bootstrapper {
    pub(crate) fn new(
        store: Arc<dyn ChangeFeedLeaseStore>,
        topology: Arc<dyn BootstrapTopologySource>,
        clock: Clock,
    ) -> Self {
        Self {
            store,
            topology,
            clock,
        }
    }

    /// Runs the 7-step bootstrap protocol and returns the refreshed source
    /// container reference and workload identity.
    #[cfg(test)]
    pub(crate) async fn bootstrap(
        &self,
        config: &BootstrapConfig,
        cancellation: Option<&CancellationSignal>,
    ) -> crate::error::Result<BootstrappedWorkload> {
        self.bootstrap_with_outcome(config, cancellation)
            .await
            .map_err(|failure| match failure {
                BootstrapFailure::CancelledCleanly(err) | BootstrapFailure::Failed(err) => err,
            })
    }

    /// Runs the 7-step bootstrap protocol, distinguishing clean cooperative
    /// cancellation from real bootstrap or `.lock` cleanup failures.
    pub(crate) async fn bootstrap_with_outcome(
        &self,
        config: &BootstrapConfig,
        cancellation: Option<&CancellationSignal>,
    ) -> Result<BootstrappedWorkload, BootstrapFailure> {
        validate_workload_name(&config.workload_name).map_err(BootstrapFailure::Failed)?;
        validate_worker_name(&config.worker_name).map_err(BootstrapFailure::Failed)?;

        if cancellation.is_some_and(CancellationSignal::is_cancelled) {
            return Err(BootstrapFailure::CancelledCleanly(cancelled_error(
                "bootstrap cancelled before validation",
            )));
        }

        // Step 1: Validate lease store (on both CosmosDb and Custom paths) and
        // refresh the source container reference in case it was recreated.
        execute_lease_store_read("validate", &self.clock, cancellation, |ctx| {
            let store = Arc::clone(&self.store);
            async move { store.validate(&ctx).await }
        })
        .await
        .map_err(|err| {
            if cancellation.is_some_and(CancellationSignal::is_cancelled) {
                BootstrapFailure::CancelledCleanly(cancelled_error(
                    "bootstrap cancelled during lease store validation",
                ))
            } else {
                BootstrapFailure::Failed(map_store_error("validate", err))
            }
        })?;

        let container = self
            .topology
            .refresh_container(&config.container)
            .await
            .map_err(|err| {
                if cancellation.is_some_and(CancellationSignal::is_cancelled) {
                    BootstrapFailure::CancelledCleanly(cancelled_error(
                        "bootstrap cancelled during container refresh",
                    ))
                } else {
                    BootstrapFailure::Failed(err)
                }
            })?;
        let account_id = self.topology.resolve_account_id().await.map_err(|err| {
            if cancellation.is_some_and(CancellationSignal::is_cancelled) {
                BootstrapFailure::CancelledCleanly(cancelled_error(
                    "bootstrap cancelled during account resolution",
                ))
            } else {
                BootstrapFailure::Failed(err)
            }
        })?;
        let workload_identity = WorkloadIdentity {
            workload_name: config.workload_name.clone(),
            account_id,
            feed_database_rid: container.database_rid().to_owned(),
            feed_container_rid: container.rid().to_owned(),
        };
        let workload_key = workload_identity.workload_key();
        let session = BootstrapSession {
            workload_identity,
            workload_key,
            feed_mode: config.feed_mode,
            worker_name: &config.worker_name,
        };

        // Step 2: Fast path — skip the `.info` point read altogether when
        // restart re-verification is enabled; otherwise finish in one read if
        // `.info` already exists.
        if !config.lease_verification_enabled_on_restart
            && self
                .read_and_validate_info(&session, cancellation)
                .await
                .map_err(|err| classify_bootstrap_error(err, cancellation))?
                .is_some()
        {
            tracing::info!(
                target: "azure_data_cosmos::change_feed",
                event = "cfp.bootstrap_completed",
                workload_name = %session.workload_identity.workload_name,
                worker_name = %session.worker_name,
                container_rid = %container.rid(),
                fast_path = true,
                "CFP bootstrap completed via .info fast path"
            );
            return Ok(BootstrappedWorkload {
                container,
                workload_identity: session.workload_identity,
                workload_key: session.workload_key,
            });
        }

        // Step 3: Acquire `.lock` with monotonic 60s expiry observation and
        // Gray & Cheriton pre-RPC monotonic anchor.
        let (initial_lock_token, lock_acquired_monotonic) = self
            .acquire_lock(&session, cancellation)
            .await
            .map_err(|err| classify_bootstrap_error(err, cancellation))?;

        // Run the 15s `.lock` renewal loop concurrently with Steps 4-6 using
        // structured concurrency (zero detached tasks, zero per-create `.lock` reads).
        let stop_renewal = CancellationSource::new();
        let body_cancel = CancellationSource::new();
        let lock_lost = CancellationSource::new();

        let ext_bridge = async {
            let Some(ext) = cancellation else {
                return;
            };
            if ext.is_cancelled() {
                body_cancel.cancel();
                stop_renewal.cancel();
                return;
            }
            let ext_fut = ext.cancelled();
            let stop_signal = stop_renewal.signal();
            let stop_fut = stop_signal.cancelled();
            pin_mut!(ext_fut, stop_fut);
            if matches!(future::select(ext_fut, stop_fut).await, Either::Left(_)) {
                body_cancel.cancel();
                stop_renewal.cancel();
            }
        };

        let renewal_loop = self.run_lock_renewal_loop(
            &session,
            initial_lock_token,
            lock_acquired_monotonic,
            stop_renewal.signal(),
            &lock_lost,
            &body_cancel,
        );

        let body_signal = body_cancel.signal();
        let bootstrap_body = async {
            let outcome = self
                .initialize_under_lock(config, &container, &session, &lock_lost, &body_signal)
                .await;
            // Always stop the renewal loop once all issued creates have settled.
            stop_renewal.cancel();
            outcome
        };

        let ((), (latest_lock_token, renewal_loss_error), body_result) =
            future::join3(ext_bridge, renewal_loop, bootstrap_body).await;

        // Step 7: Conditionally delete `.lock` using the latest renewed ETag
        // under a separate 30s cleanup budget (unless we already lost `.lock`).
        let cleanup_result = if renewal_loss_error.is_none() {
            self.release_lock(&session, &latest_lock_token).await
        } else {
            Ok(())
        };

        let primary_result = match (body_result, renewal_loss_error) {
            (Ok(()), None) => Ok(()),
            // Lock-renewal loss triggers `body_cancel`; surface it as the root cause.
            (_, Some(lost)) => Err((lost, true)),
            (Err(primary), None) => Err((primary, false)),
        };

        match (primary_result, cleanup_result) {
            (Ok(()), Ok(())) => {
                tracing::info!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.bootstrap_completed",
                    workload_name = %session.workload_identity.workload_name,
                    worker_name = %session.worker_name,
                    container_rid = %container.rid(),
                    fast_path = false,
                    "CFP bootstrap completed"
                );
                Ok(BootstrappedWorkload {
                    container,
                    workload_identity: session.workload_identity,
                    workload_key: session.workload_key,
                })
            }
            (Ok(()), Err(cleanup_err)) => Err(BootstrapFailure::Failed(cleanup_err)),
            (Err((primary_err, from_lock_loss)), Ok(())) => {
                if !from_lock_loss
                    && cancellation.is_some_and(CancellationSignal::is_cancelled)
                    && is_cancelled_error(&primary_err)
                {
                    Err(BootstrapFailure::CancelledCleanly(primary_err))
                } else {
                    Err(BootstrapFailure::Failed(primary_err))
                }
            }
            (Err((primary_err, _)), Err(cleanup_err)) => {
                tracing::warn!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.failure",
                    phase = "bootstrap_lock_cleanup",
                    workload_name = %session.workload_identity.workload_name,
                    worker_name = %session.worker_name,
                    container_rid = %container.rid(),
                    error = %cleanup_err,
                    "failed to release bootstrap .lock after primary bootstrap failure"
                );
                Err(BootstrapFailure::Failed(
                    CosmosError::builder()
                        .with_status(primary_err.status())
                        .with_message(format!(
                            "{primary_err}; additionally failed to release bootstrap .lock: {cleanup_err}"
                        ))
                        .with_source(primary_err)
                        .build(),
                ))
            }
        }
    }

    async fn initialize_under_lock(
        &self,
        config: &BootstrapConfig,
        container: &ContainerReference,
        session: &BootstrapSession<'_>,
        lock_lost: &CancellationSource,
        cancellation: &CancellationSignal,
    ) -> crate::error::Result<()> {
        // Step 4a: Re-read `.info` after acquiring `.lock`.
        let info_exists = self
            .read_and_validate_info(session, Some(cancellation))
            .await?
            .is_some();

        if info_exists && !config.lease_verification_enabled_on_restart {
            return Ok(());
        }

        // Step 4b: Discover source partition key ranges via error-propagating lookup.
        let pk_ranges = self
            .topology
            .resolve_partition_key_ranges(container, true)
            .await?;
        let mut discovered_ranges = Vec::with_capacity(pk_ranges.len());
        for pkr in &pk_ranges {
            discovered_ranges.push(FeedRange::try_from(pkr)?);
        }

        // Step 4c: List existing leases for this workload (30s budget per page).
        let existing_leases = self.list_existing_leases(session, cancellation).await?;

        // Step 4d: Compute missing ranges via O(P log P + L log L) linear matching.
        let missing_ranges =
            plan_missing_ranges(&discovered_ranges, &existing_leases, info_exists)?;

        if info_exists && missing_ranges.is_empty() {
            // Complete coverage already confirmed and `.info` already exists.
            return Ok(());
        }

        // Step 4e: Create only missing leases with bounded concurrency.
        let stop_admitting = AtomicBool::new(false);
        let mut confirmed_new_ranges = Vec::with_capacity(missing_ranges.len());
        let mut create_stream = stream::iter(missing_ranges.into_iter().map(|feed_range| {
            let stop_admitting = &stop_admitting;
            async move {
                if stop_admitting.load(Ordering::Acquire)
                    || lock_lost.is_cancelled()
                    || cancellation.is_cancelled()
                {
                    return Err(cancelled_error(
                        "bootstrap aborted before admitting new lease create",
                    ));
                }
                self.create_or_validate_lease(session, &feed_range, cancellation)
                    .await?;
                Ok(feed_range)
            }
        }))
        .buffer_unordered(BOOTSTRAP_CREATE_CONCURRENCY);

        let mut first_create_error: Option<CosmosError> = None;
        while let Some(result) = create_stream.next().await {
            match result {
                Ok(range) => confirmed_new_ranges.push(range),
                Err(err) => {
                    stop_admitting.store(true, Ordering::Release);
                    if first_create_error.is_none() {
                        first_create_error = Some(err);
                    }
                    // Continue draining already-admitted in-flight creates so all issued
                    // creates settle before `.lock` release, while stopping further
                    // admission via `stop_admitting`.
                    if lock_lost.is_cancelled() {
                        break;
                    }
                }
            }
        }
        // Drop remaining unpolled stream items (already-started ones finish cleanly above).
        drop(create_stream);

        if let Some(err) = first_create_error {
            return Err(err);
        }
        if lock_lost.is_cancelled() || cancellation.is_cancelled() {
            return Err(cancelled_error(
                "bootstrap lost .lock or was cancelled before publishing .info",
            ));
        }

        // Step 5: Verify full `["", "FF")` coverage in memory (no redundant re-list).
        let mut all_ranges: Vec<FeedRange> = existing_leases
            .iter()
            .map(|lease| lease.feed_range.clone())
            .collect();
        all_ranges.extend(confirmed_new_ranges);
        if !union_covers_full_keyspace(&all_ranges) {
            return Err(bad_request(
                "in-memory bootstrap coverage verification failed: leases do not cover [\"\", \"FF\")",
            ));
        }

        // Step 6: Publish `.info` (create-only; validate on AlreadyExists or Unknown).
        if !info_exists {
            self.publish_info(session, cancellation).await?;
        }

        Ok(())
    }

    // =========================================================================
    // 3. `.info` Marker Helpers (Steps 2, 4a, 6)
    // =========================================================================

    async fn read_and_validate_info(
        &self,
        session: &BootstrapSession<'_>,
        cancellation: Option<&CancellationSignal>,
    ) -> crate::error::Result<Option<InfoRecord>> {
        let record = execute_lease_store_read("read_info", &self.clock, cancellation, |ctx| {
            let store = Arc::clone(&self.store);
            let key = session.workload_key.clone();
            async move { store.read(&ctx, &key, INFO_RECORD_ID).await }
        })
        .await
        .map_err(|err| {
            if cancellation.is_some_and(CancellationSignal::is_cancelled) {
                cancelled_error("bootstrap cancelled during .info read")
            } else {
                map_store_error("read_info", err)
            }
        })?;

        let Some(record) = record else {
            return Ok(None);
        };
        match parse_coordination_record(&record, &session.workload_identity, session.feed_mode)? {
            CoordinationRecord::Info(info) => Ok(Some(info)),
            other => Err(bad_request(format!(
                "expected 'info' record at '{INFO_RECORD_ID}', found {other:?}"
            ))),
        }
    }

    async fn publish_info(
        &self,
        session: &BootstrapSession<'_>,
        cancellation: &CancellationSignal,
    ) -> crate::error::Result<()> {
        let info = CoordinationRecord::Info(InfoRecord {
            id: INFO_RECORD_ID.to_owned(),
            workload_identity: session.workload_identity.clone(),
            feed_mode: session.feed_mode,
        });
        let payload = info.to_json_bytes()?;

        let result = execute_lease_store_mutation(
            "create_info",
            &self.clock,
            None,
            Some(cancellation),
            |ctx| {
                let store = Arc::clone(&self.store);
                let key = session.workload_key.clone();
                let body = payload.clone();
                async move { store.create(&ctx, &key, INFO_RECORD_ID, &body).await }
            },
        )
        .await;

        match result {
            Ok(CreateOutcome::Applied(_)) => Ok(()),
            Ok(CreateOutcome::AlreadyExists) => {
                if self
                    .read_and_validate_info(session, Some(cancellation))
                    .await?
                    .is_some()
                {
                    Ok(())
                } else {
                    Err(bad_request(
                        "bootstrap .info reported AlreadyExists but read-back returned None",
                    ))
                }
            }
            Err(err) if err.is_transient() && !err.is_write_not_applied() => {
                if self
                    .read_and_validate_info(session, Some(cancellation))
                    .await?
                    .is_some()
                {
                    Ok(())
                } else {
                    Err(map_store_error("create_info", err))
                }
            }
            Err(err) => Err(map_store_error("create_info", err)),
        }
    }

    // =========================================================================
    // 4. `.lock` Exclusivity, Renewal, & Release (Steps 3, 7)
    // =========================================================================

    async fn acquire_lock(
        &self,
        session: &BootstrapSession<'_>,
        cancellation: Option<&CancellationSignal>,
    ) -> crate::error::Result<(String, Instant)> {
        let mut observed_lock: Option<(String, Instant)> = None;
        let mut wait_delay = BOOTSTRAP_LOCK_WAIT_INITIAL;

        loop {
            if cancellation.is_some_and(CancellationSignal::is_cancelled) {
                return Err(cancelled_error("bootstrap cancelled while acquiring .lock"));
            }

            let mut pre_read_lock: Option<(String, String)> = None;

            // Skip guaranteed-409 `create(".lock")` when we already observe an
            // active peer `.lock`; only try `create` when no lock is observed.
            if observed_lock.is_none() {
                let claim = CoordinationRecord::InitializationClaim(InitializationClaimRecord {
                    id: LOCK_RECORD_ID.to_owned(),
                    workload_identity: session.workload_identity.clone(),
                    feed_mode: session.feed_mode,
                    worker_name: session.worker_name.to_owned(),
                    last_heartbeat_at: format_rfc3339_utc(self.clock.utc_now()),
                });
                let payload = claim.to_json_bytes()?;
                let attempt_started = Arc::new(Mutex::new(self.clock.now()));
                let attempt_started_capture = Arc::clone(&attempt_started);
                let clock = self.clock.clone();

                let create_result = execute_lease_store_mutation(
                    "create_lock",
                    &self.clock,
                    None,
                    cancellation,
                    move |ctx| {
                        let store = Arc::clone(&self.store);
                        let key = session.workload_key.clone();
                        let body = payload.clone();
                        let clock = clock.clone();
                        let attempt_started_capture = Arc::clone(&attempt_started_capture);
                        async move {
                            *attempt_started_capture
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = clock.now();
                            store.create(&ctx, &key, LOCK_RECORD_ID, &body).await
                        }
                    },
                )
                .await;

                match create_result {
                    Ok(CreateOutcome::Applied(token)) => {
                        let anchor = *attempt_started.lock().unwrap_or_else(|e| e.into_inner());
                        return Ok((token, anchor));
                    }
                    Ok(CreateOutcome::AlreadyExists) => {}
                    Err(err) if err.is_transient() && !err.is_write_not_applied() => {
                        // Unknown write outcome: read back `.lock` once. If our
                        // create committed, take it; if a peer holds it, reuse
                        // that read; if absent (`None`), surface the error
                        // instead of tight-looping.
                        match self.read_and_validate_lock(session, cancellation).await? {
                            Some((token, owner)) if owner == session.worker_name => {
                                let anchor =
                                    *attempt_started.lock().unwrap_or_else(|e| e.into_inner());
                                return Ok((token, anchor));
                            }
                            Some(peer_lock) => {
                                pre_read_lock = Some(peer_lock);
                            }
                            None => return Err(map_store_error("create_lock", err)),
                        }
                    }
                    Err(err) => return Err(map_store_error("create_lock", err)),
                }
            }

            let lock_state = match pre_read_lock {
                Some(pair) => Some(pair),
                None => self.read_and_validate_lock(session, cancellation).await?,
            };
            let Some((lock_token, _holder_name)) = lock_state else {
                // Holder released `.lock` right before our read; retry create immediately.
                observed_lock = None;
                wait_delay = BOOTSTRAP_LOCK_WAIT_INITIAL;
                continue;
            };

            let now = self.clock.now();
            match &observed_lock {
                Some((seen_token, first_seen)) if *seen_token == lock_token => {
                    if is_bootstrap_lock_expired(*first_seen, now) {
                        let steal_claim =
                            CoordinationRecord::InitializationClaim(InitializationClaimRecord {
                                id: LOCK_RECORD_ID.to_owned(),
                                workload_identity: session.workload_identity.clone(),
                                feed_mode: session.feed_mode,
                                worker_name: session.worker_name.to_owned(),
                                last_heartbeat_at: format_rfc3339_utc(self.clock.utc_now()),
                            });
                        let steal_payload = steal_claim.to_json_bytes()?;
                        let attempt_started = Arc::new(Mutex::new(self.clock.now()));
                        let attempt_started_capture = Arc::clone(&attempt_started);
                        let clock = self.clock.clone();

                        let expected_lock_token = lock_token.clone();
                        let replace_result = execute_lease_store_mutation(
                            "takeover_lock",
                            &self.clock,
                            None,
                            cancellation,
                            move |ctx| {
                                let store = Arc::clone(&self.store);
                                let key = session.workload_key.clone();
                                let expected = expected_lock_token.clone();
                                let body = steal_payload.clone();
                                let clock = clock.clone();
                                let attempt_started_capture = Arc::clone(&attempt_started_capture);
                                async move {
                                    *attempt_started_capture
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) = clock.now();
                                    store
                                        .replace(&ctx, &key, LOCK_RECORD_ID, &expected, &body)
                                        .await
                                }
                            },
                        )
                        .await;

                        match replace_result {
                            Ok(ConditionalOutcome::Applied(new_token)) => {
                                let anchor =
                                    *attempt_started.lock().unwrap_or_else(|e| e.into_inner());
                                return Ok((new_token, anchor));
                            }
                            Ok(
                                ConditionalOutcome::ConcurrencyMismatch
                                | ConditionalOutcome::NotFound,
                            ) => {
                                observed_lock = None;
                                wait_delay = BOOTSTRAP_LOCK_WAIT_INITIAL;
                                continue;
                            }
                            Err(err) if err.is_transient() && !err.is_write_not_applied() => {
                                if let Some((current_token, owner)) =
                                    self.read_and_validate_lock(session, cancellation).await?
                                {
                                    if owner == session.worker_name && current_token != lock_token {
                                        let anchor = *attempt_started
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        return Ok((current_token, anchor));
                                    }
                                }
                                return Err(map_store_error("takeover_lock", err));
                            }
                            Err(err) => return Err(map_store_error("takeover_lock", err)),
                        }
                    }
                }
                _ => {
                    // First observation or peer renewed `.lock` (token advanced): reset timer.
                    observed_lock = Some((lock_token, now));
                }
            }

            if !sleep_or_cancel(&self.clock, wait_delay, cancellation).await {
                return Err(cancelled_error(
                    "bootstrap cancelled while waiting for peer .lock",
                ));
            }
            wait_delay = (wait_delay * 2).min(BOOTSTRAP_LOCK_WAIT_MAX);
        }
    }

    async fn read_and_validate_lock(
        &self,
        session: &BootstrapSession<'_>,
        cancellation: Option<&CancellationSignal>,
    ) -> crate::error::Result<Option<(String, String)>> {
        let record = execute_lease_store_read("read_lock", &self.clock, cancellation, |ctx| {
            let store = Arc::clone(&self.store);
            let key = session.workload_key.clone();
            async move { store.read(&ctx, &key, LOCK_RECORD_ID).await }
        })
        .await
        .map_err(|err| {
            if cancellation.is_some_and(CancellationSignal::is_cancelled) {
                cancelled_error("bootstrap cancelled while reading .lock")
            } else {
                map_store_error("read_lock", err)
            }
        })?;

        let Some(record) = record else {
            return Ok(None);
        };
        let token = record.concurrency_token.clone();
        match parse_coordination_record(&record, &session.workload_identity, session.feed_mode)? {
            CoordinationRecord::InitializationClaim(claim) => Ok(Some((token, claim.worker_name))),
            other => Err(bad_request(format!(
                "expected 'initialization_claim' record at '{LOCK_RECORD_ID}', found {other:?}"
            ))),
        }
    }

    async fn run_lock_renewal_loop(
        &self,
        session: &BootstrapSession<'_>,
        mut current_token: String,
        mut last_lock_monotonic: Instant,
        stop_signal: CancellationSignal,
        lock_lost: &CancellationSource,
        body_cancel: &CancellationSource,
    ) -> (String, Option<CosmosError>) {
        loop {
            let lock_deadline = last_lock_monotonic + BOOTSTRAP_LOCK_EXPIRATION;
            let now = self.clock.now();
            if now >= lock_deadline {
                lock_lost.cancel();
                body_cancel.cancel();
                return (
                    current_token,
                    Some(cancelled_error(
                        "bootstrap .lock authority expired monotonically",
                    )),
                );
            }

            let next_wake = (now + BOOTSTRAP_LOCK_RENEW_INTERVAL).min(lock_deadline);
            let wait = next_wake.saturating_duration_since(now);
            if !sleep_or_cancel(&self.clock, wait, Some(&stop_signal)).await {
                return (current_token, None);
            }

            if self.clock.now() >= lock_deadline {
                lock_lost.cancel();
                body_cancel.cancel();
                return (
                    current_token,
                    Some(cancelled_error(
                        "bootstrap .lock authority expired before renewal",
                    )),
                );
            }

            let claim = CoordinationRecord::InitializationClaim(InitializationClaimRecord {
                id: LOCK_RECORD_ID.to_owned(),
                workload_identity: session.workload_identity.clone(),
                feed_mode: session.feed_mode,
                worker_name: session.worker_name.to_owned(),
                last_heartbeat_at: format_rfc3339_utc(self.clock.utc_now()),
            });
            let payload = match claim.to_json_bytes() {
                Ok(bytes) => bytes,
                Err(err) => {
                    lock_lost.cancel();
                    body_cancel.cancel();
                    return (current_token, Some(err));
                }
            };

            let attempt_started = Arc::new(Mutex::new(self.clock.now()));
            let attempt_started_capture = Arc::clone(&attempt_started);
            let clock = self.clock.clone();

            // Do not cancel an in-flight renewal so `current_token` always reflects
            // the latest committed ETag before Step 7 releases `.lock`, while capping
            // retry budget monotonically at `lock_deadline`.
            let expected_token = current_token.clone();
            let outcome = execute_lease_store_mutation(
                "renew_lock",
                &self.clock,
                Some(lock_deadline),
                None,
                move |ctx| {
                    let store = Arc::clone(&self.store);
                    let key = session.workload_key.clone();
                    let expected = expected_token.clone();
                    let body = payload.clone();
                    let clock = clock.clone();
                    let attempt_started_capture = Arc::clone(&attempt_started_capture);
                    async move {
                        *attempt_started_capture
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = clock.now();
                        store
                            .replace(&ctx, &key, LOCK_RECORD_ID, &expected, &body)
                            .await
                    }
                },
            )
            .await;

            match outcome {
                Ok(ConditionalOutcome::Applied(new_token)) => {
                    let pre_rpc_anchor = *attempt_started.lock().unwrap_or_else(|e| e.into_inner());
                    last_lock_monotonic = pre_rpc_anchor;
                    current_token = new_token;
                }
                Ok(ConditionalOutcome::ConcurrencyMismatch) => {
                    lock_lost.cancel();
                    body_cancel.cancel();
                    return (
                        current_token,
                        Some(
                            CosmosError::builder()
                                .with_status(CosmosStatus::new(StatusCode::PreconditionFailed))
                                .with_message(
                                    "bootstrap .lock renewal lost ownership (concurrency mismatch)",
                                )
                                .build(),
                        ),
                    );
                }
                Ok(ConditionalOutcome::NotFound) => {
                    lock_lost.cancel();
                    body_cancel.cancel();
                    return (
                        current_token,
                        Some(
                            CosmosError::builder()
                                .with_status(CosmosStatus::new(StatusCode::NotFound))
                                .with_message("bootstrap .lock disappeared during renewal")
                                .build(),
                        ),
                    );
                }
                Err(err) if err.is_transient() && err.is_write_not_applied() => {
                    if self.clock.now() >= lock_deadline {
                        lock_lost.cancel();
                        body_cancel.cancel();
                        return (current_token, Some(map_store_error("renew_lock", err)));
                    }
                    tracing::warn!(
                        target: "azure_data_cosmos::change_feed",
                        event = "cfp.failure",
                        phase = "bootstrap_lock_renew",
                        workload_name = %session.workload_identity.workload_name,
                        worker_name = %session.worker_name,
                        error = %err,
                        "transient NotApplied failure renewing bootstrap .lock; retrying next cycle"
                    );
                }
                Err(err) => {
                    lock_lost.cancel();
                    body_cancel.cancel();
                    return (current_token, Some(map_store_error("renew_lock", err)));
                }
            }
        }
    }

    async fn release_lock(
        &self,
        session: &BootstrapSession<'_>,
        latest_token: &str,
    ) -> crate::error::Result<()> {
        let outcome = execute_lease_store_mutation("delete_lock", &self.clock, None, None, |ctx| {
            let store = Arc::clone(&self.store);
            let key = session.workload_key.clone();
            let expected = latest_token.to_owned();
            async move { store.delete(&ctx, &key, LOCK_RECORD_ID, &expected).await }
        })
        .await;

        match outcome {
            Ok(ConditionalOutcome::Applied(()) | ConditionalOutcome::NotFound) => Ok(()),
            Ok(ConditionalOutcome::ConcurrencyMismatch) => Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::PreconditionFailed))
                .with_message("bootstrap .lock concurrency mismatch during cleanup delete")
                .build()),
            Err(err) => Err(map_store_error("delete_lock", err)),
        }
    }

    // =========================================================================
    // 5. Lease Listing & Atomic Creation Helpers (Steps 4c, 4e)
    // =========================================================================

    async fn list_existing_leases(
        &self,
        session: &BootstrapSession<'_>,
        cancellation: &CancellationSignal,
    ) -> crate::error::Result<Vec<LeaseDocument>> {
        let mut leases = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            let page =
                execute_lease_store_read("list_leases", &self.clock, Some(cancellation), |ctx| {
                    let store = Arc::clone(&self.store);
                    let key = session.workload_key.clone();
                    let cont = continuation.clone();
                    async move { store.list(&ctx, &key, cont.as_deref(), None).await }
                })
                .await
                .map_err(|err| {
                    if cancellation.is_cancelled() {
                        cancelled_error("bootstrap cancelled while listing leases")
                    } else {
                        map_store_error("list_leases", err)
                    }
                })?;

            for record in page.records {
                match parse_coordination_record(
                    &record,
                    &session.workload_identity,
                    session.feed_mode,
                )? {
                    CoordinationRecord::Lease(lease) => leases.push(lease),
                    CoordinationRecord::Info(_) | CoordinationRecord::InitializationClaim(_) => {}
                }
            }

            continuation = page.continuation;
            if continuation.is_none() {
                break;
            }
        }
        Ok(leases)
    }

    async fn create_or_validate_lease(
        &self,
        session: &BootstrapSession<'_>,
        feed_range: &FeedRange,
        cancellation: &CancellationSignal,
    ) -> crate::error::Result<()> {
        let lease_id = canonical_lease_id(feed_range);
        let doc = CoordinationRecord::Lease(LeaseDocument {
            id: lease_id.clone(),
            workload_identity: session.workload_identity.clone(),
            feed_mode: session.feed_mode,
            feed_range: feed_range.clone(),
            owner: None,
            owner_instance_id: None,
            splitting: false,
            continuation_token: None,
            last_heartbeat_at: None,
            processed_at: None,
        });
        let payload = doc.to_json_bytes()?;

        let result = execute_lease_store_mutation(
            "create_lease",
            &self.clock,
            None,
            Some(cancellation),
            |ctx| {
                let store = Arc::clone(&self.store);
                let key = session.workload_key.clone();
                let id = lease_id.clone();
                let body = payload.clone();
                async move { store.create(&ctx, &key, &id, &body).await }
            },
        )
        .await;

        match result {
            Ok(CreateOutcome::Applied(_)) => Ok(()),
            Ok(CreateOutcome::AlreadyExists) => {
                self.read_and_verify_created_lease(session, &lease_id, feed_range, cancellation)
                    .await
            }
            Err(err) if err.is_transient() && !err.is_write_not_applied() => {
                // Unknown write outcome: read back and validate if committed; otherwise surface original error.
                match self
                    .read_and_verify_created_lease(session, &lease_id, feed_range, cancellation)
                    .await
                {
                    Ok(()) => Ok(()),
                    Err(verify_err)
                        if verify_err.status().status_code() == StatusCode::NotFound =>
                    {
                        Err(map_store_error("create_lease", err))
                    }
                    Err(verify_err) => Err(verify_err),
                }
            }
            Err(err) => Err(map_store_error("create_lease", err)),
        }
    }

    async fn read_and_verify_created_lease(
        &self,
        session: &BootstrapSession<'_>,
        lease_id: &str,
        expected_range: &FeedRange,
        cancellation: &CancellationSignal,
    ) -> crate::error::Result<()> {
        let record = execute_lease_store_read(
            "read_created_lease",
            &self.clock,
            Some(cancellation),
            |ctx| {
                let store = Arc::clone(&self.store);
                let key = session.workload_key.clone();
                let id = lease_id.to_owned();
                async move { store.read(&ctx, &key, &id).await }
            },
        )
        .await
        .map_err(|err| map_store_error("read_created_lease", err))?;

        let Some(record) = record else {
            return Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::NotFound))
                .with_message(format!(
                    "expected lease '{lease_id}' to exist after AlreadyExists/Unknown create"
                ))
                .build());
        };
        match parse_coordination_record(&record, &session.workload_identity, session.feed_mode)? {
            CoordinationRecord::Lease(lease) if lease.feed_range == *expected_range => Ok(()),
            CoordinationRecord::Lease(lease) => Err(bad_request(format!(
                "existing lease '{lease_id}' has incompatible feed_range {:?} != {:?}",
                lease.feed_range, expected_range
            ))),
            other => Err(bad_request(format!(
                "expected 'lease' record at '{lease_id}', found {other:?}"
            ))),
        }
    }
}

/// Returns `true` strictly after `BOOTSTRAP_LOCK_EXPIRATION` (`> 60s`) has
/// elapsed monotonically since `first_seen`.
pub(crate) fn is_bootstrap_lock_expired(first_seen: Instant, now: Instant) -> bool {
    now.saturating_duration_since(first_seen) > BOOTSTRAP_LOCK_EXPIRATION
}

// =============================================================================
// 6. Pure Range-Coverage & Overlap Planning (Steps 4d, 5)
// =============================================================================

/// Validates discovered topology & existing leases and returns only the
/// uncovered discovered ranges using forward-only linear matching
/// (`O(P log P + L log L)`).
pub(crate) fn plan_missing_ranges(
    discovered_ranges: &[FeedRange],
    existing_leases: &[LeaseDocument],
    info_exists: bool,
) -> crate::error::Result<Vec<FeedRange>> {
    if discovered_ranges.is_empty() {
        return Err(bad_request(
            "source container returned zero partition key ranges",
        ));
    }

    let mut discovered: Vec<FeedRange> = discovered_ranges.to_vec();
    discovered.sort_by(|a, b| {
        a.min_inclusive()
            .cmp(b.min_inclusive())
            .then_with(|| a.max_exclusive().cmp(b.max_exclusive()))
    });
    if discovered
        .iter()
        .any(|range| range.min_inclusive() >= range.max_exclusive())
    {
        return Err(bad_request(
            "discovered source partition key ranges contain an empty or inverted range",
        ));
    }
    validate_exact_coverage(&FeedRange::full(), discovered.iter()).map_err(|err| {
        bad_request(format!(
            "discovered source partition key ranges do not cleanly tile [\"\", \"FF\"): {err}"
        ))
    })?;

    let mut sorted_existing: Vec<&LeaseDocument> = existing_leases.iter().collect();
    sorted_existing.sort_by(|a, b| {
        a.feed_range
            .min_inclusive()
            .cmp(b.feed_range.min_inclusive())
            .then_with(|| {
                b.feed_range
                    .max_exclusive()
                    .cmp(a.feed_range.max_exclusive())
            })
    });

    validate_existing_overlaps(&sorted_existing, info_exists)?;

    let existing_ranges: Vec<FeedRange> = sorted_existing
        .iter()
        .map(|lease| lease.feed_range.clone())
        .collect();
    let existing_covers_full = union_covers_full_keyspace(&existing_ranges);

    if info_exists {
        if existing_covers_full {
            return Ok(Vec::new());
        }
        return Err(bad_request(
            "lease verification failed: existing leases have a coverage gap after .info exists",
        ));
    }

    // Before `.info` exists: missing coverage when surviving leases already carry
    // progress fails closed rather than silently creating fresh leases.
    if !existing_covers_full
        && sorted_existing
            .iter()
            .any(|lease| lease.continuation_token.is_some() || lease.processed_at.is_some())
    {
        return Err(bad_request(
            "incomplete lease coverage with surviving progress; refusing to initialize missing ranges",
        ));
    }

    // Because `validate_existing_overlaps(..., false)` passed, `sorted_existing` is
    // strictly disjoint and sorted ascending by `min_inclusive`.
    let mut missing = Vec::new();
    let mut idx = 0usize;

    for target in &discovered {
        while idx < sorted_existing.len()
            && sorted_existing[idx].feed_range.max_exclusive() <= target.min_inclusive()
        {
            idx += 1;
        }

        if idx == sorted_existing.len() || !sorted_existing[idx].feed_range.overlaps(target) {
            missing.push(target.clone());
            continue;
        }

        let current = &sorted_existing[idx].feed_range;
        // Case 1: Retained parent covers this discovered child — preserve unchanged.
        if target.is_subset_of(current) {
            continue;
        }

        // Case 2: Existing leases overlapping `target` must exactly tile `target`.
        let start_idx = idx;
        while idx < sorted_existing.len() && sorted_existing[idx].feed_range.overlaps(target) {
            idx += 1;
        }
        if validate_exact_coverage(
            target,
            sorted_existing[start_idx..idx]
                .iter()
                .map(|lease| &lease.feed_range),
        )
        .is_ok()
        {
            continue;
        }

        // Any other overlap is a partial/straddling mismatch — fail without mutating storage.
        return Err(bad_request(format!(
            "existing lease [{}, {}) partially overlaps discovered partition [{}, {})",
            current.min_inclusive().to_canonical_hex(),
            current.max_exclusive().to_canonical_hex(),
            target.min_inclusive().to_canonical_hex(),
            target.max_exclusive().to_canonical_hex(),
        )));
    }

    Ok(missing)
}

/// Validates existing lease overlaps in `O(L)` after sorting by
/// `(min_inclusive ASC, max_exclusive DESC)`.
///
/// Partial straddling overlaps and duplicate identical ranges are always
/// rejected. Strict nested containment (`parent` contains `child`) is permitted
/// only when `allow_nested_parent_child` is `true` (post-`.info` re-verification
/// tolerating an interrupted 3-step split).
fn validate_existing_overlaps(
    sorted_leases: &[&LeaseDocument],
    allow_nested_parent_child: bool,
) -> crate::error::Result<()> {
    let mut stack: Vec<&FeedRange> = Vec::new();
    for lease in sorted_leases {
        let range = &lease.feed_range;
        while stack.last().is_some_and(|top| !top.overlaps(range)) {
            stack.pop();
        }
        if let Some(&parent) = stack.last() {
            if !range.is_subset_of(parent) {
                return Err(bad_request(format!(
                    "partial overlapping leases detected: [{}, {}) overlaps [{}, {})",
                    parent.min_inclusive().to_canonical_hex(),
                    parent.max_exclusive().to_canonical_hex(),
                    range.min_inclusive().to_canonical_hex(),
                    range.max_exclusive().to_canonical_hex(),
                )));
            }
            if range == parent {
                return Err(bad_request(format!(
                    "duplicate lease range detected for '{}'",
                    lease.id
                )));
            }
            if !allow_nested_parent_child {
                return Err(bad_request(format!(
                    "overlapping leases detected before .info exists: [{}, {}) contains [{}, {})",
                    parent.min_inclusive().to_canonical_hex(),
                    parent.max_exclusive().to_canonical_hex(),
                    range.min_inclusive().to_canonical_hex(),
                    range.max_exclusive().to_canonical_hex(),
                )));
            }
        }
        stack.push(range);
    }
    Ok(())
}

/// Returns the minimal sorted, disjoint sub-ranges of `target` not covered by
/// any range in `existing`.
pub(crate) fn uncovered_sub_ranges(target: &FeedRange, existing: &[FeedRange]) -> Vec<FeedRange> {
    let mut overlapping: Vec<&FeedRange> = existing.iter().filter(|r| r.overlaps(target)).collect();
    overlapping.sort_by(|a, b| {
        a.min_inclusive()
            .cmp(b.min_inclusive())
            .then_with(|| b.max_exclusive().cmp(a.max_exclusive()))
    });

    let mut gaps = Vec::new();
    let mut cursor = target.min_inclusive().clone();
    let end = target.max_exclusive();

    for range in overlapping {
        if range.min_inclusive() > &cursor {
            let gap_end = range.min_inclusive().min(end).clone();
            if cursor < gap_end {
                if let Ok(gap) = FeedRange::new(cursor.clone(), gap_end) {
                    gaps.push(gap);
                }
            }
        }
        if range.max_exclusive() > &cursor {
            cursor = range.max_exclusive().min(end).clone();
        }
        if &cursor >= end {
            break;
        }
    }

    if &cursor < end {
        if let Ok(gap) = FeedRange::new(cursor, end.clone()) {
            gaps.push(gap);
        }
    }
    gaps
}

/// Returns `true` if the union of `ranges` completely tiles `target` with zero gaps.
pub(crate) fn union_covers_range(target: &FeedRange, ranges: &[FeedRange]) -> bool {
    uncovered_sub_ranges(target, ranges).is_empty()
}

/// Returns `true` if the union of `ranges` completely tiles `["", "FF")` with zero gaps.
pub(crate) fn union_covers_full_keyspace(ranges: &[FeedRange]) -> bool {
    union_covers_range(&FeedRange::full(), ranges)
}

// =============================================================================
// 7. Source Topology Seam & Error Mapping Helpers
// =============================================================================

/// Narrow source-metadata seam used by [`Bootstrapper`] so production uses
/// [`CosmosDriver`] while Tier 1/2 tests drive deterministic topologies.
#[async_trait]
pub(crate) trait BootstrapTopologySource: Send + Sync {
    async fn refresh_container(
        &self,
        container: &ContainerReference,
    ) -> crate::error::Result<ContainerReference>;

    async fn resolve_account_id(&self) -> crate::error::Result<String>;

    async fn resolve_partition_key_ranges(
        &self,
        container: &ContainerReference,
        force_refresh: bool,
    ) -> crate::error::Result<Vec<PartitionKeyRange>>;
}

#[async_trait]
impl BootstrapTopologySource for CosmosDriver {
    async fn refresh_container(
        &self,
        container: &ContainerReference,
    ) -> crate::error::Result<ContainerReference> {
        let refreshed = self
            .refresh_container_if_recreated(container, OperationOptions::default())
            .await?;
        Ok(refreshed.unwrap_or_else(|| container.clone()))
    }

    async fn resolve_account_id(&self) -> crate::error::Result<String> {
        CosmosDriver::resolve_account_id(self).await
    }

    async fn resolve_partition_key_ranges(
        &self,
        container: &ContainerReference,
        force_refresh: bool,
    ) -> crate::error::Result<Vec<PartitionKeyRange>> {
        self.resolve_all_partition_key_ranges_or_err(
            container,
            force_refresh,
            OperationOptions::default(),
        )
        .await
    }
}

fn cancelled_error(message: &'static str) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::from_parts(
            StatusCode::RequestTimeout,
            Some(status_codes::substatus::CLIENT_OPERATION_TIMEOUT),
        ))
        .with_message(message)
        .build()
}

fn is_cancelled_error(err: &CosmosError) -> bool {
    err.status().status_code() == StatusCode::RequestTimeout
        && err.status().sub_status() == Some(status_codes::substatus::CLIENT_OPERATION_TIMEOUT)
}

fn classify_bootstrap_error(
    err: CosmosError,
    cancellation: Option<&CancellationSignal>,
) -> BootstrapFailure {
    if cancellation.is_some_and(CancellationSignal::is_cancelled) && is_cancelled_error(&err) {
        BootstrapFailure::CancelledCleanly(err)
    } else {
        BootstrapFailure::Failed(err)
    }
}

fn map_store_error(operation: &str, err: LeaseStoreError) -> CosmosError {
    if let Some(cosmos_err) = find_cosmos_error_in_chain(&err) {
        return cosmos_err.clone();
    }
    let status = if err.is_transient() {
        CosmosStatus::new(StatusCode::ServiceUnavailable)
    } else {
        CosmosStatus::new(StatusCode::InternalServerError)
    };
    CosmosError::builder()
        .with_status(status)
        .with_message(format!("lease store '{operation}' failed: {err}"))
        .with_source(err)
        .build()
}

#[cfg(test)]
mod tests {
    use super::{
        is_bootstrap_lock_expired, plan_missing_ranges, BootstrapConfig, BootstrapTopologySource,
        Bootstrapper, BOOTSTRAP_LOCK_EXPIRATION, BOOTSTRAP_LOCK_RENEW_INTERVAL,
    };
    use crate::{
        change_feed::processor::{
            lease_store::{
                ChangeFeedLeaseStore, ConditionalOutcome, CreateOutcome, LeaseStoreContext,
                LeaseStoreError, LeaseStoreListPage, LeaseStoreRecord,
            },
            records::{
                canonical_lease_id, format_rfc3339_utc, ChangeFeedProcessorMode,
                CoordinationRecord, InfoRecord, InitializationClaimRecord, LeaseDocument,
                WorkloadIdentity, INFO_RECORD_ID, LOCK_RECORD_ID,
            },
        },
        clock::Clock,
        models::{
            effective_partition_key::EffectivePartitionKey, partition_key_range::PartitionKeyRange,
            AccountReference, ContainerProperties, ContainerReference, FeedRange,
            PartitionKeyDefinition, SystemProperties,
        },
    };
    use async_trait::async_trait;
    use azure_core::http::{StatusCode, Url};
    use std::{
        collections::HashMap,
        io,
        sync::{
            atomic::{AtomicU32, AtomicU64, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };

    type StoredRecordMap = HashMap<(String, String), (String, Vec<u8>)>;

    #[derive(Default)]
    struct InMemoryLeaseStore {
        records: Mutex<StoredRecordMap>,
        next_etag: AtomicU64,
        lock_reads: AtomicU32,
        list_calls: AtomicU32,
        lease_creates: AtomicU32,
        lock_replaces: AtomicU32,
        lock_deletes: AtomicU32,
        read_lock_delay: Mutex<Option<(Clock, Duration)>>,
        create_lease_delay: Mutex<Option<(Clock, Duration)>>,
        fail_next_lock_renew: Mutex<Option<ConditionalOutcome<String>>>,
        fail_next_lock_delete: Mutex<Option<LeaseStoreError>>,
        fail_first_create_unknown_after_commit: Mutex<bool>,
    }

    impl InMemoryLeaseStore {
        fn new() -> Self {
            Self::default()
        }

        fn next_token(&self) -> String {
            let n = self.next_etag.fetch_add(1, Ordering::SeqCst) + 1;
            format!("\"etag-{n}\"")
        }

        fn insert_raw(&self, workload_key: &str, id: &str, payload: Vec<u8>) -> String {
            let token = self.next_token();
            self.records.lock().unwrap().insert(
                (workload_key.to_owned(), id.to_owned()),
                (token.clone(), payload),
            );
            token
        }

        fn get_raw(&self, workload_key: &str, id: &str) -> Option<(String, Vec<u8>)> {
            self.records
                .lock()
                .unwrap()
                .get(&(workload_key.to_owned(), id.to_owned()))
                .cloned()
        }
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for InMemoryLeaseStore {
        async fn read(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            id: &str,
        ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
            if id == LOCK_RECORD_ID {
                self.lock_reads.fetch_add(1, Ordering::SeqCst);
                let delay = self.read_lock_delay.lock().unwrap().clone();
                if let Some((clock, d)) = delay {
                    clock.sleep(d).await;
                }
            }
            let guard = self.records.lock().unwrap();
            Ok(guard
                .get(&(workload_key.to_owned(), id.to_owned()))
                .map(|(tok, body)| LeaseStoreRecord::new(id, tok.clone(), body.clone())))
        }

        async fn list(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            _continuation: Option<&str>,
            _limit: Option<u32>,
        ) -> Result<LeaseStoreListPage, LeaseStoreError> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            let guard = self.records.lock().unwrap();
            let records = guard
                .iter()
                .filter(|((wk, _), _)| wk == workload_key)
                .map(|((_, id), (tok, body))| LeaseStoreRecord::new(id, tok.clone(), body.clone()))
                .collect();
            Ok(LeaseStoreListPage::new(records, None))
        }

        async fn create(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            id: &str,
            payload: &[u8],
        ) -> Result<CreateOutcome, LeaseStoreError> {
            if id != INFO_RECORD_ID && id != LOCK_RECORD_ID {
                self.lease_creates.fetch_add(1, Ordering::SeqCst);
                let delay = self.create_lease_delay.lock().unwrap().clone();
                if let Some((clock, d)) = delay {
                    clock.sleep(d).await;
                }
            }

            let mut guard = self.records.lock().unwrap();
            let key = (workload_key.to_owned(), id.to_owned());
            if guard.contains_key(&key) {
                return Ok(CreateOutcome::AlreadyExists);
            }
            let token = self.next_token();
            guard.insert(key, (token.clone(), payload.to_vec()));
            drop(guard);

            if id != INFO_RECORD_ID && id != LOCK_RECORD_ID {
                let mut flag = self.fail_first_create_unknown_after_commit.lock().unwrap();
                if *flag {
                    *flag = false;
                    return Err(LeaseStoreError::transient(io::Error::other(
                        "dropped response after commit",
                    )));
                }
            }
            Ok(CreateOutcome::Applied(token))
        }

        async fn replace(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            id: &str,
            expected_concurrency_token: &str,
            payload: &[u8],
        ) -> Result<ConditionalOutcome<String>, LeaseStoreError> {
            if id == LOCK_RECORD_ID {
                self.lock_replaces.fetch_add(1, Ordering::SeqCst);
                if let Some(injected) = self.fail_next_lock_renew.lock().unwrap().take() {
                    return Ok(injected);
                }
            }
            let mut guard = self.records.lock().unwrap();
            let key = (workload_key.to_owned(), id.to_owned());
            let Some((current_token, _)) = guard.get(&key) else {
                return Ok(ConditionalOutcome::NotFound);
            };
            if current_token != expected_concurrency_token {
                return Ok(ConditionalOutcome::ConcurrencyMismatch);
            }
            let next = self.next_token();
            guard.insert(key, (next.clone(), payload.to_vec()));
            Ok(ConditionalOutcome::Applied(next))
        }

        async fn delete(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            id: &str,
            expected_concurrency_token: &str,
        ) -> Result<ConditionalOutcome<()>, LeaseStoreError> {
            if id == LOCK_RECORD_ID {
                self.lock_deletes.fetch_add(1, Ordering::SeqCst);
                if let Some(err) = self.fail_next_lock_delete.lock().unwrap().take() {
                    return Err(err);
                }
            }
            let mut guard = self.records.lock().unwrap();
            let key = (workload_key.to_owned(), id.to_owned());
            let Some((current_token, _)) = guard.get(&key) else {
                return Ok(ConditionalOutcome::NotFound);
            };
            if current_token != expected_concurrency_token {
                return Ok(ConditionalOutcome::ConcurrencyMismatch);
            }
            guard.remove(&key);
            Ok(ConditionalOutcome::Applied(()))
        }
    }

    struct MockTopologySource {
        account_id: String,
        container: ContainerReference,
        ranges: Vec<PartitionKeyRange>,
    }

    #[async_trait]
    impl BootstrapTopologySource for MockTopologySource {
        async fn refresh_container(
            &self,
            _container: &ContainerReference,
        ) -> crate::error::Result<ContainerReference> {
            Ok(self.container.clone())
        }

        async fn resolve_account_id(&self) -> crate::error::Result<String> {
            Ok(self.account_id.clone())
        }

        async fn resolve_partition_key_ranges(
            &self,
            _container: &ContainerReference,
            _force_refresh: bool,
        ) -> crate::error::Result<Vec<PartitionKeyRange>> {
            Ok(self.ranges.clone())
        }
    }

    fn make_container_ref(rid: &str) -> ContainerReference {
        let account = AccountReference::with_account_key(
            Url::parse("https://myaccount.documents.azure.com:443/").unwrap(),
            "ZW11bGF0b3Ita2V5",
        );
        let props = ContainerProperties {
            id: "orders".into(),
            partition_key: PartitionKeyDefinition::from("/pk"),
            vector_embedding_policy: None,
            system_properties: SystemProperties {
                rid: Some(rid.to_owned()),
                ..Default::default()
            },
        };
        ContainerReference::new(
            account,
            "mydb".to_owned(),
            "dbRid1==".to_owned(),
            "orders".to_owned(),
            rid.to_owned(),
            &props,
        )
    }

    fn pkr(id: &str, min: &str, max: &str) -> PartitionKeyRange {
        PartitionKeyRange::new(
            id.to_owned(),
            EffectivePartitionKey::try_from(min).unwrap(),
            EffectivePartitionKey::try_from(max).unwrap(),
        )
    }

    fn range(min: &str, max: &str) -> FeedRange {
        FeedRange::new(
            EffectivePartitionKey::try_from(min).unwrap(),
            EffectivePartitionKey::try_from(max).unwrap(),
        )
        .unwrap()
    }

    fn lease_doc(
        workload_identity: &WorkloadIdentity,
        feed_range: FeedRange,
        continuation_token: Option<&str>,
    ) -> LeaseDocument {
        LeaseDocument {
            id: canonical_lease_id(&feed_range),
            workload_identity: workload_identity.clone(),
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            feed_range,
            owner: None,
            owner_instance_id: None,
            splitting: false,
            continuation_token: continuation_token.map(str::to_owned),
            last_heartbeat_at: None,
            processed_at: None,
        }
    }

    fn sample_workload_identity(container: &ContainerReference) -> WorkloadIdentity {
        WorkloadIdentity {
            workload_name: "billing".to_owned(),
            account_id: "myaccount".to_owned(),
            feed_database_rid: container.database_rid().to_owned(),
            feed_container_rid: container.rid().to_owned(),
        }
    }

    // U-CLK-03 (part 1): Exact 60s boundary vs 60s + 1ns, and 15s renewal resetting waiter timer.
    #[tokio::test]
    async fn lock_expiry_exact_boundary_and_renewal_resets_waiter_timer() {
        let clock = Clock::new_test();
        let t0 = clock.now();
        assert!(!is_bootstrap_lock_expired(
            t0,
            t0 + BOOTSTRAP_LOCK_EXPIRATION
        ));
        assert!(is_bootstrap_lock_expired(
            t0,
            t0 + BOOTSTRAP_LOCK_EXPIRATION + Duration::from_nanos(1)
        ));

        let container = make_container_ref("collRid1==");
        let workload_identity = sample_workload_identity(&container);
        let workload_key = workload_identity.workload_key();
        let store = Arc::new(InMemoryLeaseStore::new());

        // Seed a peer-held `.lock`.
        let peer_claim = CoordinationRecord::InitializationClaim(InitializationClaimRecord {
            id: LOCK_RECORD_ID.to_owned(),
            workload_identity: workload_identity.clone(),
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            worker_name: "peer-worker".to_owned(),
            last_heartbeat_at: format_rfc3339_utc(clock.utc_now()),
        });
        let mut peer_token = store.insert_raw(
            &workload_key,
            LOCK_RECORD_ID,
            peer_claim.to_json_bytes().unwrap(),
        );

        let topology = Arc::new(MockTopologySource {
            account_id: "myaccount".to_owned(),
            container: container.clone(),
            ranges: vec![pkr("0", "", "80"), pkr("1", "80", "FF")],
        });
        let bootstrapper = Bootstrapper::new(
            Arc::clone(&store) as Arc<dyn ChangeFeedLeaseStore>,
            topology,
            clock.clone(),
        );
        let config = BootstrapConfig {
            workload_name: "billing".to_owned(),
            worker_name: "waiter-worker".to_owned(),
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            container: container.clone(),
            lease_verification_enabled_on_restart: false,
        };

        let mut fut = Box::pin(bootstrapper.bootstrap(&config, None));
        assert!(futures::poll!(fut.as_mut()).is_pending());

        // Peer renews every 15s for 75s total (and UTC clock jumps backward 2h!).
        // Waiter must reset its monotonic timer on each renewal and NEVER steal.
        clock.advance_utc(time::Duration::hours(-2));
        for step in 0..5 {
            for _ in 0..3 {
                clock.advance(Duration::from_secs(5));
                assert!(
                    futures::poll!(fut.as_mut()).is_pending(),
                    "waiter must not steal while peer renews (step {step})"
                );
            }
            // Peer renews `.lock`, advancing its concurrency token.
            let renewed = store
                .replace(
                    &LeaseStoreContext::background(),
                    &workload_key,
                    LOCK_RECORD_ID,
                    &peer_token,
                    &peer_claim.to_json_bytes().unwrap(),
                )
                .await
                .unwrap();
            let ConditionalOutcome::Applied(new_tok) = renewed else {
                panic!("peer renewal must succeed");
            };
            peer_token = new_tok;
        }

        // Now peer freezes — let waiter observe the new token and hold at 60s.
        // Advance 5s so waiter observes `peer_token` and sets first_seen.
        clock.advance(Duration::from_secs(5));
        assert!(futures::poll!(fut.as_mut()).is_pending());

        // Advance exactly 60s in 5s steps: at exact 60s waiter MUST NOT steal yet!
        for _ in 0..12 {
            clock.advance(Duration::from_secs(5));
            assert!(
                futures::poll!(fut.as_mut()).is_pending(),
                "waiter must not steal at <= 60s unchanged"
            );
        }

        // One more poll past 60s -> steals via conditional replace and finishes bootstrap!
        clock.advance(Duration::from_secs(5));
        let outcome = fut.await.expect("waiter must steal after > 60s unchanged");
        assert_eq!(outcome.workload_key, workload_key);
        assert!(store.get_raw(&workload_key, INFO_RECORD_ID).is_some());
        assert!(store.get_raw(&workload_key, LOCK_RECORD_ID).is_none());
        assert!(store.get_raw(&workload_key, "-80").is_some());
        assert!(store.get_raw(&workload_key, "80-FF").is_some());
        assert_eq!(store.list_calls.load(Ordering::SeqCst), 1);
    }

    // U-CLK-03 (part 2): 15s renewal runs during long creates with ZERO per-create `.lock` reads,
    // deletes `.lock` with the latest renewed token, and aborts new creates cleanly on 412/404.
    #[tokio::test]
    async fn lock_renews_every_15s_with_zero_per_create_reads_and_aborts_on_412_or_404() {
        // 1. Healthy long bootstrap: 20 ranges, each create takes 8s -> triggers >= 1 renewal,
        // zero `.lock` reads during creates, and `.lock` delete succeeds with latest renewed ETag.
        {
            let clock = Clock::new_test();
            let container = make_container_ref("collRid1==");
            let store = Arc::new(InMemoryLeaseStore::new());
            *store.create_lease_delay.lock().unwrap() =
                Some((clock.clone(), Duration::from_secs(8)));

            // Build 16 contiguous ranges tiling ["", "FF").
            let mut ranges = Vec::new();
            for i in 0u8..16 {
                let min = if i == 0 {
                    String::new()
                } else {
                    format!("{:02X}", i * 16)
                };
                let max = if i == 15 {
                    "FF".to_owned()
                } else {
                    format!("{:02X}", (i + 1) * 16)
                };
                ranges.push(pkr(&i.to_string(), &min, &max));
            }

            let topology = Arc::new(MockTopologySource {
                account_id: "myaccount".to_owned(),
                container: container.clone(),
                ranges,
            });
            let bootstrapper = Bootstrapper::new(
                Arc::clone(&store) as Arc<dyn ChangeFeedLeaseStore>,
                topology,
                clock.clone(),
            );
            let config = BootstrapConfig {
                workload_name: "billing".to_owned(),
                worker_name: "w1".to_owned(),
                feed_mode: ChangeFeedProcessorMode::LatestVersion,
                container: container.clone(),
                lease_verification_enabled_on_restart: false,
            };

            let mut fut = Box::pin(bootstrapper.bootstrap(&config, None));
            assert!(futures::poll!(fut.as_mut()).is_pending());

            // Wave 1 (8 creates in flight) finishes at 8s; wave 2 starts at 8s, renewal fires at 15s,
            // wave 2 finishes at 16s.
            clock.advance(Duration::from_secs(8));
            assert!(futures::poll!(fut.as_mut()).is_pending());
            clock.advance(Duration::from_secs(7));
            assert!(futures::poll!(fut.as_mut()).is_pending());
            assert_eq!(store.lock_replaces.load(Ordering::SeqCst), 1);
            clock.advance(Duration::from_secs(1));

            let outcome = fut.await.expect("long bootstrap with renewal must succeed");
            assert_eq!(store.lock_reads.load(Ordering::SeqCst), 0);
            assert_eq!(store.lease_creates.load(Ordering::SeqCst), 16);
            assert_eq!(store.lock_deletes.load(Ordering::SeqCst), 1);
            assert!(store
                .get_raw(&outcome.workload_key, LOCK_RECORD_ID)
                .is_none());
            assert!(store
                .get_raw(&outcome.workload_key, INFO_RECORD_ID)
                .is_some());
        }

        // 2. Renewal returning 412 (ConcurrencyMismatch) or 404 (NotFound) aborts new creates cleanly.
        for (injected, expected_status) in [
            (
                ConditionalOutcome::ConcurrencyMismatch,
                StatusCode::PreconditionFailed,
            ),
            (ConditionalOutcome::NotFound, StatusCode::NotFound),
        ] {
            let clock = Clock::new_test();
            let container = make_container_ref("collRid1==");
            let store = Arc::new(InMemoryLeaseStore::new());
            // Each create takes 20s so the 15s renewal fires while wave 1 (8 of 16) is in flight.
            *store.create_lease_delay.lock().unwrap() =
                Some((clock.clone(), Duration::from_secs(20)));
            *store.fail_next_lock_renew.lock().unwrap() = Some(injected);

            let mut ranges = Vec::new();
            for i in 0u8..16 {
                let min = if i == 0 {
                    String::new()
                } else {
                    format!("{:02X}", i * 16)
                };
                let max = if i == 15 {
                    "FF".to_owned()
                } else {
                    format!("{:02X}", (i + 1) * 16)
                };
                ranges.push(pkr(&i.to_string(), &min, &max));
            }

            let topology = Arc::new(MockTopologySource {
                account_id: "myaccount".to_owned(),
                container: container.clone(),
                ranges,
            });
            let bootstrapper = Bootstrapper::new(
                Arc::clone(&store) as Arc<dyn ChangeFeedLeaseStore>,
                topology,
                clock.clone(),
            );
            let config = BootstrapConfig {
                workload_name: "billing".to_owned(),
                worker_name: "w1".to_owned(),
                feed_mode: ChangeFeedProcessorMode::LatestVersion,
                container: container.clone(),
                lease_verification_enabled_on_restart: false,
            };

            let mut fut = Box::pin(bootstrapper.bootstrap(&config, None));
            assert!(futures::poll!(fut.as_mut()).is_pending());
            assert_eq!(store.lease_creates.load(Ordering::SeqCst), 8);

            // At 15s renewal hits 412/404 -> aborts wave 2 (never admits leases 9..16) and skips delete!
            clock.advance(BOOTSTRAP_LOCK_RENEW_INTERVAL);
            let err = fut.await.expect_err("lost renewal must fail bootstrap");
            assert_eq!(err.status().status_code(), expected_status);
            assert_eq!(
                store.lease_creates.load(Ordering::SeqCst),
                8,
                "must stop admitting new lease creates after lock loss"
            );
            assert_eq!(
                store.lock_deletes.load(Ordering::SeqCst),
                0,
                "must not delete peer's lock after renewal loss"
            );
            assert!(store
                .get_raw(
                    &sample_workload_identity(&container).workload_key(),
                    INFO_RECORD_ID
                )
                .is_none());
        }
    }

    #[test]
    fn coverage_planner_handles_interrupted_splits_retained_parents_and_rejects_corruption() {
        let container = make_container_ref("collRid1==");
        let workload_identity = sample_workload_identity(&container);
        let discovered = vec![range("", "40"), range("40", "80"), range("80", "FF")];

        // 1. After `.info` exists (re-verify): nested parent+children from an interrupted split is permitted!
        let interrupted_split = vec![
            lease_doc(&workload_identity, range("", "80"), Some("parent-tok")),
            lease_doc(&workload_identity, range("", "40"), Some("child-tok")),
            lease_doc(&workload_identity, range("80", "FF"), Some("peer-tok")),
        ];
        let missing = plan_missing_ranges(&discovered, &interrupted_split, true).unwrap();
        assert!(missing.is_empty());

        // 2. Before `.info` exists: the exact same overlap is rejected without mutating storage!
        let err = plan_missing_ranges(&discovered, &interrupted_split, false).unwrap_err();
        assert_eq!(err.status().status_code(), StatusCode::BadRequest);

        // 3. Partial straddling overlap is rejected even when `.info` exists.
        let straddling = vec![
            lease_doc(&workload_identity, range("", "60"), None),
            lease_doc(&workload_identity, range("40", "FF"), None),
        ];
        assert_eq!(
            plan_missing_ranges(&discovered, &straddling, true)
                .unwrap_err()
                .status()
                .status_code(),
            StatusCode::BadRequest
        );

        // 4. Coverage gap when `.info` exists fails closed.
        let gap = vec![
            lease_doc(&workload_identity, range("", "40"), None),
            lease_doc(&workload_identity, range("80", "FF"), None),
        ];
        assert_eq!(
            plan_missing_ranges(&discovered, &gap, true)
                .unwrap_err()
                .status()
                .status_code(),
            StatusCode::BadRequest
        );

        // 5. Missing range with surviving progress before `.info` exists fails closed.
        let surviving_progress = vec![lease_doc(
            &workload_identity,
            range("", "40"),
            Some("tok-1"),
        )];
        assert_eq!(
            plan_missing_ranges(&discovered, &surviving_progress, false)
                .unwrap_err()
                .status()
                .status_code(),
            StatusCode::BadRequest
        );

        // 6. Retained parent covering split children before `.info` is preserved unchanged;
        // only uncovered `[80, FF)` is returned as missing.
        let retained_parent = vec![lease_doc(&workload_identity, range("", "80"), None)];
        let missing = plan_missing_ranges(&discovered, &retained_parent, false).unwrap();
        assert_eq!(missing, vec![range("80", "FF")]);

        // 7. Existing sub-leases completely tiling a merged discovered partition before `.info`
        // are preserved unchanged; only uncovered `[80, FF)` is returned as missing.
        let merged_discovered = vec![range("", "80"), range("80", "FF")];
        let tiling_children = vec![
            lease_doc(&workload_identity, range("", "40"), None),
            lease_doc(&workload_identity, range("40", "80"), None),
        ];
        let missing = plan_missing_ranges(&merged_discovered, &tiling_children, false).unwrap();
        assert_eq!(missing, vec![range("80", "FF")]);

        // 8. Existing sub-lease covering only part of a discovered partition fails closed.
        let partial_sub = vec![lease_doc(&workload_identity, range("", "40"), None)];
        assert_eq!(
            plan_missing_ranges(&merged_discovered, &partial_sub, false)
                .unwrap_err()
                .status()
                .status_code(),
            StatusCode::BadRequest
        );

        // 9. Existing lease straddling a discovered partition boundary fails closed.
        let straddling_boundary = vec![lease_doc(&workload_identity, range("20", "A0"), None)];
        assert_eq!(
            plan_missing_ranges(&merged_discovered, &straddling_boundary, false)
                .unwrap_err()
                .status()
                .status_code(),
            StatusCode::BadRequest
        );
    }

    #[tokio::test]
    async fn reverify_on_restart_accepts_interrupted_split_without_mutating_leases() {
        let clock = Clock::new_test();
        let container = make_container_ref("collRid1==");
        let workload_identity = sample_workload_identity(&container);
        let workload_key = workload_identity.workload_key();
        let store = Arc::new(InMemoryLeaseStore::new());

        let info = CoordinationRecord::Info(InfoRecord {
            id: INFO_RECORD_ID.to_owned(),
            workload_identity: workload_identity.clone(),
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
        });
        let info_etag =
            store.insert_raw(&workload_key, INFO_RECORD_ID, info.to_json_bytes().unwrap());

        // Seed interrupted-split state: parent `["", "80")` + progressed child `["", "40")`
        // + sibling `["80", "FF")`, while `[40, 80)` has not been created yet.
        let parent = lease_doc(&workload_identity, range("", "80"), Some("parent-tok"));
        let child = lease_doc(&workload_identity, range("", "40"), Some("child-tok"));
        let sibling = lease_doc(&workload_identity, range("80", "FF"), Some("peer-tok"));

        let parent_etag = store.insert_raw(
            &workload_key,
            &parent.id,
            CoordinationRecord::Lease(parent.clone())
                .to_json_bytes()
                .unwrap(),
        );
        let child_etag = store.insert_raw(
            &workload_key,
            &child.id,
            CoordinationRecord::Lease(child.clone())
                .to_json_bytes()
                .unwrap(),
        );
        let sibling_etag = store.insert_raw(
            &workload_key,
            &sibling.id,
            CoordinationRecord::Lease(sibling.clone())
                .to_json_bytes()
                .unwrap(),
        );

        let topology = Arc::new(MockTopologySource {
            account_id: "myaccount".to_owned(),
            container: container.clone(),
            ranges: vec![
                pkr("1", "", "40"),
                pkr("2", "40", "80"),
                pkr("3", "80", "FF"),
            ],
        });
        let bootstrapper = Bootstrapper::new(
            Arc::clone(&store) as Arc<dyn ChangeFeedLeaseStore>,
            topology,
            clock,
        );
        let config = BootstrapConfig {
            workload_name: "billing".to_owned(),
            worker_name: "worker-restart".to_owned(),
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            container,
            lease_verification_enabled_on_restart: true,
        };

        let outcome = bootstrapper
            .bootstrap(&config, None)
            .await
            .expect("re-verify on restart must tolerate interrupted split overlap");
        assert_eq!(outcome.workload_key, workload_key);
        assert_eq!(store.list_calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.lease_creates.load(Ordering::SeqCst), 0);
        assert_eq!(store.lock_deletes.load(Ordering::SeqCst), 1);
        assert!(store.get_raw(&workload_key, LOCK_RECORD_ID).is_none());

        // Existing `.info` and leases (including progressed child token) remain untouched.
        assert_eq!(
            store.get_raw(&workload_key, INFO_RECORD_ID).unwrap().0,
            info_etag
        );
        assert_eq!(
            store.get_raw(&workload_key, &parent.id).unwrap().0,
            parent_etag
        );
        assert_eq!(
            store.get_raw(&workload_key, &child.id).unwrap().0,
            child_etag
        );
        assert_eq!(
            store.get_raw(&workload_key, &sibling.id).unwrap().0,
            sibling_etag
        );
    }

    #[tokio::test]
    async fn fast_path_unknown_create_recovery_and_cleanup_error_preservation() {
        let clock = Clock::new_test();
        let container = make_container_ref("collRid1==");
        let store = Arc::new(InMemoryLeaseStore::new());
        *store.fail_first_create_unknown_after_commit.lock().unwrap() = true;

        let topology = Arc::new(MockTopologySource {
            account_id: "myaccount".to_owned(),
            container: container.clone(),
            ranges: vec![pkr("0", "", "80"), pkr("1", "80", "FF")],
        });
        let bootstrapper = Bootstrapper::new(
            Arc::clone(&store) as Arc<dyn ChangeFeedLeaseStore>,
            topology,
            clock.clone(),
        );
        let config = BootstrapConfig {
            workload_name: "billing".to_owned(),
            worker_name: "w1".to_owned(),
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            container: container.clone(),
            lease_verification_enabled_on_restart: false,
        };

        // First run: committed-but-dropped Unknown create recovers via read-back validation.
        let outcome = bootstrapper
            .bootstrap(&config, None)
            .await
            .expect("bootstrap recovers from unknown create via read-back");
        assert_eq!(store.list_calls.load(Ordering::SeqCst), 1);
        assert!(store
            .get_raw(&outcome.workload_key, INFO_RECORD_ID)
            .is_some());

        // Second run: `.info` fast path skips `.lock` and `list()` completely.
        let lock_deletes_before = store.lock_deletes.load(Ordering::SeqCst);
        let lists_before = store.list_calls.load(Ordering::SeqCst);
        bootstrapper
            .bootstrap(&config, None)
            .await
            .expect("fast path succeeds");
        assert_eq!(
            store.lock_deletes.load(Ordering::SeqCst),
            lock_deletes_before
        );
        assert_eq!(store.list_calls.load(Ordering::SeqCst), lists_before);

        // Third run with re-verify enabled + lock cleanup failure propagates cleanup error.
        *store.fail_next_lock_delete.lock().unwrap() = Some(
            LeaseStoreError::permanent(io::Error::other("cleanup denied")).with_write_not_applied(),
        );
        let mut reverify_cfg = config.clone();
        reverify_cfg.lease_verification_enabled_on_restart = true;
        let err = bootstrapper
            .bootstrap(&reverify_cfg, None)
            .await
            .expect_err("cleanup delete error must be surfaced");
        assert!(err.to_string().contains("cleanup denied"));
    }

    #[cfg(feature = "__internal_in_memory_emulator")]
    #[tokio::test]
    async fn bootstrap_retains_refreshed_container_reference_after_pre_start_recreation() {
        use crate::{
            change_feed::processor::CosmosDbLeaseStore,
            in_memory_emulator::{
                ConsistencyLevel, ContainerConfig, InMemoryEmulatorHttpClient,
                VirtualAccountConfig, VirtualRegion,
            },
            models::{CosmosOperation, DatabaseReference},
            options::{DriverOptions, OperationOptions},
        };

        let gateway_url = Url::parse("https://eastus.emulator.local").unwrap();
        let config =
            VirtualAccountConfig::new(vec![VirtualRegion::new("East US", gateway_url.clone())])
                .unwrap()
                .with_consistency(ConsistencyLevel::Session);

        let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
        emulator.store().create_database("testdb");
        emulator.store().create_container_with_config(
            "testdb",
            "source",
            PartitionKeyDefinition::from("/pk"),
            ContainerConfig::new()
                .with_partition_count(2)
                .build()
                .unwrap(),
        );
        emulator.store().create_container_with_config(
            "testdb",
            "leases",
            PartitionKeyDefinition::from("/id"),
            ContainerConfig::new()
                .with_partition_count(1)
                .build()
                .unwrap(),
        );

        let runtime = emulator.runtime_builder().build().await.unwrap();
        let account = AccountReference::with_account_key(gateway_url, "ZW11bGF0b3Ita2V5");
        let driver = runtime
            .create_driver(DriverOptions::builder(account).build())
            .await
            .unwrap();

        let original_source = driver
            .resolve_container("testdb", "source", OperationOptions::default())
            .await
            .unwrap();
        let lease_container = driver
            .resolve_container("testdb", "leases", OperationOptions::default())
            .await
            .unwrap();

        let lease_store: Arc<dyn ChangeFeedLeaseStore> = Arc::new(CosmosDbLeaseStore::new(
            Arc::clone(&driver),
            lease_container,
        ));
        let topology: Arc<dyn BootstrapTopologySource> = driver.clone();
        let bootstrapper = Bootstrapper::new(Arc::clone(&lease_store), topology, Clock::default());

        // 1. Bootstrap original source container.
        let cfg = BootstrapConfig {
            workload_name: "orders".to_owned(),
            worker_name: "worker-1".to_owned(),
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            container: original_source.clone(),
            lease_verification_enabled_on_restart: false,
        };
        let first = bootstrapper
            .bootstrap(&cfg, None)
            .await
            .expect("first bootstrap succeeds");
        assert_eq!(first.container.rid(), original_source.rid());

        // 2. Delete and recreate `source` container with the same name (gets a brand-new RID).
        driver
            .execute_singleton_operation(
                CosmosOperation::delete_container(original_source.clone()),
                OperationOptions::default(),
            )
            .await
            .unwrap();
        let db_ref = DatabaseReference::from_name(driver.account().clone(), "testdb");
        driver
            .execute_singleton_operation(
                CosmosOperation::create_container(db_ref).with_body(
                    serde_json::json!({
                        "id": "source",
                        "partitionKey": { "paths": ["/pk"], "kind": "Hash", "version": 2 }
                    })
                    .to_string()
                    .into_bytes(),
                ),
                OperationOptions::default(),
            )
            .await
            .unwrap();

        // 3. Bootstrap again using the stale `original_source` handle: must detect recreation,
        // retain the refreshed ContainerReference (new RID), and initialize a brand-new workload_key!
        let second = bootstrapper
            .bootstrap(&cfg, None)
            .await
            .expect("bootstrap after pre-start container recreation succeeds");
        assert_ne!(second.container.rid(), original_source.rid());
        assert_eq!(
            second.workload_identity.feed_container_rid,
            second.container.rid()
        );
        assert_ne!(second.workload_key, first.workload_key);

        // Both old and new workloads have their own isolated `.info` + leases.
        let ctx = LeaseStoreContext::background();
        assert!(lease_store
            .read(&ctx, &first.workload_key, INFO_RECORD_ID)
            .await
            .unwrap()
            .is_some());
        assert!(lease_store
            .read(&ctx, &second.workload_key, INFO_RECORD_ID)
            .await
            .unwrap()
            .is_some());
        let new_page = lease_store
            .list(&ctx, &second.workload_key, None, None)
            .await
            .unwrap();
        assert!(new_page.records.len() >= 2);
    }
}
