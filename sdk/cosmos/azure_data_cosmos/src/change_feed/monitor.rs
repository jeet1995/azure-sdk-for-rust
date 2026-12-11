// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! SDK-owned read-only [`ChangeFeedProcessorMonitor`] for inspecting whole-workload
//! lease state (`leases()`, zero source RUs) and estimating per-partition `u64`
//! GLSN lag (`estimate_lag()`).
//!
//! Implements Spec 0034 §3.
//!
//! # Layout
//!
//! 1. Public snapshot types (`ChangeFeedLeaseState`, `ChangeFeedPartitionLag`, `ChangeFeedLagEstimate`)
//! 2. `ChangeFeedProcessorMonitor`

use crate::{
    change_feed::{
        lease_store::{resolve_driver_lease_store, LeaseStoreOptions},
        observing_source::ObservingChangeFeedSource,
        status::mode_to_driver,
    },
    clients::ContainerClient,
    options::ChangeFeedMode,
};
use azure_core::fmt::SafeDebug;
use azure_data_cosmos_driver::change_feed::processor::{
    DriverLagEstimate, DriverLeaseState, DriverPartitionLag, DriverProcessorMonitor,
};
use std::sync::Arc;
use time::OffsetDateTime;

// =============================================================================
// 1. Public Snapshot Types
// =============================================================================

/// Zero-source-RU per-lease ownership and freshness snapshot returned by
/// [`ChangeFeedProcessorMonitor::leases`] and embedded in [`ChangeFeedPartitionLag`].
#[derive(Clone, SafeDebug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChangeFeedLeaseState {
    lease_token: String,
    owner: Option<String>,
    last_heartbeat_at: Option<OffsetDateTime>,
    processed_at: Option<OffsetDateTime>,
    has_checkpoint: bool,
}

impl ChangeFeedLeaseState {
    /// Canonical lease token (`<min>-<max>`).
    pub fn lease_token(&self) -> &str {
        &self.lease_token
    }

    /// Worker name currently owning this lease, if any.
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// Informational UTC timestamp of the last recorded heartbeat renewal, if any.
    pub fn last_heartbeat_at(&self) -> Option<OffsetDateTime> {
        self.last_heartbeat_at
    }

    /// Informational UTC timestamp of the last persisted checkpoint, if any.
    pub fn processed_at(&self) -> Option<OffsetDateTime> {
        self.processed_at
    }

    /// Returns `true` when this lease carries a persisted continuation token.
    pub fn has_checkpoint(&self) -> bool {
        self.has_checkpoint
    }

    pub(crate) fn from_driver(state: DriverLeaseState) -> Self {
        Self {
            lease_token: state.lease_token,
            owner: state.owner,
            last_heartbeat_at: state.last_heartbeat_at,
            processed_at: state.processed_at,
            has_checkpoint: state.has_checkpoint,
        }
    }
}

/// Per-partition lag snapshot combining lease ownership state with estimated lag.
#[derive(Clone, SafeDebug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChangeFeedPartitionLag {
    lease: ChangeFeedLeaseState,
    estimated_lag: u64,
}

impl ChangeFeedPartitionLag {
    /// Ownership and freshness snapshot for this partition's lease.
    pub fn lease(&self) -> &ChangeFeedLeaseState {
        &self.lease
    }

    /// Estimated number of pending items for this partition (`0` when caught up).
    pub fn estimated_lag(&self) -> u64 {
        self.estimated_lag
    }

    pub(crate) fn from_driver(part: DriverPartitionLag) -> Self {
        Self {
            lease: ChangeFeedLeaseState::from_driver(part.lease),
            estimated_lag: part.estimated_lag,
        }
    }
}

/// Whole-workload lag snapshot returned by [`ChangeFeedProcessorMonitor::estimate_lag`].
#[derive(Clone, SafeDebug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChangeFeedLagEstimate {
    total_estimated_lag: u64,
    partitions: Vec<ChangeFeedPartitionLag>,
}

impl ChangeFeedLagEstimate {
    /// Saturating aggregate estimated lag across all partitions.
    pub fn total_estimated_lag(&self) -> u64 {
        self.total_estimated_lag
    }

    /// Per-partition lag entries sorted ascending by `lease_token`.
    pub fn partitions(&self) -> &[ChangeFeedPartitionLag] {
        &self.partitions
    }

    pub(crate) fn from_driver(est: DriverLagEstimate) -> Self {
        Self {
            total_estimated_lag: est.total_estimated_lag,
            partitions: est
                .partitions
                .into_iter()
                .map(ChangeFeedPartitionLag::from_driver)
                .collect(),
        }
    }
}

// =============================================================================
// 2. ChangeFeedProcessorMonitor
// =============================================================================

/// Read-only whole-workload monitoring handle (Hop 1 of live-site triage).
///
/// Only invokes read-only lease store operations (`validate`, `read`, `list`),
/// allowing monitoring and autoscaler pods to run with read-only RBAC.
#[derive(Clone, SafeDebug)]
pub struct ChangeFeedProcessorMonitor {
    inner: DriverProcessorMonitor,
}

impl ChangeFeedProcessorMonitor {
    /// Creates a new read-only monitor for a Change Feed Processor workload.
    ///
    /// Validates `workload_name` locally without performing network I/O.
    pub fn new(
        monitored_container: ContainerClient,
        lease_store: LeaseStoreOptions,
        workload_name: impl Into<String>,
        mode: ChangeFeedMode,
    ) -> crate::Result<Self> {
        let (driver_store, _) = resolve_driver_lease_store(&lease_store);
        let container_ref = monitored_container.container_reference().clone();
        let driver = Arc::clone(&monitored_container.client_context().driver);
        let source = ObservingChangeFeedSource::new(
            &monitored_container,
            "change_feed_monitor_estimate_lag",
        );

        let inner = DriverProcessorMonitor::for_cosmos_driver_with_source(
            container_ref,
            workload_name,
            mode_to_driver(mode),
            driver_store,
            driver,
            source,
        )?;
        Ok(Self { inner })
    }

    /// Lists all workload leases using **zero source-container HTTP requests**
    /// (`0` source RUs).
    ///
    /// Returns an empty `Vec` if the workload has not been initialized yet.
    /// Safe to run even during a source-container `429` storm.
    pub async fn leases(&self) -> crate::Result<Vec<ChangeFeedLeaseState>> {
        let states = self.inner.leases().await?;
        Ok(states
            .into_iter()
            .map(ChangeFeedLeaseState::from_driver)
            .collect())
    }

    /// Estimates per-partition and saturating aggregate lag across the workload.
    ///
    /// Returns `total_estimated_lag() == 0` with an empty `partitions()` slice
    /// if the workload has not been initialized yet.
    pub async fn estimate_lag(&self) -> crate::Result<ChangeFeedLagEstimate> {
        let est = self.inner.estimate_lag().await?;
        Ok(ChangeFeedLagEstimate::from_driver(est))
    }
}
