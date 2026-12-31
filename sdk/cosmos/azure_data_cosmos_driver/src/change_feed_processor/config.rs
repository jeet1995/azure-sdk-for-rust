// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Runtime configuration, non-blocking status snapshots, and structured `cfp.*` logs.
//!
//! Implements Spec 0034: Change feed processor.
//!

use crate::{
    change_feed::processor::{
        lease_store::LeaseStoreError,
        lease_store_records::{
            bad_request, validate_worker_name, validate_workload_name, ChangeFeedProcessorMode,
        },
    },
    clock::Clock,
    error::CosmosError,
    models::{ChangeFeedStartFrom, MaxItemCountHint},
};
use azure_core::fmt::SafeDebug;
use std::{
    collections::HashMap,
    error::Error as StdError,
    num::NonZeroU32,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Default Deferred checkpoint flush interval (`300s`).
pub const DEFAULT_DEFERRED_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(300);

/// Default `max_item_count` hint (`100`).
pub const DEFAULT_MAX_ITEM_COUNT: u32 = 100;

/// Default delay between empty (`304`) feed polls (`5s`).
pub const DEFAULT_FEED_POLL_DELAY: Duration = Duration::from_secs(5);

/// Default lease heartbeat renewal interval (`10s`).
pub const DEFAULT_LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(10);

/// Minimum allowed lease heartbeat renewal interval (`1s`).
pub const MIN_LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(1);

/// Default lease expiration interval (`90s`).
pub const DEFAULT_LEASE_EXPIRATION_INTERVAL: Duration = Duration::from_secs(90);

/// Default number of shared polling permits (`K = 8`).
pub const DEFAULT_POLLER_COUNT: usize = 8;

/// Controls when accepted change feed progress flushes to the lease store.
#[derive(SafeDebug, Clone, Copy, PartialEq, Eq)]
#[safe(true)]
#[non_exhaustive]
pub enum ChangeFeedCheckpointPolicy {
    /// Writes `continuation_token` and `processed_at` on every accepted batch.
    Eager,
    /// Saves the first position immediately, then batches progress until the
    /// interval elapses. Stopping discards pending progress.
    Deferred {
        /// Maximum monotonic interval between persisted checkpoints while
        /// batches are actively acknowledged.
        max_interval: Duration,
    },
}

impl Default for ChangeFeedCheckpointPolicy {
    fn default() -> Self {
        Self::Deferred {
            max_interval: DEFAULT_DEFERRED_CHECKPOINT_INTERVAL,
        }
    }
}

/// Identifies the lease-store backend in diagnostic snapshots and startup logs.
#[derive(SafeDebug, Clone, Copy, PartialEq, Eq)]
#[safe(true)]
#[non_exhaustive]
pub enum LeaseStoreKind {
    /// Built-in Cosmos DB lease store (`CosmosDbLeaseStore`).
    CosmosDb,
    /// Caller-supplied custom `ChangeFeedLeaseStore` implementation.
    Custom,
}

impl LeaseStoreKind {
    /// Returns a compact static label for logs and status summaries.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CosmosDb => "cosmos_db",
            Self::Custom => "custom",
        }
    }
}

/// Validated runtime configuration for the driver's Change Feed Processor.
#[derive(SafeDebug, Clone)]
#[non_exhaustive]
pub struct ChangeFeedProcessorConfig {
    /// Logical workload identifier shared by workers processing the same stream.
    pub workload_name: String,
    /// Unique identifier for this worker process or pod.
    pub worker_name: String,
    /// Change feed delivery mode (`LatestVersion` or `AllVersionsAndDeletes`).
    pub feed_mode: ChangeFeedProcessorMode,
    /// Initial start position used only when a lease has no saved continuation.
    pub start_from: ChangeFeedStartFrom,
    /// Checkpointing cadence policy.
    pub checkpoint_policy: ChangeFeedCheckpointPolicy,
    /// Page-size hint sent via `x-ms-max-item-count`.
    pub max_item_count: MaxItemCountHint,
    /// Monotonic wait between empty (`304`) polls of a lease.
    pub feed_poll_delay: Duration,
    /// Delay after each lease discovery scan. Defaults to 10 seconds.
    pub lease_acquire_interval: Duration,
    /// Monotonic interval between lease heartbeat renewals (`>= 1s`).
    pub lease_renew_interval: Duration,
    /// Lease expiration interval (`>= 2 * lease_renew_interval`).
    pub lease_expiration_interval: Duration,
    /// Whether restart re-verifies full keyspace coverage even if `.info` exists.
    pub lease_verification_enabled_on_restart: bool,
    /// Maximum concurrent reads and unresolved batches combined (`K >= 1`).
    pub poller_count: usize,
    /// Lease store kind surfaced in status snapshots and startup logs.
    pub lease_store_kind: LeaseStoreKind,
}

