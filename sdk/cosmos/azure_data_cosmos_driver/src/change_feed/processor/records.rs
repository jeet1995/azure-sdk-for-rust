// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Persisted coordination record schema, canonical lease IDs, and fail-fast validation.

use crate::{
    change_feed::processor::lease_store::LeaseStoreRecord,
    error::{CosmosError, CosmosStatus},
    models::{effective_partition_key::EffectivePartitionKey, FeedRange},
};
use azure_core::{fmt::SafeDebug, http::StatusCode};
use serde::{Deserialize, Serialize};
use time::{format_description::well_known::Rfc3339, OffsetDateTime, UtcOffset};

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

/// Formats an informational UTC timestamp as strict RFC 3339.
pub(crate) fn format_rfc3339_utc(timestamp: OffsetDateTime) -> String {
    timestamp
        .to_offset(UtcOffset::UTC)
        .format(&Rfc3339)
        .expect("RFC 3339 formatting of a valid OffsetDateTime cannot fail")
}

/// Validates strict RFC 3339 syntax on persisted informational timestamps.
pub(crate) fn parse_rfc3339_utc(value: &str) -> crate::error::Result<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339)
        .map_err(|err| bad_request(format!("malformed RFC 3339 timestamp '{value}': {err}")))
}

/// Persisted `.info` workload initialization record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InfoRecord {
    pub id: String,
    pub workload_identity: WorkloadIdentity,
    pub feed_mode: ChangeFeedProcessorMode,
}

/// Persisted `.lock` bootstrap exclusivity record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InitializationClaimRecord {
    pub id: String,
    pub workload_identity: WorkloadIdentity,
    pub feed_mode: ChangeFeedProcessorMode,
    pub worker_name: String,
    pub last_heartbeat_at: String,
}

/// Persisted `<min>-<max>` partition lease record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LeaseDocument {
    pub id: String,
    pub workload_identity: WorkloadIdentity,
    pub feed_mode: ChangeFeedProcessorMode,
    pub feed_range: FeedRange,
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub splitting: bool,
    pub continuation_token: Option<String>,
    pub last_heartbeat_at: Option<String>,
    pub processed_at: Option<String>,
}

/// Tagged union of all coordination record types stored under one `workload_key`.
///
/// Unknown JSON fields are ignored on read for rolling-upgrade compatibility,
/// while unknown `record_type` tags fail closed with `400 BadRequest`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "record_type", rename_all = "snake_case")]
pub(crate) enum CoordinationRecord {
    Info(InfoRecord),
    InitializationClaim(InitializationClaimRecord),
    Lease(LeaseDocument),
}

impl CoordinationRecord {
    pub(crate) fn to_json_bytes(&self) -> crate::error::Result<Vec<u8>> {
        serde_json::to_vec(self)
            .map_err(|err| bad_request(format!("failed to serialize coordination record: {err}")))
    }
}

