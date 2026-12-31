// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Persisted coordination record schema, canonical lease IDs, and fail-fast validation.

use crate::{
    change_feed::processor::lease_store::LeaseStoreRecord,
    error::{status_codes, CosmosError, CosmosStatus},
    models::{effective_partition_key::EffectivePartitionKey, FeedRange},
};
use azure_core::{fmt::SafeDebug, http::StatusCode};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// Document ID for the workload initialization marker record.
pub(crate) const INFO_RECORD_ID: &str = ".info";

/// Document ID for the bootstrap exclusivity lock record.
pub(crate) const LOCK_RECORD_ID: &str = ".lock";

/// Maximum UTF-8 byte length permitted for `workload_name`.
pub(crate) const MAX_WORKLOAD_NAME_BYTES: usize = 512;

/// Change feed mode processed by a Change Feed Processor workload.
#[derive(Clone, Copy, SafeDebug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[safe(true)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ChangeFeedProcessorMode {
    /// Incremental change feed returning the latest version of created/updated items.
    LatestVersion,
    /// Full-fidelity change feed returning all intermediate versions and deletes.
    AllVersionsAndDeletes,
}

impl ChangeFeedProcessorMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::LatestVersion => "latest_version",
            Self::AllVersionsAndDeletes => "all_versions_and_deletes",
        }
    }
}

pub(crate) fn bad_request(message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::BadRequest))
        .with_message(message.into())
        .build()
}

/// Validates `workload_name` locally with zero I/O.
pub(crate) fn validate_workload_name(name: &str) -> crate::error::Result<()> {
    if name.trim().is_empty() || name.trim() != name {
        return Err(bad_request(
            "workload_name must be non-blank without leading or trailing whitespace",
        ));
    }
    if name.len() > MAX_WORKLOAD_NAME_BYTES {
        return Err(bad_request(format!(
            "workload_name length ({} bytes) exceeds maximum of {MAX_WORKLOAD_NAME_BYTES} bytes",
            name.len()
        )));
    }
    if let Some(ch) = name
        .chars()
        .find(|c| c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | ':'))
    {
        return Err(bad_request(format!(
            "workload_name contains disallowed character {ch:?}"
        )));
    }
    Ok(())
}

/// Validates `worker_name` locally with zero I/O.
pub(crate) fn validate_worker_name(name: &str) -> crate::error::Result<()> {
    if name.trim().is_empty() {
        return Err(bad_request("worker_name must be non-blank"));
    }
    Ok(())
}

/// Stable logical identity of one Change Feed Processor workload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkloadIdentity {
    pub workload_name: String,
    pub account_id: String,
    pub feed_database_rid: String,
    pub feed_container_rid: String,
}

impl WorkloadIdentity {
    /// Builds the lease-store `workload_key` shared by all workers of this workload.
    ///
    /// Neither lowercase `AccountProperties.id` nor canonical Cosmos RIDs
    /// contain `_`, `/`, `\`, `?`, `#`, or `:`.
    pub(crate) fn workload_key(&self) -> String {
        format!(
            "{}_{}_{}_{}",
            self.workload_name, self.account_id, self.feed_database_rid, self.feed_container_rid
        )
    }
}

/// Computes the canonical lease document ID `<min>-<max>` using
/// [`EffectivePartitionKey::to_canonical_hex`] so padded and trimmed EPK bounds
/// produce identical IDs.
pub(crate) fn canonical_lease_id(feed_range: &FeedRange) -> String {
    format!(
        "{}-{}",
        feed_range.min_inclusive().to_canonical_hex(),
        feed_range.max_exclusive().to_canonical_hex()
    )
}

pub(crate) fn invalid_record(message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
        .with_message(message.into())
        .build()
}

#[derive(Clone)]
pub(super) struct Checkpoint {
    pub continuation_token: String,
    pub processed_at: Option<OffsetDateTime>,
}

#[derive(Clone)]
pub(super) struct DurableCheckpoint(Checkpoint);

impl DurableCheckpoint {
    pub(super) fn position(&self) -> &Checkpoint {
        &self.0
    }

    pub(super) fn into_position(self) -> Checkpoint {
        self.0
    }

    #[cfg(test)]
    pub(super) fn for_test(position: Checkpoint) -> Self {
        Self(position)
    }
}

pub(super) struct ObservedLease {
    pub lease: Lease,
    pub concurrency_token: String,
}

impl ObservedLease {
    pub(super) fn parse(
        record: LeaseStoreRecord,
        mode: ChangeFeedProcessorMode,
    ) -> crate::error::Result<Option<Self>> {
        match parse_coordination_record(&record, mode)? {
            CoordinationRecord::Lease(lease) => Ok(Some(Self {
                lease,
                concurrency_token: record.concurrency_token,
            })),
            _ => Ok(None),
        }
    }

    pub(super) fn confirm_replace(
        mut self,
        token: String,
        candidate: Option<Checkpoint>,
    ) -> crate::error::Result<Lease> {
        if token.trim().is_empty() || token == self.concurrency_token {
            return Err(invalid_record("replace did not return a fresh OCC token"));
        }
        if let Some(position) = candidate {
            self.lease.checkpoint = Some(DurableCheckpoint(position));
        }
        Ok(self.lease)
    }
}

