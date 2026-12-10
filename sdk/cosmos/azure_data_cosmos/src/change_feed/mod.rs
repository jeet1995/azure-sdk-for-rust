// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Unstable Change Feed Processor and read-only workload monitor APIs.
//!
//! Enable the off-by-default `unstable_change_feed_processor` feature on
//! `azure_data_cosmos` to use these APIs.

mod lease_store;
mod monitor;
mod observing_source;
mod processor;
mod status;

pub use lease_store::{
    ChangeFeedLeaseStore, ConditionalOutcome, CosmosDbLeaseStore, CreateOutcome, LeaseStoreContext,
    LeaseStoreError, LeaseStoreListPage, LeaseStoreOptions, LeaseStoreRecord,
};
pub use monitor::{
    ChangeFeedLagEstimate, ChangeFeedLeaseState, ChangeFeedPartitionLag, ChangeFeedProcessorMonitor,
};
pub use processor::{ChangeFeedProcessor, ChangeFeedProcessorBuilder};
pub use status::{
    ChangeFeedCheckpointPolicy, ChangeFeedLeaseActivity, ChangeFeedLeaseFailureSummary,
    ChangeFeedLeaseStatus, ChangeFeedLeaseStoreKind, ChangeFeedProcessorConfigSummary,
    ChangeFeedProcessorContext, ChangeFeedProcessorState, ChangeFeedProcessorStatus,
};
