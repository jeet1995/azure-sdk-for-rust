// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! SDK-owned Change Feed Processor checkpoint policy, callback context, and
//! non-blocking worker status snapshot types.
//!
//! Implements Spec 0034: Change feed processor.
//!
//! # Layout
//!
//! 1. `ChangeFeedCheckpointPolicy`
//! 2. `ChangeFeedProcessorContext`
//! 3. Non-blocking worker & per-lease status snapshots (`ChangeFeedProcessorStatus`, etc.)

use crate::{
    diagnostics::DiagnosticsContext,
    options::{ChangeFeedMode, MaxItemCountHint},
};
use azure_core::fmt::SafeDebug;
use azure_data_cosmos_driver::change_feed::processor::{
    ChangeFeedCheckpointPolicy as DriverCheckpointPolicy,
    ChangeFeedProcessorMode as DriverFeedMode, LeaseActivity as DriverLeaseActivity,
    LeaseFailureSummary as DriverLeaseFailureSummary,
    LeaseStatusSnapshot as DriverLeaseStatusSnapshot, LeaseStoreKind as DriverLeaseStoreKind,
    ProcessorConfigSummary as DriverConfigSummary, ProcessorState as DriverProcessorState,
    ProcessorStatusSnapshot as DriverStatusSnapshot, DEFAULT_DEFERRED_CHECKPOINT_INTERVAL,
};
use std::{num::NonZeroUsize, sync::Arc, time::Duration};

// =============================================================================
// 1. ChangeFeedCheckpointPolicy
// =============================================================================