pub(super) struct Lease {
    pub id: String,
    pub feed_range: FeedRange,
    pub owner: Option<String>,
    pub last_heartbeat_at: Option<OffsetDateTime>,
    pub checkpoint: Option<DurableCheckpoint>,
}

#[derive(Serialize, Deserialize)]
struct Marker {
    feed_mode: ChangeFeedProcessorMode,
}

#[derive(Serialize, Deserialize)]
struct BootstrapLock {
    feed_mode: ChangeFeedProcessorMode,
    worker_name: String,
    #[serde(with = "time::serde::rfc3339")]
    last_heartbeat_at: OffsetDateTime,
}

#[derive(Serialize, Deserialize)]
struct Bounds {
    min: String,
    max: String,
}

#[derive(Serialize, Deserialize)]
struct LeaseDocument {
    feed_mode: ChangeFeedProcessorMode,
    feed_range: Bounds,
    owner: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    last_heartbeat_at: Option<OffsetDateTime>,
    continuation_token: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    processed_at: Option<OffsetDateTime>,
}

fn encode(value: &impl Serialize) -> crate::error::Result<Vec<u8>> {
    serde_json::to_vec(value)
        .map_err(|err| invalid_record(format!("cannot encode lease record: {err}")))
}

pub(super) fn info_payload(feed_mode: ChangeFeedProcessorMode) -> crate::error::Result<Vec<u8>> {
    encode(&Marker { feed_mode })
}

pub(super) fn bootstrap_lock_payload(
    feed_mode: ChangeFeedProcessorMode,
    worker_name: &str,
    last_heartbeat_at: OffsetDateTime,
) -> crate::error::Result<Vec<u8>> {
    encode(&BootstrapLock {
        feed_mode,
        worker_name: worker_name.to_owned(),
        last_heartbeat_at,
    })
}

impl Lease {
    pub(super) fn initial(feed_range: FeedRange) -> Self {
        Self {
            id: canonical_lease_id(&feed_range),
            feed_range,
            owner: None,
            last_heartbeat_at: None,
            checkpoint: None,
        }
    }

    pub(super) fn payload(
        &self,
        feed_mode: ChangeFeedProcessorMode,
        candidate: Option<&Checkpoint>,
    ) -> crate::error::Result<Vec<u8>> {
        let position = candidate.or_else(|| self.checkpoint.as_ref().map(|saved| &saved.0));
        encode(&LeaseDocument {
            feed_mode,
            feed_range: Bounds {
                min: self.feed_range.min_inclusive().to_canonical_hex(),
                max: self.feed_range.max_exclusive().to_canonical_hex(),
            },
            owner: self.owner.clone(),
            last_heartbeat_at: self.last_heartbeat_at,
            continuation_token: position.map(|p| p.continuation_token.clone()),
            processed_at: position.and_then(|p| p.processed_at),
        })
    }
}

pub(super) enum CoordinationRecord {
    Info,
    BootstrapLock,
    Lease(Lease),
}

pub(super) fn parse_coordination_record(
    record: &LeaseStoreRecord,
    mode: ChangeFeedProcessorMode,
) -> crate::error::Result<CoordinationRecord> {
    if record.concurrency_token.trim().is_empty() {
        return Err(invalid_record("missing lease concurrency token"));
    }
    let invalid = |_| invalid_record(format!("invalid coordination record '{}'", record.id));
    let (feed_mode, parsed) = match record.id.as_str() {
        INFO_RECORD_ID => {
            let marker: Marker = serde_json::from_slice(&record.payload).map_err(invalid)?;
            (marker.feed_mode, CoordinationRecord::Info)
        }
        LOCK_RECORD_ID => {
            let lock: BootstrapLock = serde_json::from_slice(&record.payload).map_err(invalid)?;
            validate_worker_name(&lock.worker_name)?;
            (lock.feed_mode, CoordinationRecord::BootstrapLock)
        }
        _ => {
            let doc: LeaseDocument = serde_json::from_slice(&record.payload).map_err(invalid)?;
            let min = EffectivePartitionKey::try_from(doc.feed_range.min.as_str())?;
            let max = EffectivePartitionKey::try_from(doc.feed_range.max.as_str())?;
            if min >= max || max > EffectivePartitionKey::MAX {
                return Err(invalid_record("invalid processing lease range"));
            }
            let feed_range = FeedRange::new(min, max)?;
            if canonical_lease_id(&feed_range) != record.id {
                return Err(invalid_record("lease ID does not match range"));
            }
            if let Some(owner) = &doc.owner {
                validate_worker_name(owner)?;
                if doc.last_heartbeat_at.is_none() {
                    return Err(invalid_record("owned lease requires a heartbeat"));
                }
            }
            if doc
                .continuation_token
                .as_ref()
                .is_some_and(|token| token.trim().is_empty())
            {
                return Err(invalid_record("blank lease continuation"));
            }
            let checkpoint = doc.continuation_token.map(|continuation_token| {
                DurableCheckpoint(Checkpoint {
                    continuation_token,
                    processed_at: doc.processed_at,
                })
            });
            (
                doc.feed_mode,
                CoordinationRecord::Lease(Lease {
                    id: record.id.clone(),
                    feed_range,
                    owner: doc.owner,
                    last_heartbeat_at: doc.last_heartbeat_at,
                    checkpoint,
                }),
            )
        }
    };
    if feed_mode != mode {
        return Err(bad_request(
            "stored change feed mode does not match workload",
        ));
    }
    Ok(parsed)
}