/// Deserializes and strictly validates a raw [`LeaseStoreRecord`] against the
/// expected workload identity and feed mode.
pub(crate) fn parse_coordination_record(
    record: &LeaseStoreRecord,
    expected_identity: &WorkloadIdentity,
    expected_mode: ChangeFeedProcessorMode,
) -> crate::error::Result<CoordinationRecord> {
    if record.concurrency_token.trim().is_empty() {
        return Err(bad_request(format!(
            "coordination record '{}' has a blank concurrency_token",
            record.id
        )));
    }

    let parsed: CoordinationRecord = serde_json::from_slice(&record.payload).map_err(|err| {
        bad_request(format!(
            "coordination record '{}' has invalid JSON or unknown record_type: {err}",
            record.id
        ))
    })?;

    match &parsed {
        CoordinationRecord::Info(info) => {
            validate_common(
                &record.id,
                &info.id,
                Some(INFO_RECORD_ID),
                &info.workload_identity,
                info.feed_mode,
                expected_identity,
                expected_mode,
            )?;
        }
        CoordinationRecord::InitializationClaim(claim) => {
            validate_common(
                &record.id,
                &claim.id,
                Some(LOCK_RECORD_ID),
                &claim.workload_identity,
                claim.feed_mode,
                expected_identity,
                expected_mode,
            )?;
            validate_worker_name(&claim.worker_name)?;
            parse_rfc3339_utc(&claim.last_heartbeat_at)?;
        }
        CoordinationRecord::Lease(lease) => {
            validate_common(
                &record.id,
                &lease.id,
                None,
                &lease.workload_identity,
                lease.feed_mode,
                expected_identity,
                expected_mode,
            )?;
            if lease.feed_range.min_inclusive() >= lease.feed_range.max_exclusive() {
                return Err(bad_request(format!(
                    "lease '{}' has empty or inverted feed_range",
                    lease.id
                )));
            }
            if lease.feed_range.max_exclusive() > &EffectivePartitionKey::MAX {
                return Err(bad_request(format!(
                    "lease '{}' has feed_range max_exclusive exceeding EffectivePartitionKey::MAX",
                    lease.id
                )));
            }
            let expected_id = canonical_lease_id(&lease.feed_range);
            if lease.id != expected_id {
                return Err(bad_request(format!(
                    "lease id '{}' does not match canonical feed_range id '{expected_id}'",
                    lease.id
                )));
            }
            if let Some(owner) = &lease.owner {
                if owner.trim().is_empty() {
                    return Err(bad_request(format!(
                        "lease '{}' has a blank owner string",
                        lease.id
                    )));
                }
                if lease.last_heartbeat_at.is_none() {
                    return Err(bad_request(format!(
                        "lease '{}' has owner '{owner}' without required last_heartbeat_at",
                        lease.id
                    )));
                }
            }
            if let Some(instance_id) = &lease.owner_instance_id {
                if instance_id.trim().is_empty() {
                    return Err(bad_request(format!(
                        "lease '{}' has a blank owner_instance_id string",
                        lease.id
                    )));
                }
            }
            if let Some(ts) = &lease.last_heartbeat_at {
                parse_rfc3339_utc(ts)?;
            }
            if let Some(ts) = &lease.processed_at {
                parse_rfc3339_utc(ts)?;
            }
        }
    }

    Ok(parsed)
}

