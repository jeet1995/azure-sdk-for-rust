// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Unstable Change Feed Processor and read-only workload monitor APIs.
//!
//! Enable the off-by-default `unstable_change_feed_processor` feature on
//! `azure_data_cosmos` to use these APIs.

mod alert;
mod batch_handling;
mod change_feed_diagnostics;
mod lease_store;
mod processor;
mod workload_monitor;

pub use alert::ChangeFeedProcessorAlert;
pub use batch_handling::{ChangeFeedCheckpointPolicy, ChangeFeedHandlerContext};
pub use lease_store::{
    ChangeFeedLeaseStore, CreateOutcome, DeleteCondition, LeaseStoreContext, LeaseStoreError,
    LeaseStoreListPage, LeaseStoreOptions, LeaseStoreRecord, LeaseStoreRecordKey, ReplaceOutcome,
};
pub use processor::{ChangeFeedProcessor, ChangeFeedProcessorBuilder};
pub use workload_monitor::{
    ChangeFeedLagEstimate, ChangeFeedLeaseState, ChangeFeedPartitionLag, ChangeFeedProcessorMonitor,
};
