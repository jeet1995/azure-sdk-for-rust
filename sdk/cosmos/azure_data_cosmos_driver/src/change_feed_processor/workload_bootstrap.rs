// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Initialize a workload before handing its leases to the supervisor.

use crate::{
    change_feed::processor::{
        lease_persistence::{create_or_confirm, list_leases, map_store_error},
        lease_store::{
            execute_lease_store_mutation, execute_lease_store_read, sleep_or_cancel,
            CancellationSignal, CancellationSource, ChangeFeedLeaseStore, CreateOutcome,
            DeleteCondition, LeaseStoreError, LeaseStoreRecord, LeaseStoreRecordKey, LockRenewal,
            ReplaceOutcome,
        },
        lease_store_records::{
            bad_request, bootstrap_lock_payload, info_payload, invalid_record,
            parse_coordination_record, validate_worker_name, validate_workload_name,
            ChangeFeedProcessorMode, CoordinationRecord, Lease, WorkloadIdentity, INFO_RECORD_ID,
            LOCK_RECORD_ID,
        },
    },
    clock::Clock,
    driver::CosmosDriver,
    error::{status_codes, CosmosError, CosmosStatus, Result},
    models::{
        effective_partition_key::EffectivePartitionKey, partition_key_range::PartitionKeyRange,
        ContainerReference, FeedRange,
    },
    options::OperationOptions,
};
use azure_core::http::StatusCode;
use futures::{
    future::{self, Either},
    pin_mut,
    stream::{FuturesUnordered, StreamExt},
};
use std::{
    error::Error,
    io,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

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

/// Identity pinned to the processor, including across stop/start cycles.
#[derive(Clone, Debug)]
pub(crate) struct BootstrappedWorkload {
    /// Refreshed source container reference (reflecting any pre-start recreation).
    pub container: ContainerReference,
    pub workload_identity: WorkloadIdentity,
}

pub(crate) struct Bootstrapper {
    store: Arc<dyn ChangeFeedLeaseStore>,
    driver: Arc<CosmosDriver>,
    clock: Clock,
    resolved: OnceLock<BootstrappedWorkload>,
}

impl Bootstrapper {
    pub(crate) fn new(
        store: Arc<dyn ChangeFeedLeaseStore>,
        driver: Arc<CosmosDriver>,
        clock: Clock,
    ) -> Self {
        Self {
            store,
            driver,
            clock,
            resolved: OnceLock::new(),
        }
    }

    pub(super) async fn bootstrap(
        &self,
        config: &BootstrapConfig,
        cancellation: Option<&CancellationSignal>,
    ) -> Result<BootstrappedWorkload> {
        validate_workload_name(&config.workload_name)?;
        validate_worker_name(&config.worker_name)?;
        execute_lease_store_read("validate", &self.clock, cancellation, |ctx| async move {
            self.store.validate(&ctx).await
        })
        .await
        .map_err(|err| read_error("validate", err, cancellation))?;

        let resolution = self.resolve_workload(config);
        let workload = if let Some(signal) = cancellation {
            let cancelled = signal.cancelled();
            pin_mut!(cancelled, resolution);
            match future::select(cancelled, resolution).await {
                Either::Left(_) => {
                    return Err(cancelled_error(
                        "bootstrap cancelled during identity resolution",
                    ))
                }
                Either::Right((result, _)) => result?,
            }
        } else {
            resolution.await?
        };
        let run = Initialization {
            bootstrapper: self,
            workload_key: workload.workload_identity.workload_key(),
            workload,
            config,
        };
        let initialized = run.has_initialization_marker(cancellation).await?;
        let fast_path = initialized && !config.lease_verification_enabled_on_restart;
        if !fast_path {
            if let Some((lock_token, write_started_at)) = run.acquire_lock(cancellation).await? {
                run.initialize(lock_token, write_started_at, cancellation)
                    .await?;
            }
        }
        tracing::info!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.bootstrap_completed",
            workload_name = %config.workload_name,
            worker_name = %config.worker_name,
            container_rid = %workload.container.rid(),
            fast_path,
            "CFP bootstrap completed"
        );
        Ok(workload.clone())
    }

    async fn resolve_workload(&self, config: &BootstrapConfig) -> Result<&BootstrappedWorkload> {
        if let Some(workload) = self.resolved.get() {
            return Ok(workload);
        }
        let container = self
            .driver
            .refresh_container_if_recreated(&config.container, OperationOptions::default())
            .await?
            .unwrap_or_else(|| config.container.clone());
        let workload_identity = WorkloadIdentity {
            workload_name: config.workload_name.clone(),
            account_id: self.driver.resolve_account_id().await?,
            feed_database_rid: container.database_rid().to_owned(),
            feed_container_rid: container.rid().to_owned(),
        };
        Ok(self.resolved.get_or_init(|| BootstrappedWorkload {
            container,
            workload_identity,
        }))
    }
}

struct Initialization<'a> {
    bootstrapper: &'a Bootstrapper,
    workload_key: String,
    workload: &'a BootstrappedWorkload,
    config: &'a BootstrapConfig,
}

