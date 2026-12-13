// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Runtime configuration, non-blocking status snapshots, notification ring
//! buffer, and structured `cfp.*` observability helpers.
//!
//! Implements Spec 0034: Change feed processor.
//!
//! # Layout
//!
//! 1. Configuration types and local `400 BadRequest` validation
//! 2. Lifecycle, per-lease activity, and failure summary snapshots
//! 3. Non-blocking `StatusRegistry`
//! 4. Bounded drop-oldest `NotificationRingBuffer`
//! 5. Privacy-safe `cfp.*` structured tracing helpers

use crate::{
    change_feed::processor::{
        lease_store::LeaseStoreError,
        records::{
            bad_request, validate_worker_name, validate_workload_name, ChangeFeedProcessorMode,
        },
    },
    clock::Clock,
    error::{CosmosError, CosmosStatus},
    models::{ChangeFeedStartFrom, MaxItemCountHint},
};
use azure_core::fmt::SafeDebug;
use std::{
    collections::{HashMap, VecDeque},
    error::Error as StdError,
    num::{NonZeroU32, NonZeroUsize},
    sync::{Arc, Mutex},
    task::{Poll, Waker},
    time::{Duration, Instant},
};

// =============================================================================
// 1. Configuration Types & Validation
// =============================================================================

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

/// Default monotonic lease expiration interval (`90s`).
pub const DEFAULT_LEASE_EXPIRATION_INTERVAL: Duration = Duration::from_secs(90);

/// Default monotonic interval between periodic lease balancing scans (`10s`).
pub const DEFAULT_LEASE_ACQUIRE_INTERVAL: Duration = Duration::from_secs(10);

/// Minimum allowed periodic lease balancing scan interval (`1s`).
pub const MIN_LEASE_ACQUIRE_INTERVAL: Duration = Duration::from_secs(1);

/// Default number of bounded driver poller tasks (`K = 8`).
pub const DEFAULT_POLLER_COUNT: usize = 8;

/// Default capacity of the drop-oldest notification ring buffer (`256`).
pub const DEFAULT_NOTIFICATION_CAPACITY: usize = 256;

/// Controls when accepted change feed progress flushes to the lease store.
#[derive(SafeDebug, Clone, Copy, PartialEq, Eq)]
#[safe(true)]
#[non_exhaustive]
pub enum ChangeFeedCheckpointPolicy {
    /// Writes `continuation_token` and `processed_at` on every accepted batch.
    Eager,
    /// Keeps accepted progress in memory and flushes on first checkpoint
    /// (`processed_at == None`), after `max_interval` elapses monotonically,
    /// and atomically with release on `stop()`.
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
    /// Monotonic interval between lease heartbeat renewals (`>= 1s`).
    pub lease_renew_interval: Duration,
    /// Monotonic lease expiration interval (`>= 2 * lease_renew_interval`).
    pub lease_expiration_interval: Duration,
    /// Optional monotonic interval between periodic lease balancing scans (`>= 1s`,
    /// `<= lease_expiration_interval / 2`). When `None`, defaults to
    /// `min(10s, lease_expiration_interval / 2)`.
    pub lease_acquire_interval: Option<Duration>,
    /// Minimum target lease count floor for this worker (default: `0`).
    pub min_scale_count: usize,
    /// Optional maximum lease ownership cap for this worker (`None` = unlimited).
    pub max_scale_count: Option<NonZeroUsize>,
    /// Optional cap on available leases acquired per scan cycle (`None` = Java
    /// non-greedy default of `1` when multiple workers are active).
    pub max_leases_to_acquire_per_cycle: Option<NonZeroUsize>,
    /// Whether restart re-verifies full keyspace coverage even if `.info` exists.
    pub lease_verification_enabled_on_restart: bool,
    /// Bounded number of concurrent driver poller tasks and buffered pages (`K >= 1`).
    pub poller_count: usize,
    /// Capacity of the drop-oldest notification ring buffer (`>= 1`).
    pub notification_capacity: usize,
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
            lease_renew_interval: DEFAULT_LEASE_RENEW_INTERVAL,
            lease_expiration_interval: DEFAULT_LEASE_EXPIRATION_INTERVAL,
            lease_acquire_interval: None,
            min_scale_count: 0,
            max_scale_count: None,
            max_leases_to_acquire_per_cycle: None,
            lease_verification_enabled_on_restart: false,
            poller_count: DEFAULT_POLLER_COUNT,
            notification_capacity: DEFAULT_NOTIFICATION_CAPACITY,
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