impl ChangeFeedProcessorConfig {
    /// Creates a configuration with default settings for the required fields.
    pub fn new(
        workload_name: impl Into<String>,
        worker_name: impl Into<String>,
        feed_mode: ChangeFeedProcessorMode,
    ) -> Self {
        Self {
            workload_name: workload_name.into(),
            worker_name: worker_name.into(),
            feed_mode,
            start_from: ChangeFeedStartFrom::Now,
            checkpoint_policy: ChangeFeedCheckpointPolicy::default(),
            max_item_count: MaxItemCountHint::Limit(
                NonZeroU32::new(DEFAULT_MAX_ITEM_COUNT)
                    .expect("default max item count is non-zero"),
            ),
            feed_poll_delay: DEFAULT_FEED_POLL_DELAY,
            lease_acquire_interval: Duration::from_secs(10),
            lease_renew_interval: DEFAULT_LEASE_RENEW_INTERVAL,
            lease_expiration_interval: DEFAULT_LEASE_EXPIRATION_INTERVAL,
            lease_verification_enabled_on_restart: false,
            poller_count: DEFAULT_POLLER_COUNT,
            lease_store_kind: LeaseStoreKind::CosmosDb,
        }
    }

    /// Sets the initial start position used when a lease has no saved continuation.
    pub fn with_start_from(mut self, start_from: ChangeFeedStartFrom) -> Self {
        self.start_from = start_from;
        self
    }

    /// Sets the checkpointing cadence policy.
    pub fn with_checkpoint_policy(mut self, checkpoint_policy: ChangeFeedCheckpointPolicy) -> Self {
        self.checkpoint_policy = checkpoint_policy;
        self
    }

    /// Sets the page-size hint sent via `x-ms-max-item-count`.
    pub fn with_max_item_count(mut self, max_item_count: MaxItemCountHint) -> Self {
        self.max_item_count = max_item_count;
        self
    }

    /// Sets the monotonic delay between empty (`304`) polls of a lease.
    pub fn with_feed_poll_delay(mut self, feed_poll_delay: Duration) -> Self {
        self.feed_poll_delay = feed_poll_delay;
        self
    }

    /// Sets the delay from the end of a discovery scan to the next scheduled scan.
    ///
    /// The default is 10 seconds. The minimum is 1 second.
    pub fn with_lease_acquire_interval(mut self, interval: Duration) -> Self {
        self.lease_acquire_interval = interval;
        self
    }

    /// Sets the monotonic lease heartbeat renewal interval (`>= 1s`).
    pub fn with_lease_renew_interval(mut self, lease_renew_interval: Duration) -> Self {
        self.lease_renew_interval = lease_renew_interval;
        self
    }

    /// Sets the lease expiration interval (`>= 2 * lease_renew_interval`).
    pub fn with_lease_expiration_interval(mut self, lease_expiration_interval: Duration) -> Self {
        self.lease_expiration_interval = lease_expiration_interval;
        self
    }

    /// Sets whether restart re-verifies full keyspace coverage even if `.info` exists.
    pub fn with_lease_verification_enabled_on_restart(mut self, enabled: bool) -> Self {
        self.lease_verification_enabled_on_restart = enabled;
        self
    }

    /// Sets the maximum number of concurrent reads and unresolved batches combined.
    pub fn with_poller_count(mut self, poller_count: usize) -> Self {
        self.poller_count = poller_count;
        self
    }

    /// Sets the lease store kind surfaced in status snapshots and startup logs.
    pub fn with_lease_store_kind(mut self, lease_store_kind: LeaseStoreKind) -> Self {
        self.lease_store_kind = lease_store_kind;
        self
    }