/// Controls when accepted change feed progress flushes to the lease store.
#[derive(Clone, Copy, SafeDebug, PartialEq, Eq)]
#[safe(true)]
#[non_exhaustive]
pub enum ChangeFeedCheckpointPolicy {
    /// Persists `continuation_token` and `processed_at` on every accepted batch.
    Eager,
    /// Buffers accepted progress in memory and flushes on first checkpoint,
    /// after `max_interval` elapses monotonically, and atomically with release
    /// on `stop()`.
    Deferred {
        /// Maximum monotonic interval between persisted checkpoints while
        /// batches are actively acknowledged (default: `300s`).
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

impl ChangeFeedCheckpointPolicy {
    pub(crate) fn to_driver(self) -> DriverCheckpointPolicy {
        match self {
            Self::Eager => DriverCheckpointPolicy::Eager,
            Self::Deferred { max_interval } => DriverCheckpointPolicy::Deferred { max_interval },
        }
    }

    pub(crate) fn from_driver(policy: DriverCheckpointPolicy) -> Self {
        match policy {
            DriverCheckpointPolicy::Eager => Self::Eager,
            DriverCheckpointPolicy::Deferred { max_interval } => Self::Deferred { max_interval },
            _ => Self::default(),
        }
    }
}

pub(crate) fn mode_to_driver(mode: ChangeFeedMode) -> DriverFeedMode {
    match mode {
        ChangeFeedMode::LatestVersion => DriverFeedMode::LatestVersion,
        ChangeFeedMode::AllVersionsAndDeletes => DriverFeedMode::AllVersionsAndDeletes,
    }
}

pub(crate) fn mode_from_driver(mode: DriverFeedMode) -> ChangeFeedMode {
    match mode {
        DriverFeedMode::LatestVersion => ChangeFeedMode::LatestVersion,
        DriverFeedMode::AllVersionsAndDeletes => ChangeFeedMode::AllVersionsAndDeletes,
        _ => ChangeFeedMode::LatestVersion,
    }
}

// =============================================================================
// 2. ChangeFeedProcessorContext
// =============================================================================

/// Per-batch metadata supplied to the user's change feed handler callback.
///
/// Exposes the canonical lease token and source-read diagnostics only; it does
/// not grant lease ownership or checkpointing authority.
#[derive(Clone, SafeDebug)]
pub struct ChangeFeedProcessorContext {
    lease_token: String,
    diagnostics: Arc<DiagnosticsContext>,
}

impl ChangeFeedProcessorContext {
    pub(crate) fn new(lease_token: String, diagnostics: Arc<DiagnosticsContext>) -> Self {
        Self {
            lease_token,
            diagnostics,
        }
    }

    /// Returns the canonical lease token (`<min>-<max>`) for this batch's partition.
    pub fn lease_token(&self) -> &str {
        &self.lease_token
    }

    /// Returns the source change feed read diagnostics captured for this batch.
    pub fn diagnostics(&self) -> &DiagnosticsContext {
        &self.diagnostics
    }
}

// =============================================================================
// 3. Non-Blocking Worker & Per-Lease Status Snapshots
// =============================================================================

/// Lifecycle state of a [`ChangeFeedProcessor`](crate::change_feed::ChangeFeedProcessor).
#[derive(Clone, Copy, SafeDebug, PartialEq, Eq)]
#[safe(true)]
#[non_exhaustive]
pub enum ChangeFeedProcessorState {
    /// Stopped with no active leases or background tasks.
    Stopped,
    /// Bootstrapping workload leases and launching background tasks.
    Starting,
    /// Actively acquiring, renewing, and polling leases.
    Running,
    /// Cooperatively flushing, releasing leases, and joining tasks.
    Stopping,
}

impl ChangeFeedProcessorState {
    pub(crate) fn from_driver(state: DriverProcessorState) -> Self {
        match state {
            DriverProcessorState::Stopped => Self::Stopped,
            DriverProcessorState::Starting => Self::Starting,
            DriverProcessorState::Running => Self::Running,
            DriverProcessorState::Stopping => Self::Stopping,
            _ => Self::Stopped,
        }
    }
}

/// Current execution phase of a single owned lease.
#[derive(Clone, Copy, SafeDebug, PartialEq, Eq)]
#[safe(true)]
#[non_exhaustive]
pub enum ChangeFeedLeaseActivity {
    /// Waiting between polls.
    Idle,
    /// Executing a source container change feed read.
    PollingSource,
    /// Buffered awaiting callback dispatch.
    BufferedForHost,
    /// Deserializing and running the user callback.
    WaitingOnHostCallback,
    /// Persisting a checkpoint update to the lease store.
    Checkpointing,
    /// Recovering from a partition split or merge.
    RecoveringSplit,
    /// Flushing progress and releasing the lease during shutdown.
    Releasing,
}

impl ChangeFeedLeaseActivity {
    pub(crate) fn from_driver(activity: DriverLeaseActivity) -> Self {
        match activity {
            DriverLeaseActivity::Idle => Self::Idle,
            DriverLeaseActivity::PollingSource => Self::PollingSource,
            DriverLeaseActivity::BufferedForHost => Self::BufferedForHost,
            DriverLeaseActivity::WaitingOnHostCallback => Self::WaitingOnHostCallback,
            DriverLeaseActivity::Checkpointing => Self::Checkpointing,
            DriverLeaseActivity::RecoveringSplit => Self::RecoveringSplit,
            DriverLeaseActivity::Releasing => Self::Releasing,
            _ => Self::Idle,
        }
    }
}

/// Identifies the lease-store backend in [`ChangeFeedProcessorConfigSummary`].
#[derive(Clone, Copy, SafeDebug, PartialEq, Eq)]
#[safe(true)]
#[non_exhaustive]
pub enum ChangeFeedLeaseStoreKind {
    /// Built-in Cosmos DB lease store.
    CosmosDb,
    /// Caller-supplied custom lease store.
    Custom,
}

impl ChangeFeedLeaseStoreKind {
    pub(crate) fn from_driver(kind: DriverLeaseStoreKind) -> Self {
        match kind {
            DriverLeaseStoreKind::CosmosDb => Self::CosmosDb,
            DriverLeaseStoreKind::Custom => Self::Custom,
            _ => Self::Custom,
        }
    }
}

/// Effective configuration summary surfaced in [`ChangeFeedProcessorStatus`].
#[derive(Clone, Copy, SafeDebug, PartialEq, Eq)]
#[safe(true)]
#[non_exhaustive]
pub struct ChangeFeedProcessorConfigSummary {
    feed_mode: ChangeFeedMode,
    checkpoint_policy: ChangeFeedCheckpointPolicy,
    lease_renew_interval: Duration,
    lease_expiration_interval: Duration,
    lease_acquire_interval: Duration,
    min_scale_count: usize,
    max_scale_count: Option<NonZeroUsize>,
    max_leases_to_acquire_per_cycle: Option<NonZeroUsize>,
    feed_poll_delay: Duration,
    max_item_count: MaxItemCountHint,
    lease_store_kind: ChangeFeedLeaseStoreKind,
}

impl ChangeFeedProcessorConfigSummary {
    /// Configured change feed mode.
    pub fn feed_mode(&self) -> ChangeFeedMode {
        self.feed_mode
    }

    /// Configured checkpointing policy.
    pub fn checkpoint_policy(&self) -> ChangeFeedCheckpointPolicy {
        self.checkpoint_policy
    }

    /// Configured lease heartbeat renewal interval.
    pub fn lease_renew_interval(&self) -> Duration {
        self.lease_renew_interval
    }

    /// Configured monotonic lease expiration interval.
    pub fn lease_expiration_interval(&self) -> Duration {
        self.lease_expiration_interval
    }

    /// Configured periodic lease balancing scan interval.
    pub fn lease_acquire_interval(&self) -> Duration {
        self.lease_acquire_interval
    }

    /// Configured minimum target lease count floor.
    pub fn min_scale_count(&self) -> usize {
        self.min_scale_count
    }

    /// Configured maximum lease ownership cap, if any.
    pub fn max_scale_count(&self) -> Option<NonZeroUsize> {
        self.max_scale_count
    }

    /// Configured maximum available leases acquired per scan cycle, if set.
    pub fn max_leases_to_acquire_per_cycle(&self) -> Option<NonZeroUsize> {
        self.max_leases_to_acquire_per_cycle
    }

    /// Configured delay between empty source polls.
    pub fn feed_poll_delay(&self) -> Duration {
        self.feed_poll_delay
    }

    /// Configured page-size hint (`x-ms-max-item-count`).
    pub fn max_item_count(&self) -> MaxItemCountHint {
        self.max_item_count
    }

    /// Lease-store backend kind.
    pub fn lease_store_kind(&self) -> ChangeFeedLeaseStoreKind {
        self.lease_store_kind
    }

    pub(crate) fn from_driver(cfg: DriverConfigSummary) -> Self {
        Self {
            feed_mode: mode_from_driver(cfg.feed_mode),
            checkpoint_policy: ChangeFeedCheckpointPolicy::from_driver(cfg.checkpoint_policy),
            lease_renew_interval: cfg.lease_renew_interval,
            lease_expiration_interval: cfg.lease_expiration_interval,
            lease_acquire_interval: cfg.lease_acquire_interval,
            min_scale_count: cfg.min_scale_count,
            max_scale_count: cfg.max_scale_count,
            max_leases_to_acquire_per_cycle: cfg.max_leases_to_acquire_per_cycle,
            feed_poll_delay: cfg.feed_poll_delay,
            max_item_count: cfg.max_item_count,
            lease_store_kind: ChangeFeedLeaseStoreKind::from_driver(cfg.lease_store_kind),
        }
    }
}

/// Bounded summary of the most recent error observed on a lease.
#[derive(Clone, SafeDebug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChangeFeedLeaseFailureSummary {
    phase: &'static str,
    status_code: Option<u16>,
    sub_status: Option<u32>,
    activity_id: Option<String>,
    is_transient: bool,
    message: String,
    occurred_ago: Duration,
}

impl ChangeFeedLeaseFailureSummary {
    /// Execution phase where the error occurred.
    pub fn phase(&self) -> &str {
        self.phase
    }

