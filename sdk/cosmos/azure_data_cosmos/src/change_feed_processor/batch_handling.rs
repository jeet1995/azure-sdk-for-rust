// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! SDK-owned Change Feed Processor checkpoint policy and callback context types.

use crate::{diagnostics::DiagnosticsContext, options::ChangeFeedMode};
use azure_core::fmt::SafeDebug;
use azure_data_cosmos_driver::change_feed::processor::{
    ChangeFeedCheckpointPolicy as DriverCheckpointPolicy,
    ChangeFeedProcessorMode as DriverFeedMode, DEFAULT_DEFERRED_CHECKPOINT_INTERVAL,
};
use std::{sync::Arc, time::Duration};

/// Controls when accepted change feed progress flushes to the lease store.
#[derive(Clone, Copy, SafeDebug, PartialEq, Eq)]
#[safe(true)]
#[non_exhaustive]
pub enum ChangeFeedCheckpointPolicy {
    /// Persists `continuation_token` and `processed_at` on every accepted batch.
    Eager,
    /// Saves the first position immediately and buffers later progress until
    /// the interval elapses. Stopping discards pending progress without a flush.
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

/// Metadata for one invocation of a change feed handler.
///
/// Exposes the canonical lease token and source-read diagnostics only; it does
/// not grant lease ownership or permission to save checkpoints.
#[derive(Clone, SafeDebug)]
pub struct ChangeFeedHandlerContext {
    lease_token: String,
    diagnostics: Arc<DiagnosticsContext>,
}

impl ChangeFeedHandlerContext {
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