    /// Sets the monotonic lease heartbeat renewal interval (`>= 1s`).
    pub fn with_lease_renew_interval(mut self, lease_renew_interval: Duration) -> Self {
        self.lease_renew_interval = lease_renew_interval;
        self
    }

    /// Sets the monotonic lease expiration interval (`>= 2 * lease_renew_interval`).
    pub fn with_lease_expiration_interval(mut self, lease_expiration_interval: Duration) -> Self {
        self.lease_expiration_interval = lease_expiration_interval;
        self
    }

    /// Sets the monotonic interval between periodic lease balancing scans (`>= 1s`,
    /// `<= lease_expiration_interval / 2`).
    pub fn with_lease_acquire_interval(mut self, lease_acquire_interval: Duration) -> Self {
        self.lease_acquire_interval = Some(lease_acquire_interval);
        self
    }

    /// Returns the effective periodic balancing scan interval, defaulting to
    /// `min(10s, lease_expiration_interval / 2)` (at least `1s`) when unset.
    pub fn effective_lease_acquire_interval(&self) -> Duration {
        self.lease_acquire_interval.unwrap_or_else(|| {
            DEFAULT_LEASE_ACQUIRE_INTERVAL
                .min(self.lease_expiration_interval / 2)
                .max(MIN_LEASE_ACQUIRE_INTERVAL)
        })
    }

    /// Sets the minimum target lease count floor for this worker (default: `0`).
    pub fn with_min_scale_count(mut self, min_scale_count: usize) -> Self {
        self.min_scale_count = min_scale_count;
        self
    }

    /// Sets the maximum lease ownership cap for this worker (`None` = unlimited).
    pub fn with_max_scale_count(mut self, max_scale_count: NonZeroUsize) -> Self {
        self.max_scale_count = Some(max_scale_count);
        self
    }

    /// Sets the maximum number of available leases acquired per scan cycle.
    pub fn with_max_leases_to_acquire_per_cycle(
        mut self,
        max_leases_to_acquire_per_cycle: NonZeroUsize,
    ) -> Self {
        self.max_leases_to_acquire_per_cycle = Some(max_leases_to_acquire_per_cycle);
        self
    }

    /// Sets whether restart re-verifies full keyspace coverage even if `.info` exists.
    pub fn with_lease_verification_enabled_on_restart(mut self, enabled: bool) -> Self {
        self.lease_verification_enabled_on_restart = enabled;
        self
    }

    /// Sets the bounded number of concurrent driver poller tasks (`>= 1`).
    pub fn with_poller_count(mut self, poller_count: usize) -> Self {
        self.poller_count = poller_count;
        self
    }

    /// Sets the drop-oldest notification ring buffer capacity (`>= 1`).
    pub fn with_notification_capacity(mut self, notification_capacity: usize) -> Self {
        self.notification_capacity = notification_capacity;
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
    /// poller count, or notification capacity is invalid.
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

        if let Some(acquire) = self.lease_acquire_interval {
            validate_monotonic_duration("lease_acquire_interval", acquire)?;
            if acquire < MIN_LEASE_ACQUIRE_INTERVAL {
                return Err(bad_request(format!(
                    "lease_acquire_interval ({acquire:?}) must be at least {MIN_LEASE_ACQUIRE_INTERVAL:?}"
                )));
            }
            let max_acquire = self.lease_expiration_interval / 2;
            if acquire > max_acquire {
                return Err(bad_request(format!(
                    "lease_acquire_interval ({acquire:?}) must be at most lease_expiration_interval / 2 ({max_acquire:?})"
                )));
            }
        }

        if let Some(max_scale) = self.max_scale_count {
            if self.min_scale_count > max_scale.get() {
                return Err(bad_request(format!(
                    "min_scale_count ({}) cannot exceed max_scale_count ({})",
                    self.min_scale_count,
                    max_scale.get()
                )));
            }
        }

        if self.poller_count == 0 {
            return Err(bad_request("poller_count must be at least 1"));
        }

        if self.notification_capacity == 0 {
            return Err(bad_request("notification_capacity must be at least 1"));
        }

        Ok(())
    }