    /// Associated HTTP status code, if available.
    pub fn status_code(&self) -> Option<u16> {
        self.status_code
    }

    /// Associated Cosmos sub-status code, if available.
    pub fn sub_status(&self) -> Option<u32> {
        self.sub_status
    }

    /// Associated Cosmos `x-ms-activity-id` for service-side correlation, if available.
    pub fn activity_id(&self) -> Option<&str> {
        self.activity_id.as_deref()
    }

    /// Whether the failure is classified as transient.
    pub fn is_transient(&self) -> bool {
        self.is_transient
    }

    /// Bounded single-line summary of the failure.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Monotonic time elapsed since the failure occurred.
    pub fn occurred_ago(&self) -> Duration {
        self.occurred_ago
    }

    pub(crate) fn from_driver(summary: DriverLeaseFailureSummary) -> Self {
        Self {
            phase: summary.phase,
            status_code: summary.status_code,
            sub_status: summary.sub_status,
            activity_id: summary.activity_id,
            is_transient: summary.is_transient,
            message: summary.message,
            occurred_ago: summary.occurred_ago,
        }
    }
}

/// Per-lease health snapshot exposed inside [`ChangeFeedProcessorStatus`].
#[derive(Clone, SafeDebug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChangeFeedLeaseStatus {
    lease_token: String,
    activity: ChangeFeedLeaseActivity,
    activity_duration: Duration,
    time_since_last_poll: Option<Duration>,
    time_since_last_heartbeat: Option<Duration>,
    time_since_last_checkpoint: Option<Duration>,
    has_dirty_deferred: bool,
    consecutive_errors: u64,
    last_error: Option<ChangeFeedLeaseFailureSummary>,
}

