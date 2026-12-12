// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Core driver primitives for the Cosmos DB Change Feed Processor.

pub(crate) mod balancer;
pub(crate) mod bootstrap;
pub(crate) mod config;
mod cosmos_lease_store;
#[cfg(test)]
mod dst;
pub(crate) mod lease_actor;
mod lease_store;
pub(crate) mod monitor;
pub(crate) mod poll_queue;
pub(crate) mod records;
pub(crate) mod retry;
pub(crate) mod source;
pub(crate) mod supervisor;

pub use config::{
    ChangeFeedCheckpointPolicy, ChangeFeedProcessorConfig, LeaseActivity, LeaseFailureSummary,
    LeaseStatusSnapshot, LeaseStoreKind, ProcessorConfigSummary, ProcessorNotification,
    ProcessorState, ProcessorStatusSnapshot, DEFAULT_DEFERRED_CHECKPOINT_INTERVAL,
    DEFAULT_FEED_POLL_DELAY, DEFAULT_LEASE_ACQUIRE_INTERVAL, DEFAULT_LEASE_EXPIRATION_INTERVAL,
    DEFAULT_LEASE_RENEW_INTERVAL, DEFAULT_MAX_ITEM_COUNT, DEFAULT_NOTIFICATION_CAPACITY,
    DEFAULT_POLLER_COUNT, MIN_LEASE_ACQUIRE_INTERVAL, MIN_LEASE_RENEW_INTERVAL,
};
pub use cosmos_lease_store::{CosmosDbLeaseStore, LeaseDiagnosticsObserver};
pub use lease_store::{
    ChangeFeedLeaseStore, ConditionalOutcome, CreateOutcome, LeaseStoreContext, LeaseStoreError,
    LeaseStoreListPage, LeaseStoreRecord,
};
pub use monitor::{
    DriverLagEstimate, DriverLeaseState, DriverPartitionLag, DriverProcessorMonitor,
};
pub use poll_queue::{BatchAckHandle, ReadyBatch};
pub use records::ChangeFeedProcessorMode;
pub use source::{ChangeFeedPage, ChangeFeedSource};
pub use supervisor::DriverProcessorRuntime;