impl Initialization<'_> {
    async fn read(
        &self,
        id: &str,
        cancellation: Option<&CancellationSignal>,
    ) -> Result<Option<(CoordinationRecord, String)>> {
        let record = execute_lease_store_read(
            "read",
            &self.bootstrapper.clock,
            cancellation,
            |ctx| async move {
                self.bootstrapper
                    .store
                    .read(
                        &ctx,
                        LeaseStoreRecordKey {
                            workload_key: &self.workload_key,
                            id,
                        },
                    )
                    .await
            },
        )
        .await
        .map_err(|err| read_error("read", err, cancellation))?;
        record
            .map(|record| {
                if record.id != id {
                    return Err(invalid_record("lease store returned a different record ID"));
                }
                Ok((self.parse(&record)?, record.concurrency_token))
            })
            .transpose()
    }

    fn parse(&self, record: &LeaseStoreRecord) -> Result<CoordinationRecord> {
        parse_coordination_record(record, self.config.feed_mode)
    }

    async fn has_initialization_marker(
        &self,
        cancellation: Option<&CancellationSignal>,
    ) -> Result<bool> {
        match self.read(INFO_RECORD_ID, cancellation).await? {
            None => Ok(false),
            Some((CoordinationRecord::Info, _)) => Ok(true),
            Some(_) => Err(invalid_record("expected an info marker at .info")),
        }
    }

    /// `None` means a peer completed initialization while we waited.
    async fn acquire_lock(
        &self,
        cancellation: Option<&CancellationSignal>,
    ) -> Result<Option<(String, Instant)>> {
        let clock = &self.bootstrapper.clock;
        let mut observation: Option<(String, Instant)> = None;
        let mut delay = BOOTSTRAP_LOCK_WAIT_INITIAL;
        loop {
            if observation.is_none() {
                let (outcome, started_at) = execute_lease_store_mutation(
                    "create_lock",
                    clock,
                    None,
                    cancellation,
                    |ctx| async move {
                        let payload = self.build_lock_payload()?;
                        let start = clock.now();
                        self.bootstrapper
                            .store
                            .create(
                                &ctx,
                                LeaseStoreRecordKey {
                                    workload_key: &self.workload_key,
                                    id: LOCK_RECORD_ID,
                                },
                                &payload,
                            )
                            .await
                            .map(|outcome| (outcome, start))
                    },
                )
                .await
                .map_err(|err| write_error("create_lock", err, cancellation))?;
                if let CreateOutcome::Created(token) = outcome {
                    return Ok(Some((validate_occ_token(token)?, started_at)));
                }
            }

            let Some((record, token)) = self.read(LOCK_RECORD_ID, cancellation).await? else {
                observation = None;
                delay = BOOTSTRAP_LOCK_WAIT_INITIAL;
                continue;
            };
            if !matches!(record, CoordinationRecord::BootstrapLock) {
                return Err(invalid_record("expected a bootstrap lock at .lock"));
            }
            let now = clock.now();
            match &observation {
                Some((observed_token, first_seen_at)) if *observed_token == token => {
                    if is_bootstrap_lock_expired(*first_seen_at, now) {
                        let (outcome, started_at) = self
                            .replace_lock(&token, None, cancellation)
                            .await
                            .map_err(|err| write_error("takeover_lock", err, cancellation))?;
                        if let ReplaceOutcome::Replaced(new_token) = outcome {
                            return Ok(Some((validate_occ_token(new_token)?, started_at)));
                        }
                        observation = None;
                    }
                }
                _ => observation = Some((token, now)),
            }
            if !sleep_or_cancel(clock, delay, cancellation).await {
                return Err(cancelled_error("cancelled while waiting for .lock"));
            }
            if self.has_initialization_marker(cancellation).await?
                && !self.config.lease_verification_enabled_on_restart
            {
                return Ok(None);
            }
            delay = (delay * 2).min(BOOTSTRAP_LOCK_WAIT_MAX);
        }
    }

    fn build_lock_payload(&self) -> std::result::Result<Vec<u8>, LeaseStoreError> {
        bootstrap_lock_payload(
            self.config.feed_mode,
            &self.config.worker_name,
            time::OffsetDateTime::now_utc(),
        )
        .map_err(|err| LeaseStoreError::permanent(err).with_write_not_applied())
    }

    async fn replace_lock(
        &self,
        token: &str,
        renewal: Option<LockRenewal<'_>>,
        cancellation: Option<&CancellationSignal>,
    ) -> std::result::Result<(ReplaceOutcome, Instant), LeaseStoreError> {
        let clock = &self.bootstrapper.clock;
        let operation = if renewal.is_some() {
            "renew_lock"
        } else {
            "takeover_lock"
        };
        execute_lease_store_mutation(operation, clock, renewal, cancellation, |ctx| async move {
            let payload = self.build_lock_payload()?;
            let start = clock.now();
            self.bootstrapper
                .store
                .replace(
                    &ctx,
                    LeaseStoreRecordKey {
                        workload_key: &self.workload_key,
                        id: LOCK_RECORD_ID,
                    },
                    token,
                    &payload,
                )
                .await
                .map(|outcome| (outcome, start))
        })
        .await
    }

    async fn initialize(
        &self,
        lock_token: String,
        write_started_at: Instant,
        shutdown: Option<&CancellationSignal>,
    ) -> Result<()> {
        let stop = CancellationSource::new();
        let signal = stop.signal();
        let initialize = async {
            let result = self.initialize_under_lock(&stop).await;
            stop.cancel();
            result
        };
        let renew = async {
            let result = self
                .renew_lock(lock_token, write_started_at, &signal, shutdown)
                .await;
            stop.cancel();
            result
        };
        // Keep both local outcomes so an uncertain renewal cannot authorize cleanup.
        let work = future::join(renew, initialize);
        let (renewal, initialization) = if let Some(shutdown) = shutdown {
            let cancelled = shutdown.cancelled();
            pin_mut!(work, cancelled);
            match future::select(cancelled, work).await {
                Either::Left(((), pending)) => {
                    stop.cancel();
                    pending.await
                }
                Either::Right((outcomes, _)) => outcomes,
            }
        } else {
            work.await
        };

        // Only a confirmed lock can be released. Never fetch a newer token for cleanup.
        let token = match renewal {
            Ok(token) => token,
            Err(loss) => {
                if let Err(primary) = initialization {
                    if !is_cancelled_error(&primary) {
                        return Err(combined_error(primary, "bootstrap lock renewal", loss));
                    }
                }
                return Err(loss);
            }
        };
        let cleanup = execute_lease_store_mutation(
            "delete_lock",
            &self.bootstrapper.clock,
            None,
            None,
            |ctx| {
                let token = &token;
                async move {
                    self.bootstrapper
                        .store
                        .delete(
                            &ctx,
                            LeaseStoreRecordKey {
                                workload_key: &self.workload_key,
                                id: LOCK_RECORD_ID,
                            },
                            DeleteCondition::IfMatch(token),
                        )
                        .await
                }
            },
        )
        .await
        .map_err(|err| map_store_error("delete_lock", err));
        match (initialization, cleanup) {
            (Err(primary), Err(cleanup)) => {
                Err(combined_error(primary, "bootstrap lock cleanup", cleanup))
            }
            (result, Ok(())) => result,
            (Ok(()), Err(cleanup)) => Err(cleanup),
        }
    }

    async fn initialize_under_lock(&self, stop: &CancellationSource) -> Result<()> {
        let signal = &stop.signal();
        let initialized = self.has_initialization_marker(Some(signal)).await?;
        if initialized && !self.config.lease_verification_enabled_on_restart {
            return Ok(());
        }
        let lookup = self
            .bootstrapper
            .driver
            .resolve_all_partition_key_ranges_or_err(
                &self.workload.container,
                true,
                OperationOptions::default(),
            );
        let cancelled = signal.cancelled();
        pin_mut!(lookup, cancelled);
        let partitions = match future::select(cancelled, lookup).await {
            Either::Left(_) => {
                return Err(cancelled_error(
                    "bootstrap cancelled during range discovery",
                ))
            }
            Either::Right((result, _)) => result?,
        };
        let mut leases = list_leases(
            self.bootstrapper.store.as_ref(),
            &self.workload_key,
            self.config.feed_mode,
            &self.bootstrapper.clock,
            signal,
        )
        .await
        .map_err(|err| read_error("list_leases", err, Some(signal)))?;
        let missing = plan_initial_lease_creation(&partitions, &mut leases, initialized)?;
        if initialized {
            return Ok(());
        }

        self.create_missing_leases(missing, stop).await?;
        self.publish_initialization_marker(signal).await
    }

    async fn create_missing_leases(
        &self,
        missing: Vec<FeedRange>,
        stop: &CancellationSource,
    ) -> Result<()> {
        let signal = stop.signal();
        let mut ranges = missing.into_iter();
        let mut pending = FuturesUnordered::new();
        let mut failure = None;
        loop {
            while !stop.is_cancelled() && pending.len() < BOOTSTRAP_CREATE_CONCURRENCY {
                let Some(range) = ranges.next() else { break };
                pending.push(self.create_processing_lease(range, &signal));
            }
            match pending.next().await {
                Some(Ok(())) => {}
                Some(Err(err)) => {
                    // Stop new creates and retries. Issued creates may still commit.
                    stop.cancel();
                    failure.get_or_insert(err);
                }
                None => break,
            }
        }
        if let Some(err) = failure {
            return Err(err);
        }
        if stop.is_cancelled() {
            return Err(cancelled_error(
                "bootstrap cancelled before .info publication",
            ));
        }
        Ok(())
    }

    async fn create_processing_lease(
        &self,
        range: FeedRange,
        signal: &CancellationSignal,
    ) -> Result<()> {
        self.create_or_confirm_bootstrap_record(Some(range), signal)
            .await
    }

    async fn publish_initialization_marker(&self, signal: &CancellationSignal) -> Result<()> {
        self.create_or_confirm_bootstrap_record(None, signal).await
    }

    async fn create_or_confirm_bootstrap_record(
        &self,
        range: Option<FeedRange>,
        signal: &CancellationSignal,
    ) -> Result<()> {
        let mode = self.config.feed_mode;
        let (operation, id, payload) = match &range {
            Some(range) => {
                let lease = Lease::initial(range.clone());
                let payload = lease.payload(mode, None)?;
                ("create_lease", lease.id, payload)
            }
            None => (
                "create_info",
                INFO_RECORD_ID.to_owned(),
                info_payload(mode)?,
            ),
        };
        create_or_confirm(
            self.bootstrapper.store.as_ref(),
            LeaseStoreRecordKey {
                workload_key: &self.workload_key,
                id: &id,
            },
            mode,
            &payload,
            operation,
            &self.bootstrapper.clock,
            signal,
        )
        .await
        .map_err(|err| write_error(operation, err, Some(signal)))
    }

    async fn renew_lock(
        &self,
        mut token: String,
        mut started_at: Instant,
        signal: &CancellationSignal,
        shutdown: Option<&CancellationSignal>,
    ) -> Result<String> {
        let clock = &self.bootstrapper.clock;
        let mut next = started_at + BOOTSTRAP_LOCK_RENEW_INTERVAL;
        loop {
            let expiry = started_at + BOOTSTRAP_LOCK_EXPIRATION;
            let wait = next.min(expiry).saturating_duration_since(clock.now());
            sleep_or_cancel(clock, wait, Some(signal)).await;
            if clock.now() >= expiry {
                return Err(lock_error(
                    StatusCode::RequestTimeout,
                    "bootstrap lock expired",
                ));
            }
            if signal.is_cancelled() {
                return Ok(token);
            }
            let renewal = LockRenewal {
                expires_at: expiry,
                shutdown,
            };
            match self.replace_lock(&token, Some(renewal), Some(signal)).await {
                Ok((ReplaceOutcome::Replaced(renewed), start)) => {
                    token = validate_occ_token(renewed)?;
                    started_at = start;
                    next = start + BOOTSTRAP_LOCK_RENEW_INTERVAL;
                }
                Ok((ReplaceOutcome::NotFound, _)) => {
                    return Err(lock_error(
                        StatusCode::NotFound,
                        "bootstrap lock disappeared",
                    ))
                }
                Ok((ReplaceOutcome::ConcurrencyMismatch, _)) => {
                    return Err(lock_error(
                        StatusCode::PreconditionFailed,
                        "bootstrap lock changed",
                    ))
                }
                Err(err) if err.is_transient() && err.is_write_not_applied() => {
                    tracing::warn!(target: "azure_data_cosmos::change_feed", event = "cfp.failure",
                        phase = "bootstrap_lock_renew", is_transient = true, write_not_applied = true,
                        "bootstrap lock renewal not applied");
                    next = clock.now() + BOOTSTRAP_LOCK_RENEW_INTERVAL;
                }
                Err(err) => return Err(map_store_error("renew_lock", err)),
            }
        }
    }
}