    /// Validates all configuration invariants locally without performing I/O.
    ///
    /// # Errors
    ///
    /// Returns `400 BadRequest` when any name, start position, interval,
    /// or poller count is invalid.
    pub fn validate(&self) -> crate::error::Result<()> {
        validate_workload_name(&self.workload_name)?;
        validate_worker_name(&self.worker_name)?;

        if self.feed_mode == ChangeFeedProcessorMode::AllVersionsAndDeletes
            && !matches!(self.start_from, ChangeFeedStartFrom::Now)
        {
            return Err(bad_request(
                "AllVersionsAndDeletes change feed mode only supports starting from Now",
            ));
        }

        if let ChangeFeedCheckpointPolicy::Deferred { max_interval } = self.checkpoint_policy {
            if max_interval.is_zero() {
                return Err(bad_request(
                    "Deferred checkpoint max_interval must be greater than zero",
                ));
            }
            validate_monotonic_duration("checkpoint_policy.max_interval", max_interval)?;
        }

        validate_monotonic_duration("feed_poll_delay", self.feed_poll_delay)?;
        validate_monotonic_duration("lease_acquire_interval", self.lease_acquire_interval)?;
        if self.lease_acquire_interval < Duration::from_secs(1) {
            return Err(bad_request("lease_acquire_interval must be at least 1s"));
        }
        validate_monotonic_duration("lease_renew_interval", self.lease_renew_interval)?;
        validate_monotonic_duration("lease_expiration_interval", self.lease_expiration_interval)?;

        if self.lease_renew_interval < MIN_LEASE_RENEW_INTERVAL {
            return Err(bad_request(format!(
                "lease_renew_interval ({:?}) must be at least {:?}",
                self.lease_renew_interval, MIN_LEASE_RENEW_INTERVAL
            )));
        }

        let min_expiration = self
            .lease_renew_interval
            .checked_mul(2)
            .ok_or_else(|| bad_request("lease_renew_interval * 2 overflows Duration"))?;
        if self.lease_expiration_interval < min_expiration {
            return Err(bad_request(format!(
                "lease_expiration_interval ({:?}) must be at least 2 * lease_renew_interval ({:?})",
                self.lease_expiration_interval, min_expiration
            )));
        }

        if self.poller_count == 0 {
            return Err(bad_request("poller_count must be at least 1"));
        }

        Ok(())
    }

    /// Produces a compact config summary for `status()` snapshots.
    pub fn summary(&self) -> ProcessorConfigSummary {
        ProcessorConfigSummary {
            feed_mode: self.feed_mode,
            checkpoint_policy: self.checkpoint_policy,
            lease_acquire_interval: self.lease_acquire_interval,
            lease_renew_interval: self.lease_renew_interval,
            lease_expiration_interval: self.lease_expiration_interval,
            feed_poll_delay: self.feed_poll_delay,
            max_item_count: self.max_item_count,
            lease_store_kind: self.lease_store_kind,
        }
    }
}

fn validate_monotonic_duration(field: &str, value: Duration) -> crate::error::Result<()> {
    if Instant::now().checked_add(value).is_none() {
        return Err(bad_request(format!(
            "{field} ({value:?}) is not representable on the monotonic clock"
        )));
    }
    Ok(())
}

/// Lifecycle state of a Change Feed Processor instance.
#[derive(SafeDebug, Clone, Copy, PartialEq, Eq)]
#[safe(true)]
#[non_exhaustive]
pub enum ProcessorState {
    /// Processor is stopped and holds no active leases or background tasks.
    Stopped,
    /// Processor is bootstrapping and launching background tasks.
    Starting,
    /// Processor is actively acquiring, renewing, and polling leases.
    Running,
    /// Processor is releasing eligible leases and joining tasks.
    Stopping,
}

/// Current execution phase of a single owned lease.
#[derive(SafeDebug, Clone, Copy, PartialEq, Eq)]
#[safe(true)]
#[non_exhaustive]
pub enum LeaseActivity {
    /// Waiting between source polls.
    Idle,
    /// Executing a source container change feed read.
    PollingSource,
    /// Buffered awaiting callback dispatch.
    BufferedForHost,
    /// Host is deserializing and executing the user callback.
    WaitingOnHostCallback,
    /// Persisting a checkpoint update to the lease store.
    Checkpointing,
    /// Executing partition split or merge recovery.
    RecoveringSplit,
    /// Executing owner-only release.
    Releasing,
}