impl ChangeFeedLeaseStatus {
    /// Canonical lease token (`<min>-<max>`).
    pub fn lease_token(&self) -> &str {
        &self.lease_token
    }

    /// Current execution phase of this lease.
    pub fn activity(&self) -> ChangeFeedLeaseActivity {
        self.activity
    }

    /// Monotonic time spent in the current activity.
    pub fn activity_duration(&self) -> Duration {
        self.activity_duration
    }

    /// Monotonic time elapsed since the last completed source poll.
    pub fn time_since_last_poll(&self) -> Option<Duration> {
        self.time_since_last_poll
    }

    /// Monotonic time elapsed since the last confirmed heartbeat renewal or piggyback.
    pub fn time_since_last_heartbeat(&self) -> Option<Duration> {
        self.time_since_last_heartbeat
    }

    /// Monotonic time elapsed since the last confirmed checkpoint persistence.
    pub fn time_since_last_checkpoint(&self) -> Option<Duration> {
        self.time_since_last_checkpoint
    }

    /// Whether unsaved Deferred progress is waiting to flush.
    pub fn has_dirty_deferred(&self) -> bool {
        self.has_dirty_deferred
    }

    /// Number of consecutive errors observed on this lease.
    pub fn consecutive_errors(&self) -> u64 {
        self.consecutive_errors
    }

    /// Bounded summary of the most recent error on this lease, if any.
    pub fn last_error(&self) -> Option<&ChangeFeedLeaseFailureSummary> {
        self.last_error.as_ref()
    }

    pub(crate) fn from_driver(snap: DriverLeaseStatusSnapshot) -> Self {
        Self {
            lease_token: snap.lease_token,
            activity: ChangeFeedLeaseActivity::from_driver(snap.activity),
            activity_duration: snap.activity_duration,
            time_since_last_poll: snap.time_since_last_poll,
            time_since_last_heartbeat: snap.time_since_last_heartbeat,
            time_since_last_checkpoint: snap.time_since_last_checkpoint,
            has_dirty_deferred: snap.has_dirty_deferred,
            consecutive_errors: snap.consecutive_errors,
            last_error: snap
                .last_error
                .map(ChangeFeedLeaseFailureSummary::from_driver),
        }
    }
}