fn plan_initial_lease_creation(
    partitions: &[PartitionKeyRange],
    leases: &mut [Lease],
    initialized: bool,
) -> Result<Vec<FeedRange>> {
    leases.sort_unstable_by(|a, b| {
        a.feed_range
            .min_inclusive()
            .cmp(b.feed_range.min_inclusive())
            .then_with(|| {
                b.feed_range
                    .max_exclusive()
                    .cmp(a.feed_range.max_exclusive())
            })
    });
    // Only re-verification can encounter retained parents alongside split children.
    let mut parents: Vec<&FeedRange> = Vec::new();
    let mut covered = &EffectivePartitionKey::MIN;
    for lease in leases.iter() {
        let range = &lease.feed_range;
        while parents
            .last()
            .is_some_and(|parent| parent.max_exclusive() <= range.min_inclusive())
        {
            parents.pop();
        }
        if let Some(&parent) = parents.last() {
            if !initialized || range == parent || !range.is_subset_of(parent) {
                return Err(bad_request("overlapping or duplicate lease ranges"));
            }
        } else if initialized {
            if range.min_inclusive() != covered {
                return Err(bad_request("lease coverage gap after initialization"));
            }
            covered = range.max_exclusive();
        }
        parents.push(range);
    }
    if initialized {
        if covered != &EffectivePartitionKey::MAX {
            return Err(bad_request("lease coverage gap after initialization"));
        }
        return Ok(Vec::new());
    }
    let missing = find_missing_leases(partitions, leases)?;
    if !missing.is_empty()
        && leases
            .iter()
            .any(|lease| lease.owner.is_some() || lease.checkpoint.is_some())
    {
        return Err(bad_request(
            "incomplete coverage with an owned or checkpointed lease",
        ));
    }
    Ok(missing)
}