/// Compact configuration summary exposed via [`ProcessorStatusSnapshot`].
#[derive(SafeDebug, Clone, Copy, PartialEq, Eq)]
#[safe(true)]
#[non_exhaustive]
pub struct ProcessorConfigSummary {
    /// Change feed delivery mode.
    pub feed_mode: ChangeFeedProcessorMode,
    /// Active checkpoint policy.
    pub checkpoint_policy: ChangeFeedCheckpointPolicy,
    /// Delay between a completed lease scan and the next scheduled scan.
    pub lease_acquire_interval: Duration,
    /// Lease heartbeat renewal interval.
    pub lease_renew_interval: Duration,
    /// Lease expiration interval.
    pub lease_expiration_interval: Duration,
    /// Monotonic delay between empty source polls.
    pub feed_poll_delay: Duration,
    /// Page-size hint sent on source reads.
    pub max_item_count: MaxItemCountHint,
    /// Lease store backend kind.
    pub lease_store_kind: LeaseStoreKind,
}

/// Bounded in-memory failure summary retained per lease.
#[derive(SafeDebug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeaseFailureSummary {
    /// Processing phase where the error occurred (e.g., `"heartbeat"`, `"checkpoint"`).
    pub phase: &'static str,
    /// Optional HTTP status code associated with the error.
    pub status_code: Option<u16>,
    /// Optional Cosmos sub-status code associated with the error.
    pub sub_status: Option<u32>,
    /// Optional Cosmos `x-ms-activity-id` for service-side log correlation.
    pub activity_id: Option<String>,
    /// Whether the failure is classified as transient.
    pub is_transient: bool,
    /// Bounded compact error message.
    pub message: String,
    /// Monotonic elapsed duration since the failure occurred.
    pub occurred_ago: Duration,
}

const MAX_FAILURE_MESSAGE_BYTES: usize = 512;

#[derive(Debug, Clone)]
struct StoredFailureSummary {
    phase: &'static str,
    status_code: Option<u16>,
    sub_status: Option<u32>,
    activity_id: Option<String>,
    is_transient: bool,
    message: String,
    occurred_at: Instant,
}

impl StoredFailureSummary {
    fn from_cosmos_error(phase: &'static str, error: &CosmosError, now: Instant) -> Self {
        let status = error.status();
        let activity_id = error.diagnostics().map(|d| d.activity_id().to_string());
        Self {
            phase,
            status_code: Some(u16::from(status.status_code())),
            sub_status: status.sub_status().map(|s| u32::from(s.value())),
            activity_id,
            is_transient: status.is_transient(),
            message: truncate_utf8(&format_error_chain(error), MAX_FAILURE_MESSAGE_BYTES),
            occurred_at: now,
        }
    }

    fn from_store_error(phase: &'static str, error: &LeaseStoreError, now: Instant) -> Self {
        let (status_code, sub_status, activity_id) = find_cosmos_error_in_chain(error)
            .map(|ce| {
                (
                    Some(u16::from(ce.status().status_code())),
                    ce.status().sub_status().map(|s| u32::from(s.value())),
                    ce.diagnostics().map(|d| d.activity_id().to_string()),
                )
            })
            .unwrap_or((None, None, None));

        Self {
            phase,
            status_code,
            sub_status,
            activity_id,
            is_transient: error.is_transient(),
            message: truncate_utf8(&format_error_chain(error), MAX_FAILURE_MESSAGE_BYTES),
            occurred_at: now,
        }
    }

    fn to_snapshot(&self, now: Instant) -> LeaseFailureSummary {
        LeaseFailureSummary {
            phase: self.phase,
            status_code: self.status_code,
            sub_status: self.sub_status,
            activity_id: self.activity_id.clone(),
            is_transient: self.is_transient,
            message: self.message.clone(),
            occurred_ago: now.saturating_duration_since(self.occurred_at),
        }
    }
}

/// Per-lease health snapshot returned inside [`ProcessorStatusSnapshot`].
#[derive(SafeDebug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeaseStatusSnapshot {
    /// Canonical lease ID (`<min>-<max>`).
    pub lease_token: String,
    /// Current phase of the lease.
    pub activity: LeaseActivity,
    /// Monotonic time spent in the current `activity`.
    pub activity_duration: Duration,
    /// Monotonic time since the last completed source poll.
    pub time_since_last_poll: Option<Duration>,
    /// Monotonic time since the last confirmed heartbeat renewal or piggyback.
    pub time_since_last_heartbeat: Option<Duration>,
    /// Monotonic time since the last confirmed checkpoint persistence.
    pub time_since_last_checkpoint: Option<Duration>,
    /// Whether unsaved Deferred progress is waiting to flush.
    pub has_dirty_deferred: bool,
    /// Count of consecutive errors on this lease (resets on successful progress/renewal).
    pub consecutive_errors: u64,
    /// Bounded summary of the most recent error on this lease.
    pub last_error: Option<LeaseFailureSummary>,
}

