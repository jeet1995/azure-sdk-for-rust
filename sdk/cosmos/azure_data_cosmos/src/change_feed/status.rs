// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! SDK-owned Change Feed Processor checkpoint policy and callback context types.
//!
//! Implements Spec 0034: Change feed processor.
//!
//! # Layout
//!
//! 1. `ChangeFeedCheckpointPolicy`
//! 2. `ChangeFeedProcessorContext`

use crate::{diagnostics::DiagnosticsContext, options::ChangeFeedMode};
use azure_core::fmt::SafeDebug;
use azure_data_cosmos_driver::change_feed::processor::{
    ChangeFeedCheckpointPolicy as DriverCheckpointPolicy,
    ChangeFeedProcessorMode as DriverFeedMode, DEFAULT_DEFERRED_CHECKPOINT_INTERVAL,
};
use std::{sync::Arc, time::Duration};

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
}

pub(crate) fn mode_to_driver(mode: ChangeFeedMode) -> DriverFeedMode {
    match mode {
        ChangeFeedMode::LatestVersion => DriverFeedMode::LatestVersion,
        ChangeFeedMode::AllVersionsAndDeletes => DriverFeedMode::AllVersionsAndDeletes,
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