/// Both inputs are ordered and disjoint. A retained parent may span several
/// partitions; after a merge, several adjacent leases can cover one partition.
fn find_missing_leases(
    partitions: &[PartitionKeyRange],
    leases: &[Lease],
) -> Result<Vec<FeedRange>> {
    let mut missing = Vec::new();
    let mut remaining = leases.iter().map(|lease| &lease.feed_range).peekable();
    for partition in partitions {
        let (min, max) = (&partition.min_inclusive, &partition.max_exclusive);
        while remaining.peek().is_some_and(|r| r.max_exclusive() <= min) {
            remaining.next();
        }
        let Some(&first) = remaining.peek().filter(|r| r.min_inclusive() < max) else {
            missing.push(FeedRange::try_from(partition)?);
            continue;
        };
        if first.min_inclusive() <= min && first.max_exclusive() >= max {
            continue;
        }
        let mut cursor = min;
        while cursor < max {
            let Some(range) = remaining.next() else {
                return Err(bad_request("incomplete lease coverage within a partition"));
            };
            if range.min_inclusive() != cursor || range.max_exclusive() > max {
                return Err(bad_request(
                    "existing leases only partially cover a partition",
                ));
            }
            cursor = range.max_exclusive();
        }
    }
    Ok(missing)
}

fn validate_occ_token(token: String) -> Result<String> {
    if token.trim().is_empty() {
        Err(invalid_record(
            "bootstrap lock write returned a blank OCC token",
        ))
    } else {
        Ok(token)
    }
}

fn lock_error(status: StatusCode, message: &'static str) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(status))
        .with_message(message)
        .build()
}

fn read_error(
    operation: &str,
    err: LeaseStoreError,
    cancellation: Option<&CancellationSignal>,
) -> CosmosError {
    if cancellation.is_some_and(CancellationSignal::is_cancelled) {
        cancelled_error("bootstrap read cancelled")
    } else {
        map_store_error(operation, err)
    }
}

fn write_error(
    operation: &str,
    err: LeaseStoreError,
    cancellation: Option<&CancellationSignal>,
) -> CosmosError {
    if err.is_write_not_applied()
        && err.is_transient()
        && cancellation.is_some_and(CancellationSignal::is_cancelled)
    {
        cancelled_error("bootstrap write cancelled before dispatch")
    } else {
        map_store_error(operation, err)
    }
}

/// Returns `true` strictly after `BOOTSTRAP_LOCK_EXPIRATION` (`> 60s`) has
/// elapsed monotonically since `first_seen`.
pub(crate) fn is_bootstrap_lock_expired(first_seen: Instant, now: Instant) -> bool {
    now.saturating_duration_since(first_seen) > BOOTSTRAP_LOCK_EXPIRATION
}

/// Returns the minimal sorted, disjoint sub-ranges of `target` not covered by
/// any range in `existing`.
pub(crate) fn find_uncovered_sub_ranges(
    target: &FeedRange,
    existing: &[FeedRange],
) -> Vec<FeedRange> {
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
    find_uncovered_sub_ranges(target, ranges).is_empty()
}

/// Returns `true` if the union of `ranges` completely tiles `["", "FF")` with zero gaps.
pub(crate) fn union_covers_full_keyspace(ranges: &[FeedRange]) -> bool {
    union_covers_range(&FeedRange::full(), ranges)
}