/// Non-blocking, zero-I/O worker health snapshot.
#[derive(SafeDebug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProcessorStatusSnapshot {
    /// Configured workload name.
    pub workload_name: String,
    /// Configured worker name.
    pub worker_name: String,
    /// Resolved monitored container RID, once bootstrapped.
    pub container_rid: Option<String>,
    /// Current lifecycle state.
    pub state: ProcessorState,
    /// Effective configuration summary.
    pub config: ProcessorConfigSummary,
    /// Number of leases currently owned by this worker.
    pub owned_lease_count: usize,
    /// Total number of leases observed in the most recent scan.
    pub total_leases_seen: usize,
    /// Number of non-empty pages currently buffered awaiting callback dispatch.
    pub buffered_batches: usize,
    /// Number of pending alerts discarded because this run's queue was full.
    pub dropped_alerts: u64,
    /// Per-lease diagnostic snapshots sorted by `lease_token`.
    pub leases: Vec<LeaseStatusSnapshot>,
}

#[derive(Debug, Clone)]
struct LeaseStatusEntry {
    activity: LeaseActivity,
    activity_since: Instant,
    last_poll: Option<Instant>,
    last_heartbeat: Option<Instant>,
    last_checkpoint: Option<Instant>,
    has_dirty_deferred: bool,
    consecutive_errors: u64,
    last_error: Option<StoredFailureSummary>,
}

#[derive(Debug)]
struct StatusRegistryInner {
    workload_name: String,
    worker_name: String,
    container_rid: Option<String>,
    state: ProcessorState,
    config: ProcessorConfigSummary,
    total_leases_seen: usize,
    buffered_batches: usize,
    dropped_alerts: u64,
    leases: HashMap<String, LeaseStatusEntry>,
}

/// Nanosecond short-lock status store backing non-blocking `status()` calls.
///
/// Never held across `.await` points so health checks remain responsive even if
/// the lease store or user callback is wedged.
#[derive(Clone, Debug)]
pub(crate) struct StatusRegistry {
    clock: Clock,
    inner: Arc<Mutex<StatusRegistryInner>>,
}

impl StatusRegistry {
    /// Creates a new registry initialized to [`ProcessorState::Stopped`].
    pub(crate) fn new(config: &ChangeFeedProcessorConfig, clock: Clock) -> Self {
        Self {
            clock,
            inner: Arc::new(Mutex::new(StatusRegistryInner {
                workload_name: config.workload_name.clone(),
                worker_name: config.worker_name.clone(),
                container_rid: None,
                state: ProcessorState::Stopped,
                config: config.summary(),
                total_leases_seen: 0,
                buffered_batches: 0,
                dropped_alerts: 0,
                leases: HashMap::new(),
            })),
        }
    }

    /// Captures a point-in-time snapshot without performing I/O or awaiting actors.
    pub(crate) fn snapshot(&self) -> ProcessorStatusSnapshot {
        let now = self.clock.now();
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut leases: Vec<LeaseStatusSnapshot> = guard
            .leases
            .iter()
            .map(|(lease_token, entry)| LeaseStatusSnapshot {
                lease_token: lease_token.clone(),
                activity: entry.activity,
                activity_duration: now.saturating_duration_since(entry.activity_since),
                time_since_last_poll: entry.last_poll.map(|t| now.saturating_duration_since(t)),
                time_since_last_heartbeat: entry
                    .last_heartbeat
                    .map(|t| now.saturating_duration_since(t)),
                time_since_last_checkpoint: entry
                    .last_checkpoint
                    .map(|t| now.saturating_duration_since(t)),
                has_dirty_deferred: entry.has_dirty_deferred,
                consecutive_errors: entry.consecutive_errors,
                last_error: entry.last_error.as_ref().map(|err| err.to_snapshot(now)),
            })
            .collect();
        leases.sort_by(|a, b| a.lease_token.cmp(&b.lease_token));

        ProcessorStatusSnapshot {
            workload_name: guard.workload_name.clone(),
            worker_name: guard.worker_name.clone(),
            container_rid: guard.container_rid.clone(),
            state: guard.state,
            config: guard.config,
            owned_lease_count: leases.len(),
            total_leases_seen: guard.total_leases_seen,
            buffered_batches: guard.buffered_batches,
            dropped_alerts: guard.dropped_alerts,
            leases,
        }
    }