/// Non-blocking, zero-I/O per-worker health snapshot returned by
/// [`ChangeFeedProcessor::status()`](crate::change_feed::ChangeFeedProcessor::status).
#[derive(Clone, SafeDebug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChangeFeedProcessorStatus {
    workload_name: String,
    worker_name: String,
    container_rid: Option<String>,
    state: ChangeFeedProcessorState,
    config: ChangeFeedProcessorConfigSummary,
    owned_lease_count: usize,
    total_leases_seen: usize,
    buffered_batches: usize,
    active_handler_count: usize,
    observed_active_workers: usize,
    duplicate_worker_name_detected: bool,
    unowned_leases_due_to_max_cap: usize,
    dropped_notifications: u64,
    leases: Vec<ChangeFeedLeaseStatus>,
}

impl ChangeFeedProcessorStatus {
    /// Configured workload name.
    pub fn workload_name(&self) -> &str {
        &self.workload_name
    }

    /// Configured worker name.
    pub fn worker_name(&self) -> &str {
        &self.worker_name
    }

    /// Resolved monitored container RID, once bootstrapped.
    pub fn container_rid(&self) -> Option<&str> {
        self.container_rid.as_deref()
    }

    /// Current processor lifecycle state.
    pub fn state(&self) -> ChangeFeedProcessorState {
        self.state
    }

    /// Effective configuration summary.
    pub fn config(&self) -> &ChangeFeedProcessorConfigSummary {
        &self.config
    }

    /// Number of leases currently owned by this worker.
    pub fn owned_lease_count(&self) -> usize {
        self.owned_lease_count
    }

    /// Total number of leases observed in the most recent scan.
    pub fn total_leases_seen(&self) -> usize {
        self.total_leases_seen
    }

    /// Number of non-empty pages currently buffered awaiting host callback dispatch.
    pub fn buffered_batches(&self) -> usize {
        self.buffered_batches
    }

    /// Number of user callbacks currently executing concurrently across owned leases.
    pub fn active_handler_count(&self) -> usize {
        self.active_handler_count
    }

    /// Distinct active workers observed in the most recent scan (including self while running).
    pub fn observed_active_workers(&self) -> usize {
        self.observed_active_workers
    }

    /// Returns `true` if another live worker with the same `worker_name` was detected.
    pub fn duplicate_worker_name_detected(&self) -> bool {
        self.duplicate_worker_name_detected
    }

    /// Count of available leases left unowned on the last scan because `max_scale_count` was reached.
    pub fn unowned_leases_due_to_max_cap(&self) -> usize {
        self.unowned_leases_due_to_max_cap
    }

    /// Total number of notifications dropped due to a full ring buffer.
    pub fn dropped_notifications(&self) -> u64 {
        self.dropped_notifications
    }

    /// Per-lease diagnostic snapshots sorted by `lease_token`.
    pub fn leases(&self) -> &[ChangeFeedLeaseStatus] {
        &self.leases
    }

    pub(crate) fn from_driver(snap: DriverStatusSnapshot) -> Self {
        Self {
            workload_name: snap.workload_name,
            worker_name: snap.worker_name,
            container_rid: snap.container_rid,
            state: ChangeFeedProcessorState::from_driver(snap.state),
            config: ChangeFeedProcessorConfigSummary::from_driver(snap.config),
            owned_lease_count: snap.owned_lease_count,
            total_leases_seen: snap.total_leases_seen,
            buffered_batches: snap.buffered_batches,
            active_handler_count: snap.active_handler_count,
            observed_active_workers: snap.observed_active_workers,
            duplicate_worker_name_detected: snap.duplicate_worker_name_detected,
            unowned_leases_due_to_max_cap: snap.unowned_leases_due_to_max_cap,
            dropped_notifications: snap.dropped_notifications,
            leases: snap
                .leases
                .into_iter()
                .map(ChangeFeedLeaseStatus::from_driver)
                .collect(),
        }
    }
}