fn cancelled_error(message: &'static str) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::from_parts(
            StatusCode::RequestTimeout,
            Some(status_codes::substatus::CLIENT_OPERATION_TIMEOUT),
        ))
        .with_message(message)
        .with_source(io::Error::from(io::ErrorKind::Interrupted))
        .build()
}

fn is_cancelled_error(err: &CosmosError) -> bool {
    err.status().sub_status() == Some(status_codes::substatus::CLIENT_OPERATION_TIMEOUT)
        && err
            .source()
            .and_then(|e| e.downcast_ref::<io::Error>())
            .is_some_and(|e| e.kind() == io::ErrorKind::Interrupted)
}

fn combined_error(primary: CosmosError, operation: &str, secondary: CosmosError) -> CosmosError {
    CosmosError::builder()
        .with_status(primary.status())
        .with_message(format!("{primary}; {operation} also failed: {secondary}"))
        .with_source(primary)
        .build()
}

#[cfg(all(test, feature = "__internal_in_memory_emulator"))]
mod tests {
    use super::{plan_initial_lease_creation, BootstrapConfig, Bootstrapper, Lease};
    use super::{
        ChangeFeedLeaseStore, ChangeFeedProcessorMode, Clock, CreateOutcome, DeleteCondition,
        LeaseStoreError, LeaseStoreRecord, LeaseStoreRecordKey, OperationOptions, ReplaceOutcome,
        BOOTSTRAP_CREATE_CONCURRENCY, INFO_RECORD_ID, LOCK_RECORD_ID,
    };
    use crate::change_feed::processor::{
        lease_store_records::{parse_coordination_record, CoordinationRecord},
        test_support::{config, deferred, record, with_test_runtime, Action, Op, MODE},
    };
    use crate::in_memory_emulator::Epk;
    use crate::models::partition_key_range::PartitionKeyRange;
    use crate::{
        change_feed::processor::{
            ChangeFeedProcessorConfig, DriverProcessorRuntime, LeaseStoreContext,
            LeaseStoreListPage, ProcessorState,
        },
        in_memory_emulator::{
            ContainerConfig, InMemoryEmulatorHttpClient, VirtualAccountConfig, VirtualRegion,
        },
        models::AccountReference,
        options::DriverOptions,
    };
    use async_trait::async_trait;
    use futures::FutureExt;
    use std::{
        collections::HashMap,
        future::Future,
        panic::{resume_unwind, AssertUnwindSafe},
        pin::pin,
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::{
        sync::{mpsc, oneshot},
        time::timeout,
    };
    use url::Url;

    const WAIT: Duration = Duration::from_secs(10);
    const RENEWAL: Duration = Duration::from_secs(15);

    #[test]
    fn validate_precedes_the_first_marker_read() {
        with_test_runtime(async |runtime, store| {
            store.remove(".info");
            let source = runtime.emulator.store();
            source.split_partition_at_epk(
                "db",
                "orders",
                0,
                Epk::try_from("80").unwrap(),
                Duration::ZERO,
            );
            source.wait_for_split("db", "orders", 0).await;
            let worker = runtime.worker(config(deferred(300)));

            worker
                .start()
                .await
                .expect("bootstrap an empty store and claim both ranges");
            runtime.settle().await;

            let calls = runtime.trace.events();
            assert_eq!(
                (calls[0].op, calls[1].op, calls[1].id.as_str()),
                (Op::Validate, Op::Read, ".info")
            );
            let mut created: Vec<_> = calls
                .iter()
                .filter(|event| event.op == Op::Create && !event.id.starts_with('.'))
                .map(|event| event.id.as_str())
                .collect();
            created.sort_unstable();
            assert_eq!(
                created,
                ["-80", "80-FF"],
                "unexpected initial lease coverage"
            );
            for (id, min, max) in [("-80", "", "80"), ("80-FF", "80", "FF")] {
                let lease = store.body(id);
                assert_eq!(
                    lease["feed_range"],
                    serde_json::json!({"min": min, "max": max})
                );
                assert_eq!(lease["owner"], "worker-a", "unclaimed initial lease {id}");
                let heartbeat = lease["last_heartbeat_at"]
                    .as_str()
                    .expect("missing initial heartbeat");
                time::OffsetDateTime::parse(
                    heartbeat,
                    &time::format_description::well_known::Rfc3339,
                )
                .unwrap_or_else(|err| panic!("invalid initial heartbeat for {id}: {err}"));
                assert_eq!(
                    runtime.trace.times(Op::Replace, id),
                    [Duration::ZERO],
                    "expected only the claim for {id}"
                );
                assert!(
                    lease["continuation_token"].is_null(),
                    "unexpected initial checkpoint for {id}"
                );
            }
        });
    }

    #[test]
    fn first_start_rejects_an_invalid_store_before_reading_records() {
        with_test_runtime(async |runtime, store| {
            let worker = runtime.worker(config(deferred(300)));
            store.script(
                Op::Validate,
                "",
                Action::Fail(LeaseStoreError::permanent("billing validation failed")),
            );
            let error = worker.start().await.unwrap_err();
            assert!(
                error.to_string().contains("billing validation failed"),
                "{error}"
            );
            assert_eq!(worker.status().state, ProcessorState::Stopped);
            assert_eq!(
                runtime
                    .trace
                    .events()
                    .iter()
                    .map(|e| e.op)
                    .collect::<Vec<_>>(),
                [Op::Validate]
            );
        });
    }

    #[test]
    fn restart_revalidates_even_with_a_cached_identity() {
        with_test_runtime(async |runtime, store| {
            let worker = runtime.worker(config(deferred(300)));
            worker.start().await.unwrap();
            worker.stop().await.unwrap();
            runtime.trace.clear();
            store.script(
                Op::Validate,
                "",
                Action::Fail(LeaseStoreError::permanent("billing validation failed")),
            );
            let error = worker.start().await.unwrap_err();
            assert!(
                error.to_string().contains("billing validation failed"),
                "{error}"
            );
            assert_eq!(worker.status().state, ProcessorState::Stopped);
            assert_eq!(
                runtime
                    .trace
                    .events()
                    .iter()
                    .map(|e| e.op)
                    .collect::<Vec<_>>(),
                [Op::Validate]
            );
        });
    }

    #[test]
    fn lost_lock_response_prevents_initialization() {
        with_test_runtime(async |runtime, store| {
            store.remove(".info");
            store.script(Op::Commit, ".lock", Action::LoseResponse);
            let worker = runtime.worker(config(deferred(300)));
            worker.start().await.unwrap_err();
            assert_eq!(store.body(".lock")["worker_name"], "worker-a");
            let attempts: Vec<_> = runtime
                .trace
                .events()
                .into_iter()
                .filter(|e| matches!(e.op, Op::Create | Op::Delete | Op::Replace))
                .map(|e| (e.op, e.id))
                .collect();
            assert_eq!(attempts, [(Op::Create, ".lock".into())]);
        });
    }

    #[test]
    fn interrupted_initialization_creates_only_the_missing_lease() {
        with_test_runtime(async |runtime, store| {
            let source_store = runtime.emulator.store();
            for (id, bound) in [(0, "80"), (1, "40")] {
                source_store.split_partition_at_epk(
                    "db",
                    "orders",
                    id,
                    Epk::try_from(bound).unwrap(),
                    Duration::ZERO,
                );
                source_store.wait_for_split("db", "orders", id).await;
            }
            store.remove(".info");
            for id in ["-40", "80-FF"] {
                store.seed(record(id, "e0", None, None));
            }
            let bootstrap = Bootstrapper::new(
                store.clone(),
                runtime.driver.clone(),
                runtime.trace.clock.clone(),
            );
            let settings = BootstrapConfig {
                workload_name: "billing".into(),
                worker_name: "worker-a".into(),
                feed_mode: MODE,
                container: runtime.orders.clone(),
                lease_verification_enabled_on_restart: false,
            };
            bootstrap.bootstrap(&settings, None).await.unwrap();
            let attempts: Vec<_> = runtime
                .trace
                .events()
                .into_iter()
                .filter(|e| {
                    !e.id.starts_with('.') && matches!(e.op, Op::Create | Op::Replace | Op::Delete)
                })
                .collect();
            assert_eq!(attempts.len(), 1, "{attempts:?}");
            assert_eq!(
                (attempts[0].op, attempts[0].id.as_str()),
                (Op::Create, "40-80")
            );
            for (id, min, max) in [
                ("-40", "", "40"),
                ("40-80", "40", "80"),
                ("80-FF", "80", "FF"),
            ] {
                assert_eq!(
                    store.body(id)["feed_range"],
                    serde_json::json!({"min":min,"max":max})
                );
            }
        });
    }

    #[test]
    fn incomplete_initial_coverage_with_durable_progress_is_rejected() {
        let partitions = [("", "40"), ("40", "80"), ("80", "FF")].map(|(min, max)| {
            PartitionKeyRange::new(
                format!("{min}-{max}"),
                min.try_into().unwrap(),
                max.try_into().unwrap(),
            )
        });
        let mut leases: [Lease; 2] = [("-40", Some("C100")), ("80-FF", None)].map(|(id, token)| {
            let CoordinationRecord::Lease(lease) =
                parse_coordination_record(&record(id, "e0", None, token), MODE).unwrap()
            else {
                unreachable!()
            };
            lease
        });
        assert!(plan_initial_lease_creation(&partitions, &mut leases, false).is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initialization_waits_for_renewal_and_deletes_the_renewed_lock() {
        with_worker(1, async |runtime, clock, writes| {
            // Setup
            let mut startup = pin!(runtime.start());
            let lease = writes.next(&mut startup).await;
            lease.commit_and_confirm("lease").await;
            let info = writes.next(&mut startup).await;
            clock.advance(RENEWAL);
            let renewal = writes.next(&mut startup).await;
            renewal.commit("e2");

            // Action: publish the marker before returning the committed renewal's token.
            info.commit_and_confirm("marker").await;
            let waiting = renewal.still_waiting().await;
            let received = renewal.respond(Ok("e2")).await;
            let result = startup.await;

            // Verify
            eprintln!("waiting={waiting}, e2 received={received}, start={result:?}");
            assert!(
                waiting && received,
                "Bootstrap dropped the pending renewal: {result:?}"
            );
            result.expect("a confirmed renewal must allow startup");
            assert_eq!(writes.deletes(), ["e2"]);
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unknown_renewal_after_marker_fails_start_without_retry_or_delete() {
        with_worker(1, async |runtime, clock, writes| {
            // Setup
            let mut startup = pin!(runtime.start());
            let lease = writes.next(&mut startup).await;
            lease.commit_and_confirm("lease").await;
            let info = writes.next(&mut startup).await;
            clock.advance(RENEWAL);
            let renewal = writes.next(&mut startup).await;
            renewal.commit("e2");

            // Action
            info.commit_and_confirm("marker").await;
            let waiting = renewal.still_waiting().await;
            let unknown = "injected unknown renewal outcome";
            let received = renewal
                .respond(Err(LeaseStoreError::transient(unknown)))
                .await;
            let result = startup.await;

            // Verify: cancellation before the response is not the injected failure.
            eprintln!("waiting={waiting}, unknown received={received}, start={result:?}");
            let error = result.expect_err("an unknown renewal must fail startup");
            assert_eq!(writes.renewals(), 1);
            assert!(writes.deletes().is_empty());
            assert!(
                received && error.to_string().contains(unknown),
                "Bootstrap did not observe the injected unknown renewal: {error}"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initialization_during_backoff_releases_the_last_confirmed_lock() {
        with_worker(1, async |runtime, clock, writes| {
            // Setup
            let mut startup = pin!(runtime.start());
            let lease = writes.next(&mut startup).await;
            lease.commit_and_confirm("lease").await;
            let info = writes.next(&mut startup).await;
            clock.advance(RENEWAL);
            let renewal = writes.next(&mut startup).await;

            // Action: keep the clock at 15s while the first retry is scheduled.
            let rejection = LeaseStoreError::transient("renewal rejected").with_write_not_applied();
            assert!(renewal.respond(Err(rejection)).await);
            info.commit_and_confirm("marker").await;
            clock.advance(Duration::from_millis(100));

            // Verify
            startup
                .await
                .expect("a rejected renewal did not change the lock");
            assert_eq!(writes.renewals(), 1);
            assert_eq!(writes.deletes(), ["e1"]);
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_lease_create_stops_new_creates_retries_and_marker_publication() {
        // Setup: fill the create window and leave one range not yet admitted.
        with_worker(
            BOOTSTRAP_CREATE_CONCURRENCY as u32 + 1,
            async |runtime, clock, writes| {
                let mut startup = pin!(runtime.start());
                let mut issued = Vec::new();
                for _ in 0..BOOTSTRAP_CREATE_CONCURRENCY {
                    issued.push(writes.next(&mut startup).await);
                }
                let rejected = issued.pop().unwrap();
                let failed = issued.pop().unwrap();
                assert!(
                    rejected
                        .respond(Err(
                            LeaseStoreError::transient("back off").with_write_not_applied()
                        ))
                        .await
                );

                // Action: fail a different create during backoff. The remaining
                // writes can commit independently of response delivery.
                let original = "injected permanent create failure";
                assert!(
                    failed
                        .respond(Err(
                            LeaseStoreError::permanent(original).with_write_not_applied()
                        ))
                        .await
                );
                clock.advance(Duration::from_millis(100));
                let mut responses_received = 0;
                for write in &issued {
                    write.commit("created");
                    if write.respond(Ok("created")).await {
                        responses_received += 1;
                    }
                }
                let result = startup.await;

                // Verify
                eprintln!(
                    "late commits={}, responses received={responses_received}, start={result:?}",
                    issued.len()
                );
                let error = result.expect_err("the permanent create failure must fail startup");
                assert!(error.to_string().contains(original), "{error}");
                assert_eq!(
                    writes.lease_creates(),
                    BOOTSTRAP_CREATE_CONCURRENCY,
                    "new create or retry"
                );
                assert!(
                    !writes.marker_dispatched(),
                    "attempted to publish .info despite a failed create"
                );
            },
        )
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stop_during_renewal_confirms_local_termination_without_deleting_lock() {
        with_worker(1, async |runtime, clock, writes| {
            // Setup: hold initialization and the renewal response independently.
            let mut startup = pin!(runtime.start());
            let _lease = writes.next(&mut startup).await;
            clock.advance(RENEWAL);
            let renewal = writes.next(&mut startup).await;
            renewal.commit("e2");

            // Action
            runtime
                .stop()
                .await
                .expect("stop must not wait for the renewal response");
            let result = startup.await;

            // Verify
            eprintln!("stop returned with renewal response withheld, start={result:?}");
            assert_eq!(runtime.status().state, ProcessorState::Stopped);
            assert!(result.is_err(), "startup succeeded after stop");
            assert!(writes.deletes().is_empty());
        })
        .await;
    }

    async fn with_worker(
        partitions: u32,
        exercise: impl AsyncFnOnce(&DriverProcessorRuntime, &Clock, &mut Writes),
    ) {
        let clock = Clock::new_test();
        let (tx, rx) = mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore {
            tx,
            log: Default::default(),
            records: Default::default(),
        });
        let runtime = timeout(WAIT, worker(partitions, store.clone(), clock.clone()))
            .await
            .expect("in-memory driver setup timed out");
        let mut writes = Writes { store, rx };
        let result = timeout(
            WAIT,
            AssertUnwindSafe(exercise(&runtime, &clock, &mut writes)).catch_unwind(),
        )
        .await;
        eprintln!("dispatch log: {:?}", writes.store.log.lock().unwrap());
        // Dropping the exercise and receiver opens all held and queued response gates.
        drop(writes);
        let cleanup = timeout(WAIT, runtime.stop()).await;
        eprintln!("cleanup: {cleanup:?}");
        if let Err(payload) = result.expect("timed out waiting for a bootstrap transition") {
            resume_unwind(payload);
        }
        cleanup.expect("cleanup timed out").expect("cleanup failed");
    }

    async fn worker(
        partitions: u32,
        store: Arc<RecordingStore>,
        clock: Clock,
    ) -> DriverProcessorRuntime {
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
                .with_partition_count(partitions)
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
        DriverProcessorRuntime::new(
            ChangeFeedProcessorConfig::new(
                "billing",
                "worker-a",
                ChangeFeedProcessorMode::LatestVersion,
            ),
            orders,
            store,
            driver.clone(),
            driver,
            clock,
        )
        .unwrap()
    }

    #[derive(Debug)]
    enum Dispatch {
        Create(String),
        Renew,
        Delete(String),
    }

    struct Writes {
        store: Arc<RecordingStore>,
        rx: mpsc::UnboundedReceiver<PendingWrite>,
    }

    impl Writes {
        async fn next(
            &mut self,
            startup: &mut (impl Future<Output = crate::error::Result<()>> + Unpin),
        ) -> PendingWrite {
            tokio::select! {
                result = startup => panic!("startup ended before the expected write: {result:?}"),
                write = self.rx.recv() => write.expect("store closed before dispatch"),
            }
        }

        fn deletes(&self) -> Vec<String> {
            self.store
                .log
                .lock()
                .unwrap()
                .iter()
                .filter_map(|event| match event {
                    Dispatch::Delete(token) => Some(token.clone()),
                    _ => None,
                })
                .collect()
        }

        fn renewals(&self) -> usize {
            self.store
                .log
                .lock()
                .unwrap()
                .iter()
                .filter(|event| matches!(event, Dispatch::Renew))
                .count()
        }

        fn lease_creates(&self) -> usize {
            self.store
                .log
                .lock()
                .unwrap()
                .iter()
                .filter(|event| matches!(event, Dispatch::Create(id) if !id.starts_with('.')))
                .count()
        }

        fn marker_dispatched(&self) -> bool {
            self.store
                .log
                .lock()
                .unwrap()
                .iter()
                .any(|event| matches!(event, Dispatch::Create(id) if id == INFO_RECORD_ID))
        }
    }

    type Response = Result<&'static str, LeaseStoreError>;

    enum Command {
        Poll(oneshot::Sender<()>),
        Respond(Response, oneshot::Sender<()>),
    }

    struct PendingWrite {
        id: String,
        payload: Vec<u8>,
        records: Arc<Mutex<HashMap<String, LeaseStoreRecord>>>,
        commands: mpsc::UnboundedSender<Command>,
    }

    impl PendingWrite {
        fn commit(&self, token: &str) {
            eprintln!("commit {} {token}", self.id);
            self.records.lock().unwrap().insert(
                self.id.clone(),
                LeaseStoreRecord::new(&self.id, token, self.payload.clone()),
            );
        }

        async fn commit_and_confirm(self, token: &'static str) {
            self.commit(token);
            assert!(
                self.respond(Ok(token)).await,
                "response dropped for {}",
                self.id
            );
        }

        // Wake the provider without completing the request. On the current-thread
        // executor the caller then observes whether cancellation dropped the wait.
        async fn still_waiting(&self) -> bool {
            let (tx, rx) = oneshot::channel();
            self.commands.send(Command::Poll(tx)).is_ok()
                && rx.await.is_ok()
                && !self.commands.is_closed()
        }

        async fn respond(&self, result: Response) -> bool {
            let (tx, rx) = oneshot::channel();
            let received =
                self.commands.send(Command::Respond(result, tx)).is_ok() && rx.await.is_ok();
            eprintln!("response {} received={received}", self.id);
            received
        }
    }

    struct RecordingStore {
        tx: mpsc::UnboundedSender<PendingWrite>,
        log: Mutex<Vec<Dispatch>>,
        records: Arc<Mutex<HashMap<String, LeaseStoreRecord>>>,
    }

    impl RecordingStore {
        async fn dispatch(&self, id: &str, payload: &[u8]) -> Response {
            eprintln!("dispatch {id}");
            let (commands, mut rx) = mpsc::unbounded_channel();
            self.tx
                .send(PendingWrite {
                    id: id.into(),
                    payload: payload.to_vec(),
                    records: self.records.clone(),
                    commands,
                })
                .map_err(|_| LeaseStoreError::permanent("test ended"))?;
            while let Some(command) = rx.recv().await {
                match command {
                    Command::Poll(tx) => {
                        let _ = tx.send(());
                    }
                    Command::Respond(result, tx) => {
                        let _ = tx.send(());
                        return result;
                    }
                }
            }
            Err(LeaseStoreError::permanent("response gate closed"))
        }
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for RecordingStore {
        async fn read(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
        ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
            Ok(self.records.lock().unwrap().get(key.id).cloned())
        }

        async fn list(
            &self,
            ctx: &LeaseStoreContext,
            _: &str,
            _: Option<&str>,
            _: Option<u32>,
        ) -> Result<LeaseStoreListPage, LeaseStoreError> {
            // Hold post-bootstrap discovery until teardown; don't start processing leases.
            if self.records.lock().unwrap().contains_key(INFO_RECORD_ID) {
                ctx.cancelled().await;
            }
            Ok(LeaseStoreListPage::default())
        }

        async fn create(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
            payload: &[u8],
        ) -> Result<CreateOutcome, LeaseStoreError> {
            self.log
                .lock()
                .unwrap()
                .push(Dispatch::Create(key.id.into()));
            if key.id == LOCK_RECORD_ID {
                eprintln!("dispatch, commit and confirm .lock e1");
                self.records
                    .lock()
                    .unwrap()
                    .insert(key.id.into(), LeaseStoreRecord::new(key.id, "e1", payload));
                return Ok(CreateOutcome::Created("e1".into()));
            }
            self.dispatch(key.id, payload)
                .await
                .map(|token| CreateOutcome::Created(token.into()))
        }

        async fn replace(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
            token: &str,
            payload: &[u8],
        ) -> Result<ReplaceOutcome, LeaseStoreError> {
            self.log.lock().unwrap().push(Dispatch::Renew);
            if self
                .records
                .lock()
                .unwrap()
                .get(key.id)
                .is_none_or(|record| record.concurrency_token != token)
            {
                return Ok(ReplaceOutcome::ConcurrencyMismatch);
            }
            self.dispatch(key.id, payload)
                .await
                .map(|token| ReplaceOutcome::Replaced(token.into()))
        }

        async fn delete(
            &self,
            _: &LeaseStoreContext,
            key: LeaseStoreRecordKey<'_>,
            condition: DeleteCondition<'_>,
        ) -> Result<(), LeaseStoreError> {
            let token = match condition {
                DeleteCondition::IfMatch(token) => token,
                DeleteCondition::Unconditional => "unconditional",
            };
            self.log
                .lock()
                .unwrap()
                .push(Dispatch::Delete(token.into()));
            eprintln!("delete {} with {token}", key.id);
            let mut records = self.records.lock().unwrap();
            if records
                .get(key.id)
                .is_some_and(|record| record.concurrency_token == token)
            {
                records.remove(key.id);
                Ok(())
            } else {
                Err(LeaseStoreError::permanent("stale lock token").with_write_not_applied())
            }
        }
    }
}
