// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Core driver primitives for the Cosmos DB Change Feed Processor.

pub(crate) mod bootstrap;
mod cosmos_lease_store;
mod lease_store;
pub(crate) mod records;
pub(crate) mod retry;

pub use cosmos_lease_store::CosmosDbLeaseStore;
pub use lease_store::{
    ChangeFeedLeaseStore, ConditionalOutcome, CreateOutcome, LeaseStoreContext, LeaseStoreError,
    LeaseStoreListPage, LeaseStoreRecord,
};
pub use records::ChangeFeedProcessorMode;