fn validate_common(
    store_record_id: &str,
    body_id: &str,
    required_fixed_id: Option<&str>,
    identity: &WorkloadIdentity,
    mode: ChangeFeedProcessorMode,
    expected_identity: &WorkloadIdentity,
    expected_mode: ChangeFeedProcessorMode,
) -> crate::error::Result<()> {
    if body_id != store_record_id {
        return Err(bad_request(format!(
            "coordination record id mismatch: store id '{store_record_id}' != body id '{body_id}'"
        )));
    }
    if let Some(fixed) = required_fixed_id {
        if body_id != fixed {
            return Err(bad_request(format!(
                "coordination record id '{body_id}' does not match required id '{fixed}'"
            )));
        }
    }
    if identity != expected_identity {
        return Err(bad_request(format!(
            "coordination record '{body_id}' workload_identity does not match active workload"
        )));
    }
    if mode != expected_mode {
        return Err(bad_request(format!(
            "coordination record '{body_id}' feed_mode '{mode:?}' does not match active mode '{expected_mode:?}'"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        canonical_lease_id, parse_coordination_record, validate_workload_name,
        ChangeFeedProcessorMode, CoordinationRecord, InfoRecord, InitializationClaimRecord,
        LeaseDocument, WorkloadIdentity, INFO_RECORD_ID, LOCK_RECORD_ID, MAX_WORKLOAD_NAME_BYTES,
    };
    use crate::{
        change_feed::processor::lease_store::LeaseStoreRecord,
        models::{effective_partition_key::EffectivePartitionKey, FeedRange},
    };
    use azure_core::http::StatusCode;

    fn sample_identity() -> WorkloadIdentity {
        WorkloadIdentity {
            workload_name: "orders.v1".to_owned(),
            account_id: "myaccount".to_owned(),
            feed_database_rid: "dbRidAA==".to_owned(),
            feed_container_rid: "collRid-1==".to_owned(),
        }
    }

    // U-CFG-03: Canonical lease IDs strip trailing 00 padding so padded and trimmed
    // EPK bounds produce identical IDs.
    #[test]
    fn canonical_lease_id_matches_padded_and_trimmed_epk_bounds() {
        let trimmed_left = FeedRange::new(
            EffectivePartitionKey::try_from("").unwrap(),
            EffectivePartitionKey::try_from("80").unwrap(),
        )
        .unwrap();
        let padded_left = FeedRange::new(
            EffectivePartitionKey::try_from("00").unwrap(),
            EffectivePartitionKey::try_from("8000").unwrap(),
        )
        .unwrap();
        assert_eq!(canonical_lease_id(&trimmed_left), "-80");
        assert_eq!(
            canonical_lease_id(&trimmed_left),
            canonical_lease_id(&padded_left)
        );

        let trimmed_right = FeedRange::new(
            EffectivePartitionKey::try_from("80").unwrap(),
            EffectivePartitionKey::try_from("FF").unwrap(),
        )
        .unwrap();
        let padded_right = FeedRange::new(
            EffectivePartitionKey::try_from("800000").unwrap(),
            EffectivePartitionKey::try_from("FF").unwrap(),
        )
        .unwrap();
        assert_eq!(canonical_lease_id(&trimmed_right), "80-FF");
        assert_eq!(
            canonical_lease_id(&trimmed_right),
            canonical_lease_id(&padded_right)
        );
    }

    // U-CFG-04: Unknown JSON fields are ignored (rolling-upgrade safe); unknown record_type,
    // blank concurrency_token, and malformed RFC 3339 timestamps fail closed with 400 BadRequest.
    #[test]
    fn coordination_record_ignores_unknown_fields_and_fails_closed_on_invalid_data() {
        let id = sample_identity();
        let mode = ChangeFeedProcessorMode::LatestVersion;

        // 1. Unknown extra fields in .info, .lock, and lease are ignored cleanly.
        let info_json = serde_json::json!({
            "id": INFO_RECORD_ID,
            "record_type": "info",
            "workload_identity": &id,
            "feed_mode": "latest_version",
            "future_rollout_flag": true
        });
        let info_rec = LeaseStoreRecord::new(INFO_RECORD_ID, "etag-1", info_json.to_string());
        assert_eq!(
            parse_coordination_record(&info_rec, &id, mode).unwrap(),
            CoordinationRecord::Info(InfoRecord {
                id: INFO_RECORD_ID.to_owned(),
                workload_identity: id.clone(),
                feed_mode: mode,
            })
        );

        let lock_json = serde_json::json!({
            "id": LOCK_RECORD_ID,
            "record_type": "initialization_claim",
            "workload_identity": &id,
            "feed_mode": "latest_version",
            "worker_name": "worker-1",
            "last_heartbeat_at": "2026-12-09T20:00:00Z",
            "extra_v2_field": { "nested": 42 }
        });
        let lock_rec = LeaseStoreRecord::new(LOCK_RECORD_ID, "etag-2", lock_json.to_string());
        assert_eq!(
            parse_coordination_record(&lock_rec, &id, mode).unwrap(),
            CoordinationRecord::InitializationClaim(InitializationClaimRecord {
                id: LOCK_RECORD_ID.to_owned(),
                workload_identity: id.clone(),
                feed_mode: mode,
                worker_name: "worker-1".to_owned(),
                last_heartbeat_at: "2026-12-09T20:00:00Z".to_owned(),
            })
        );

        let range = FeedRange::full();
        let lease_id = canonical_lease_id(&range);
        let lease_json = serde_json::json!({
            "id": &lease_id,
            "record_type": "lease",
            "workload_identity": &id,
            "feed_mode": "latest_version",
            "feed_range": &range,
            "owner": "worker-1",
            "continuation_token": "tok-1",
            "last_heartbeat_at": "2026-12-09T20:00:00Z",
            "processed_at": "2026-12-09T19:59:55Z",
            "future_rebalance_weight": 7
        });
        let lease_rec = LeaseStoreRecord::new(&lease_id, "etag-3", lease_json.to_string());
        assert_eq!(
            parse_coordination_record(&lease_rec, &id, mode).unwrap(),
            CoordinationRecord::Lease(LeaseDocument {
                id: lease_id.clone(),
                workload_identity: id.clone(),
                feed_mode: mode,
                feed_range: range.clone(),
                owner: Some("worker-1".to_owned()),
                owner_instance_id: None,
                splitting: false,
                continuation_token: Some("tok-1".to_owned()),
                last_heartbeat_at: Some("2026-12-09T20:00:00Z".to_owned()),
                processed_at: Some("2026-12-09T19:59:55Z".to_owned()),
            })
        );

        // 2. Unknown record_type fails closed with 400 BadRequest.
        let unknown_type = serde_json::json!({
            "id": ".mystery",
            "record_type": "split_journal_v9",
            "workload_identity": &id,
            "feed_mode": "latest_version"
        });
        let err = parse_coordination_record(
            &LeaseStoreRecord::new(".mystery", "etag-x", unknown_type.to_string()),
            &id,
            mode,
        )
        .unwrap_err();
        assert_eq!(err.status().status_code(), StatusCode::BadRequest);

        // 3. Blank concurrency_token fails closed with 400 BadRequest.
        let err = parse_coordination_record(
            &LeaseStoreRecord::new(INFO_RECORD_ID, "   ", info_json.to_string()),
            &id,
            mode,
        )
        .unwrap_err();
        assert_eq!(err.status().status_code(), StatusCode::BadRequest);

        // 4. Malformed RFC 3339 timestamp fails closed with 400 BadRequest.
        let bad_ts_lease = serde_json::json!({
            "id": &lease_id,
            "record_type": "lease",
            "workload_identity": &id,
            "feed_mode": "latest_version",
            "feed_range": &range,
            "owner": "worker-1",
            "continuation_token": null,
            "last_heartbeat_at": "not-a-timestamp",
            "processed_at": null
        });
        let err = parse_coordination_record(
            &LeaseStoreRecord::new(&lease_id, "etag-4", bad_ts_lease.to_string()),
            &id,
            mode,
        )
        .unwrap_err();
        assert_eq!(err.status().status_code(), StatusCode::BadRequest);

        // 5. Non-null owner without last_heartbeat_at fails closed with 400 BadRequest.
        let owner_no_hb = serde_json::json!({
            "id": &lease_id,
            "record_type": "lease",
            "workload_identity": &id,
            "feed_mode": "latest_version",
            "feed_range": &range,
            "owner": "worker-1",
            "continuation_token": null,
            "last_heartbeat_at": null,
            "processed_at": null
        });
        let err = parse_coordination_record(
            &LeaseStoreRecord::new(&lease_id, "etag-5", owner_no_hb.to_string()),
            &id,
            mode,
        )
        .unwrap_err();
        assert_eq!(err.status().status_code(), StatusCode::BadRequest);

        // 6. Mismatched feed_mode or workload_identity fails closed with 400 BadRequest.
        let err = parse_coordination_record(
            &info_rec,
            &id,
            ChangeFeedProcessorMode::AllVersionsAndDeletes,
        )
        .unwrap_err();
        assert_eq!(err.status().status_code(), StatusCode::BadRequest);

        // 7. Persisted feed_range exceeding EffectivePartitionKey::MAX fails closed with 400.
        let oversized_range = FeedRange::new(
            EffectivePartitionKey::try_from("00").unwrap(),
            EffectivePartitionKey::try_from("FFFF").unwrap(),
        )
        .unwrap();
        let oversized_id = canonical_lease_id(&oversized_range);
        let oversized_lease = serde_json::json!({
            "id": &oversized_id,
            "record_type": "lease",
            "workload_identity": &id,
            "feed_mode": "latest_version",
            "feed_range": &oversized_range,
            "owner": null,
            "continuation_token": null,
            "last_heartbeat_at": null,
            "processed_at": null
        });
        let err = parse_coordination_record(
            &LeaseStoreRecord::new(&oversized_id, "etag-6", oversized_lease.to_string()),
            &id,
            mode,
        )
        .unwrap_err();
        assert_eq!(err.status().status_code(), StatusCode::BadRequest);
    }

    #[test]
    fn workload_name_validation_enforces_chars_and_length() {
        validate_workload_name("orders_prod.v1-east").unwrap();
        validate_workload_name(&"w".repeat(MAX_WORKLOAD_NAME_BYTES)).unwrap();

        for invalid in [
            "",
            "   ",
            " leading",
            "trailing ",
            "bad/slash",
            "bad\\backslash",
            "bad?query",
            "bad#hash",
            "bad:colon",
            "bad\nctrl",
        ] {
            let err = validate_workload_name(invalid).unwrap_err();
            assert_eq!(err.status().status_code(), StatusCode::BadRequest);
        }

        let too_long = "w".repeat(MAX_WORKLOAD_NAME_BYTES + 1);
        let err = validate_workload_name(&too_long).unwrap_err();
        assert_eq!(err.status().status_code(), StatusCode::BadRequest);
    }
}