    /// Produces a compact config summary for `status()` snapshots.
    pub fn summary(&self) -> ProcessorConfigSummary {
        ProcessorConfigSummary {
            feed_mode: self.feed_mode,
            checkpoint_policy: self.checkpoint_policy,
            lease_renew_interval: self.lease_renew_interval,
            lease_expiration_interval: self.lease_expiration_interval,
            lease_acquire_interval: self.effective_lease_acquire_interval(),
            min_scale_count: self.min_scale_count,
            max_scale_count: self.max_scale_count,
            max_leases_to_acquire_per_cycle: self.max_leases_to_acquire_per_cycle,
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

// =============================================================================
// 2. Lifecycle, Activity, & Failure Summary Snapshots
// =============================================================================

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
    /// Processor is cooperatively flushing, releasing leases, and joining tasks.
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
    /// Executing graceful shutdown flush and release.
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
    /// Lease heartbeat renewal interval.
    pub lease_renew_interval: Duration,
    /// Monotonic lease expiration interval.
    pub lease_expiration_interval: Duration,
    /// Periodic lease balancing scan interval.
    pub lease_acquire_interval: Duration,
    /// Minimum target lease count floor for this worker.
    pub min_scale_count: usize,
    /// Optional maximum lease ownership cap for this worker.
    pub max_scale_count: Option<NonZeroUsize>,
    /// Optional maximum available leases acquired per scan cycle.
    pub max_leases_to_acquire_per_cycle: Option<NonZeroUsize>,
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
    /// Number of user callbacks currently executing across owned leases (`<= K`).
    pub active_handler_count: usize,
    /// Distinct active workers observed in the most recent scan (including self while running).
    pub observed_active_workers: usize,
    /// Whether another live worker with the same `worker_name` was detected.
    pub duplicate_worker_name_detected: bool,
    /// Count of available leases left unowned on the last scan because `max_scale_count` was reached.
    pub unowned_leases_due_to_max_cap: usize,
    /// Number of notifications dropped due to a full ring buffer.
    pub dropped_notifications: u64,
    /// Per-lease diagnostic snapshots sorted by `lease_token`.
    pub leases: Vec<LeaseStatusSnapshot>,
}

// =============================================================================
// 3. Non-Blocking StatusRegistry
// =============================================================================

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
    active_handler_count: usize,
    observed_active_workers: usize,
    duplicate_worker_name_detected: bool,
    unowned_leases_due_to_max_cap: usize,
    dropped_notifications: u64,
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
                active_handler_count: 0,
                observed_active_workers: 0,
                duplicate_worker_name_detected: false,
                unowned_leases_due_to_max_cap: 0,
                dropped_notifications: 0,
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
            active_handler_count: guard.active_handler_count,
            observed_active_workers: guard.observed_active_workers,
            duplicate_worker_name_detected: guard.duplicate_worker_name_detected,
            unowned_leases_due_to_max_cap: guard.unowned_leases_due_to_max_cap,
            dropped_notifications: guard.dropped_notifications,
            leases,
        }
    }

    pub(crate) fn set_state(&self, state: ProcessorState) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.state = state;
        if state == ProcessorState::Stopped {
            guard.leases.clear();
            guard.buffered_batches = 0;
            guard.active_handler_count = 0;
            guard.observed_active_workers = 0;
            guard.duplicate_worker_name_detected = false;
            guard.unowned_leases_due_to_max_cap = 0;
        }
    }

    pub(crate) fn record_scan_fleet_state(
        &self,
        observed_active_workers: usize,
        unowned_leases_due_to_max_cap: usize,
    ) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.observed_active_workers = observed_active_workers;
        guard.unowned_leases_due_to_max_cap = unowned_leases_due_to_max_cap;
    }

    pub(crate) fn set_duplicate_worker_name_detected(&self, detected: bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.duplicate_worker_name_detected = detected;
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

    pub(crate) fn increment_active_handlers(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_handler_count = guard.active_handler_count.saturating_add(1);
    }

    pub(crate) fn decrement_active_handlers(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_handler_count = guard.active_handler_count.saturating_sub(1);
    }

    pub(crate) fn set_dropped_notifications(&self, dropped: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.dropped_notifications = guard.dropped_notifications.max(dropped);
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

    pub(crate) fn has_dirty_deferred(&self, lease_token: &str) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .leases
            .get(lease_token)
            .is_some_and(|entry| entry.has_dirty_deferred)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_host_failure(
        &self,
        lease_token: &str,
        phase: &'static str,
        status_code: Option<u16>,
        sub_status: Option<u32>,
        activity_id: Option<String>,
        is_transient: bool,
        message: String,
    ) {
        let now = self.clock.now();
        let summary = StoredFailureSummary {
            phase,
            status_code,
            sub_status,
            activity_id,
            is_transient,
            message: truncate_utf8(&sanitize_single_line(&message), MAX_FAILURE_MESSAGE_BYTES),
            occurred_at: now,
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.leases.get_mut(lease_token) {
            entry.consecutive_errors = entry.consecutive_errors.saturating_add(1);
            entry.last_error = Some(summary);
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

    /// Returns `true` if `lease_token` is tracked and its monotonic lease
    /// authority (`last_heartbeat + expiration_interval`) has already elapsed.
    pub(crate) fn is_lease_expired(
        &self,
        lease_token: &str,
        expiration_interval: Duration,
    ) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .leases
            .get(lease_token)
            .and_then(|entry| entry.last_heartbeat)
            .is_some_and(|hb| self.clock.now() >= hb + expiration_interval)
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

// =============================================================================
// 4. Bounded Drop-Oldest Notification Ring Buffer
// =============================================================================

/// Non-blocking operational notifications emitted by the processor runtime.
#[derive(SafeDebug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProcessorNotification {
    /// Worker acquired ownership of a lease.
    LeaseAcquired {
        /// Canonical lease token (`<min>-<max>`).
        lease_token: String,
    },
    /// Worker stole an active lease from an overloaded peer during rebalancing.
    LeaseStolen {
        /// Canonical lease token (`<min>-<max>`).
        lease_token: String,
        /// Previous active owner's worker name.
        from_owner: String,
    },
    /// Another live worker sharing the same `worker_name` was detected via a
    /// distinct renewing `owner_instance_id`.
    DuplicateWorkerName {
        /// Instance ID of the peer sharing this worker's name (or `"<legacy>"` if absent).
        peer_instance_id: String,
    },
    /// Worker lost ownership of a lease (expiration, `412`/`404`, or `Unknown` mutation).
    LeaseLost {
        /// Canonical lease token (`<min>-<max>`).
        lease_token: String,
        /// Concise reason for losing ownership.
        reason: String,
    },
    /// Worker cleanly released a lease during graceful shutdown.
    LeaseReleased {
        /// Canonical lease token (`<min>-<max>`).
        lease_token: String,
    },
    /// Operational error encountered while acquiring, polling, checkpointing, or splitting.
    Error {
        /// Associated lease token, if scoped to a specific lease.
        lease_token: Option<String>,
        /// Processing phase where the error occurred.
        phase: &'static str,
        /// Associated Cosmos status (HTTP status code and optional sub-status), if available.
        status: Option<CosmosStatus>,
        /// Whether the failure is classified as transient.
        is_transient: bool,
        /// Bounded error summary.
        message: String,
    },
    /// Processor finished shutting down.
    Stopped,
}

#[derive(Debug)]
struct NotificationRingInner {
    capacity: usize,
    queue: VecDeque<ProcessorNotification>,
    dropped: u64,
    closed: bool,
    waiters: Vec<Waker>,
}

/// Fixed-capacity drop-oldest ring buffer ensuring stalled consumers never
/// block heartbeats, splits, or shutdown.
#[derive(Clone, Debug)]
pub(crate) struct NotificationRingBuffer {
    inner: Arc<Mutex<NotificationRingInner>>,
    status: StatusRegistry,
}

impl NotificationRingBuffer {
    /// Creates a ring buffer with the given positive capacity.
    ///
    /// Starts closed until [`Self::reopen`] is called when the runtime enters
    /// the `Running` state.
    pub(crate) fn new(capacity: usize, status: StatusRegistry) -> Self {
        let capacity = capacity.max(1);
        Self {
            inner: Arc::new(Mutex::new(NotificationRingInner {
                capacity,
                queue: VecDeque::with_capacity(capacity),
                dropped: 0,
                closed: true,
                waiters: Vec::new(),
            })),
            status,
        }
    }

    /// Clears stale buffered notifications from any prior run and marks the
    /// ring buffer open for async consumption.
    pub(crate) fn reopen(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.queue.clear();
        guard.closed = false;
    }

    /// Marks the ring buffer closed and wakes any awaiting consumers so
    /// [`Self::next`] yields `None` once all remaining buffered notifications
    /// are drained.
    pub(crate) fn close(&self) {
        let waiters = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            std::mem::take(&mut guard.waiters)
        };
        for waker in waiters {
            waker.wake();
        }
    }

    /// Pushes a notification without ever blocking, dropping the oldest item if full.
    pub(crate) fn push(&self, notification: ProcessorNotification) {
        let (dropped_now, waiters) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut dropped_now = None;
            if guard.queue.len() >= guard.capacity {
                guard.queue.pop_front();
                guard.dropped = guard.dropped.saturating_add(1);
                dropped_now = Some(guard.dropped);
            }
            guard.queue.push_back(notification);
            (dropped_now, std::mem::take(&mut guard.waiters))
        };

        for waker in waiters {
            waker.wake();
        }

        if let Some(total_dropped) = dropped_now {
            self.status.set_dropped_notifications(total_dropped);
            tracing::warn!(
                target: "azure_data_cosmos::change_feed",
                event = "cfp.notification_dropped",
                dropped_notifications = total_dropped,
                "notification ring buffer full; dropped oldest notification"
            );
        }
    }

    /// Awaits the next notification in FIFO order, returning `None` once the
    /// ring buffer is closed and empty.
    pub(crate) async fn next(&self) -> Option<ProcessorNotification> {
        futures::future::poll_fn(|cx| {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(notification) = guard.queue.pop_front() {
                return Poll::Ready(Some(notification));
            }
            if guard.closed {
                return Poll::Ready(None);
            }
            if !guard.waiters.iter().any(|w| w.will_wake(cx.waker())) {
                guard.waiters.push(cx.waker().clone());
            }
            Poll::Pending
        })
        .await
    }

    /// Drains all currently buffered notifications in FIFO order.
    pub(crate) fn drain(&self) -> Vec<ProcessorNotification> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.queue.drain(..).collect()
    }

    /// Returns the total number of dropped notifications.
    #[cfg(test)]
    pub(crate) fn dropped_count(&self) -> u64 {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.dropped
    }
}

// =============================================================================
// 5. Privacy-Safe Structured Tracing Helpers
// =============================================================================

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

/// Formats an error and its `Error::source()` chain into a compact single-line
/// string safe for `WARN` logs and bounded `status().last_error` summaries,
/// deduplicating identical adjacent wrapper messages.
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
    let summary = format_error_chain(error);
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
            error = %summary,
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
            error = %summary,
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
    let summary = format_error_chain(error);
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
            error = %summary,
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
            error = %summary,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{change_feed::processor::records::MAX_WORKLOAD_NAME_BYTES, error::CosmosStatus};
    use azure_core::http::StatusCode;

    fn valid_config() -> ChangeFeedProcessorConfig {
        ChangeFeedProcessorConfig::new(
            "orders-workload",
            "worker-01",
            ChangeFeedProcessorMode::LatestVersion,
        )
    }

    /// U-CFG-01: Blank/invalid workload_name, blank worker_name, AVAD with
    /// Beginning/PointInTime, and zero Deferred interval all fail with 400.
    #[test]
    fn u_cfg_01_rejects_invalid_names_modes_and_deferred_interval() {
        for bad_workload in [
            "",
            "   ",
            " leading",
            "trailing ",
            "a/b",
            "a\\b",
            "a?b",
            "a#b",
            "a:b",
            "bad\nline",
            &"w".repeat(MAX_WORKLOAD_NAME_BYTES + 1),
        ] {
            let mut cfg = valid_config();
            cfg.workload_name = bad_workload.to_owned();
            let err = cfg.validate().expect_err("invalid workload_name must fail");
            assert_eq!(err.status().status_code(), StatusCode::BadRequest);
        }

        // Exact boundary 512 bytes succeeds.
        let mut boundary_cfg = valid_config();
        boundary_cfg.workload_name = "w".repeat(MAX_WORKLOAD_NAME_BYTES);
        boundary_cfg
            .validate()
            .expect("512-byte workload_name is valid");

        for bad_worker in ["", "   \t "] {
            let mut cfg = valid_config();
            cfg.worker_name = bad_worker.to_owned();
            let err = cfg.validate().expect_err("blank worker_name must fail");
            assert_eq!(err.status().status_code(), StatusCode::BadRequest);
        }

        // AVAD rejects Beginning and PointInTime, accepts Now.
        for bad_start in [
            ChangeFeedStartFrom::Beginning,
            ChangeFeedStartFrom::PointInTime(time::OffsetDateTime::UNIX_EPOCH),
        ] {
            let mut cfg = valid_config();
            cfg.feed_mode = ChangeFeedProcessorMode::AllVersionsAndDeletes;
            cfg.start_from = bad_start;
            let err = cfg.validate().expect_err("AVAD non-Now start must fail");
            assert_eq!(err.status().status_code(), StatusCode::BadRequest);
        }

        let mut avad_now = valid_config();
        avad_now.feed_mode = ChangeFeedProcessorMode::AllVersionsAndDeletes;
        avad_now.start_from = ChangeFeedStartFrom::Now;
        avad_now.validate().expect("AVAD + Now is valid");

        // Zero Deferred interval fails; zero feed_poll_delay succeeds.
        let mut zero_deferred = valid_config();
        zero_deferred.checkpoint_policy = ChangeFeedCheckpointPolicy::Deferred {
            max_interval: Duration::ZERO,
        };
        assert_eq!(
            zero_deferred
                .validate()
                .expect_err("zero deferred interval must fail")
                .status()
                .status_code(),
            StatusCode::BadRequest
        );

        let mut zero_poll = valid_config();
        zero_poll.feed_poll_delay = Duration::ZERO;
        zero_poll.validate().expect("zero feed_poll_delay is valid");
    }

    /// U-CFG-02: lease_renew_interval < 1s or lease_expiration_interval < 2 * renew
    /// fails with 400; valid custom intervals (e.g. 30s / 180s) succeed.
    #[test]
    fn u_cfg_02_validates_lease_intervals() {
        let mut sub_second = valid_config();
        sub_second.lease_renew_interval = Duration::from_millis(999);
        assert_eq!(
            sub_second
                .validate()
                .expect_err("renew < 1s must fail")
                .status()
                .status_code(),
            StatusCode::BadRequest
        );

        let mut too_tight = valid_config();
        too_tight.lease_renew_interval = Duration::from_secs(30);
        too_tight.lease_expiration_interval = Duration::from_secs(59);
        assert_eq!(
            too_tight
                .validate()
                .expect_err("expiration < 2*renew must fail")
                .status()
                .status_code(),
            StatusCode::BadRequest
        );

        let mut unrepresentable = valid_config();
        unrepresentable.lease_expiration_interval = Duration::MAX;
        assert_eq!(
            unrepresentable
                .validate()
                .expect_err("unrepresentable duration must fail")
                .status()
                .status_code(),
            StatusCode::BadRequest
        );

        let mut custom_valid = valid_config();
        custom_valid.lease_renew_interval = Duration::from_secs(30);
        custom_valid.lease_expiration_interval = Duration::from_secs(180);
        custom_valid
            .validate()
            .expect("30s / 180s custom intervals are valid");

        // Exact 2x boundary (1s / 2s) is valid.
        let mut exact_min = valid_config();
        exact_min.lease_renew_interval = Duration::from_secs(1);
        exact_min.lease_expiration_interval = Duration::from_secs(2);
        exact_min.validate().expect("1s / 2s boundary is valid");

        // Zero poller_count or notification_capacity fails with 400.
        let mut zero_pollers = valid_config();
        zero_pollers.poller_count = 0;
        assert_eq!(
            zero_pollers
                .validate()
                .expect_err("zero poller_count must fail")
                .status()
                .status_code(),
            StatusCode::BadRequest
        );

        let mut zero_notifications = valid_config();
        zero_notifications.notification_capacity = 0;
        assert_eq!(
            zero_notifications
                .validate()
                .expect_err("zero notification_capacity must fail")
                .status()
                .status_code(),
            StatusCode::BadRequest
        );
    }

    #[test]
    fn notification_ring_buffer_drops_oldest_and_updates_status_counter() {
        let clock = Clock::new_test();
        let cfg = valid_config();
        let status = StatusRegistry::new(&cfg, clock);
        let ring = NotificationRingBuffer::new(2, status.clone());

        ring.push(ProcessorNotification::LeaseAcquired {
            lease_token: "-40".to_owned(),
        });
        ring.push(ProcessorNotification::LeaseAcquired {
            lease_token: "40-80".to_owned(),
        });
        ring.push(ProcessorNotification::LeaseAcquired {
            lease_token: "80-FF".to_owned(),
        });

        assert_eq!(ring.dropped_count(), 1);
        assert_eq!(status.snapshot().dropped_notifications, 1);

        let drained = ring.drain();
        assert_eq!(
            drained,
            vec![
                ProcessorNotification::LeaseAcquired {
                    lease_token: "40-80".to_owned(),
                },
                ProcessorNotification::LeaseAcquired {
                    lease_token: "80-FF".to_owned(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn notification_ring_buffer_next_wakes_and_terminates_on_close() {
        let clock = Clock::new_test();
        let cfg = valid_config();
        let status = StatusRegistry::new(&cfg, clock);
        let ring = NotificationRingBuffer::new(4, status);

        // Starts closed: `next()` returns `None` immediately before `reopen()`.
        assert_eq!(ring.next().await, None);

        ring.reopen();
        let ring_reader = ring.clone();
        let reader = tokio::spawn(async move {
            let mut items = Vec::new();
            while let Some(item) = ring_reader.next().await {
                items.push(item);
            }
            items
        });

        tokio::task::yield_now().await;
        ring.push(ProcessorNotification::LeaseAcquired {
            lease_token: "-FF".to_owned(),
        });
        ring.push(ProcessorNotification::LeaseReleased {
            lease_token: "-FF".to_owned(),
        });
        ring.push(ProcessorNotification::Stopped);
        ring.close();

        let received = reader.await.unwrap();
        assert_eq!(
            received,
            vec![
                ProcessorNotification::LeaseAcquired {
                    lease_token: "-FF".to_owned(),
                },
                ProcessorNotification::LeaseReleased {
                    lease_token: "-FF".to_owned(),
                },
                ProcessorNotification::Stopped,
            ]
        );
    }

    #[test]
    fn status_registry_tracks_monotonic_activity_durations_and_errors() {
        let clock = Clock::new_test();
        let cfg = valid_config();
        let status = StatusRegistry::new(&cfg, clock.clone());
        status.set_state(ProcessorState::Running);
        status.set_container_rid(Some("coll-rid".to_owned()));
        status.set_total_leases_seen(2);

        let t0 = clock.now();
        status.register_lease("-80", t0);
        status.set_lease_activity("-80", LeaseActivity::WaitingOnHostCallback);
        clock.advance(Duration::from_secs(42));

        let err = CosmosError::builder()
            .with_status(CosmosStatus::new(StatusCode::TooManyRequests))
            .with_message("throttled\nline2")
            .build();
        status.record_lease_cosmos_error("-80", "poll_source", &err);
        clock.advance(Duration::from_secs(3));

        let snap = status.snapshot();
        assert_eq!(snap.state, ProcessorState::Running);
        assert_eq!(snap.container_rid.as_deref(), Some("coll-rid"));
        assert_eq!(snap.owned_lease_count, 1);
        assert_eq!(snap.total_leases_seen, 2);
        let lease = &snap.leases[0];
        assert_eq!(lease.activity, LeaseActivity::WaitingOnHostCallback);
        assert_eq!(lease.activity_duration, Duration::from_secs(45));
        assert_eq!(
            lease.time_since_last_heartbeat,
            Some(Duration::from_secs(45))
        );
        assert_eq!(lease.consecutive_errors, 1);
        let failure = lease.last_error.as_ref().expect("last error recorded");
        assert_eq!(failure.phase, "poll_source");
        assert_eq!(failure.status_code, Some(429));
        assert!(failure.is_transient);
        assert!(!failure.message.contains('\n'));
        assert_eq!(failure.occurred_ago, Duration::from_secs(3));
    }

    #[test]
    fn format_error_chain_deduplicates_adjacent_identical_wrapper_messages() {
        #[derive(Debug)]
        struct Wrapper {
            msg: &'static str,
            source: Option<Box<dyn StdError + Send + Sync>>,
        }
        impl std::fmt::Display for Wrapper {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.msg)
            }
        }
        impl StdError for Wrapper {
            fn source(&self) -> Option<&(dyn StdError + 'static)> {
                self.source
                    .as_deref()
                    .map(|s| s as &(dyn StdError + 'static))
            }
        }

        let inner = Wrapper {
            msg: "same message",
            source: Some(Box::new(Wrapper {
                msg: "root cause",
                source: None,
            })),
        };
        let outer = Wrapper {
            msg: "same message",
            source: Some(Box::new(inner)),
        };
        assert_eq!(format_error_chain(&outer), "same message: root cause");
    }
}