    pub(crate) fn set_state(&self, state: ProcessorState) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.state = state;
        if state == ProcessorState::Starting {
            guard.dropped_alerts = 0;
        }
        if state == ProcessorState::Stopped {
            #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
            crate::change_feed::processor::lease_supervisor::tests::record("stopped");
            guard.leases.clear();
            guard.buffered_batches = 0;
        }
    }

    pub(crate) fn set_container_rid(&self, rid: Option<String>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.container_rid = rid;
    }

    pub(crate) fn set_total_leases_seen(&self, count: usize) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.total_leases_seen = count;
    }

    pub(crate) fn increment_buffered_batches(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.buffered_batches = guard.buffered_batches.saturating_add(1);
    }

    pub(crate) fn decrement_buffered_batches(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.buffered_batches = guard.buffered_batches.saturating_sub(1);
    }

    pub(crate) fn record_dropped_alert(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.dropped_alerts = guard.dropped_alerts.saturating_add(1);
    }

    pub(crate) fn register_lease(&self, lease_token: &str, last_heartbeat: Instant) {
        let now = self.clock.now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.leases.insert(
            lease_token.to_owned(),
            LeaseStatusEntry {
                activity: LeaseActivity::Idle,
                activity_since: now,
                last_poll: None,
                last_heartbeat: Some(last_heartbeat),
                last_checkpoint: None,
                has_dirty_deferred: false,
                consecutive_errors: 0,
                last_error: None,
            },
        );
    }

    pub(crate) fn remove_lease(&self, lease_token: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.leases.remove(lease_token);
    }

    pub(crate) fn set_lease_activity(&self, lease_token: &str, activity: LeaseActivity) {
        let now = self.clock.now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.leases.get_mut(lease_token) {
            if entry.activity != activity {
                entry.activity = activity;
                entry.activity_since = now;
            }
        }
    }

    pub(crate) fn record_poll_completed(&self, lease_token: &str) {
        let now = self.clock.now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.leases.get_mut(lease_token) {
            entry.last_poll = Some(now);
        }
    }

    pub(crate) fn record_batch_acked(&self, lease_token: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.leases.get_mut(lease_token) {
            entry.consecutive_errors = 0;
        }
    }

    pub(crate) fn record_heartbeat_confirmed(&self, lease_token: &str, at: Instant) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.leases.get_mut(lease_token) {
            entry.last_heartbeat = Some(at);
            entry.consecutive_errors = 0;
        }
    }

    pub(crate) fn record_checkpoint_confirmed(&self, lease_token: &str, at: Instant, dirty: bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.leases.get_mut(lease_token) {
            entry.last_checkpoint = Some(at);
            entry.has_dirty_deferred = dirty;
            entry.consecutive_errors = 0;
        }
    }

    pub(crate) fn set_dirty_deferred(&self, lease_token: &str, dirty: bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.leases.get_mut(lease_token) {
            entry.has_dirty_deferred = dirty;
        }
    }

    pub(crate) fn record_lease_cosmos_error(
        &self,
        lease_token: &str,
        phase: &'static str,
        error: &CosmosError,
    ) {
        let now = self.clock.now();
        let summary = StoredFailureSummary::from_cosmos_error(phase, error, now);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.leases.get_mut(lease_token) {
            entry.consecutive_errors = entry.consecutive_errors.saturating_add(1);
            entry.last_error = Some(summary);
        }
    }

    pub(crate) fn record_lease_store_error(
        &self,
        lease_token: &str,
        phase: &'static str,
        error: &LeaseStoreError,
    ) {
        let now = self.clock.now();
        let summary = StoredFailureSummary::from_store_error(phase, error, now);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.leases.get_mut(lease_token) {
            entry.consecutive_errors = entry.consecutive_errors.saturating_add(1);
            entry.last_error = Some(summary);
        }
    }
}

/// Walks an `Error::source()` chain to locate an underlying [`CosmosError`].
pub(crate) fn find_cosmos_error_in_chain<'a>(
    err: &'a (dyn StdError + 'static),
) -> Option<&'a CosmosError> {
    let mut current: Option<&'a (dyn StdError + 'static)> = Some(err);
    while let Some(node) = current {
        if let Some(ce) = node.downcast_ref::<CosmosError>() {
            return Some(ce);
        }
        current = node.source();
    }
    None
}

/// Formats the error chain for the bounded status snapshot, not for logs or alerts.
pub(crate) fn format_error_chain(err: &dyn StdError) -> String {
    let mut out = sanitize_single_line(&err.to_string());
    let mut last_segment = out.clone();
    let mut current = err.source();
    let mut depth = 0usize;
    while let Some(source) = current {
        depth += 1;
        if depth > 6 {
            out.push_str(": ...");
            break;
        }
        let segment = sanitize_single_line(&source.to_string());
        if !segment.is_empty() && segment != last_segment {
            out.push_str(": ");
            out.push_str(&segment);
            last_segment = segment;
        }
        current = source.source();
    }
    out
}

/// Logs a compact single-line `WARN` or `ERROR` `cfp.failure` event for a
/// lease-store error.
pub(crate) fn log_store_failure(
    workload_name: &str,
    worker_name: &str,
    container_rid: Option<&str>,
    lease_token: Option<&str>,
    phase: &'static str,
    error: &LeaseStoreError,
    terminal: bool,
) {
    let (status_code, sub_status, activity_id) = find_cosmos_error_in_chain(error)
        .map(|ce| {
            (
                Some(u16::from(ce.status().status_code())),
                ce.status().sub_status().map(|s| u32::from(s.value())),
                ce.diagnostics().map(|d| d.activity_id().to_string()),
            )
        })
        .unwrap_or((None, None, None));

    if terminal || !error.is_transient() {
        tracing::error!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.failure",
            workload_name,
            worker_name,
            container_rid = container_rid.unwrap_or(""),
            lease_token = lease_token.unwrap_or(""),
            phase,
            status_code = status_code.unwrap_or(0),
            sub_status = sub_status.unwrap_or(0),
            activity_id = activity_id.as_deref().unwrap_or(""),
            is_transient = error.is_transient(),
            write_not_applied = error.is_write_not_applied(),
            "change feed processor lease store operation failed"
        );
    } else {
        tracing::warn!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.failure",
            workload_name,
            worker_name,
            container_rid = container_rid.unwrap_or(""),
            lease_token = lease_token.unwrap_or(""),
            phase,
            status_code = status_code.unwrap_or(0),
            sub_status = sub_status.unwrap_or(0),
            activity_id = activity_id.as_deref().unwrap_or(""),
            is_transient = true,
            write_not_applied = error.is_write_not_applied(),
            "change feed processor transient lease store failure"
        );
    }
}

/// Logs a compact single-line `WARN` or `ERROR` `cfp.failure` event for a
/// Cosmos source or topology error.
pub(crate) fn log_cosmos_failure(
    workload_name: &str,
    worker_name: &str,
    container_rid: Option<&str>,
    lease_token: Option<&str>,
    phase: &'static str,
    error: &CosmosError,
    terminal: bool,
) {
    let status = error.status();
    let status_code = u16::from(status.status_code());
    let sub_status = status
        .sub_status()
        .map(|s| u32::from(s.value()))
        .unwrap_or(0);
    let activity_id = error.diagnostics().map(|d| d.activity_id().to_string());

    if terminal || !status.is_transient() {
        tracing::error!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.failure",
            workload_name,
            worker_name,
            container_rid = container_rid.unwrap_or(""),
            lease_token = lease_token.unwrap_or(""),
            phase,
            status_code,
            sub_status,
            activity_id = activity_id.as_deref().unwrap_or(""),
            is_transient = status.is_transient(),
            "change feed processor source operation failed"
        );
    } else {
        tracing::warn!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.failure",
            workload_name,
            worker_name,
            container_rid = container_rid.unwrap_or(""),
            lease_token = lease_token.unwrap_or(""),
            phase,
            status_code,
            sub_status,
            activity_id = activity_id.as_deref().unwrap_or(""),
            is_transient = true,
            "change feed processor transient source failure"
        );
    }
}

fn sanitize_single_line(input: &str) -> String {
    input
        .chars()
        .map(|c| if matches!(c, '\r' | '\n') { ' ' } else { c })
        .collect()
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = input[..end].to_owned();
    out.push_str("...");
    out
}
