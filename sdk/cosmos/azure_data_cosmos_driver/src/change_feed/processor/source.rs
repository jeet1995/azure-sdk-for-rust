// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Single-range change feed source seam for the Change Feed Processor.
//!
//! Preserves partition topology signals (`410/1002`, `410/1007`, `410/1008`, and
//! planning-time multi-range fan-out) directly for partition split and merge
//! recovery instead of silently swapping partition nodes (Spec 0034: Change
//! feed processor).
//!
//! # Layout
//!
//! 1. Source feed page & `ChangeFeedSource` trait
//! 2. Topology error detection, range clipping, and child continuation scoping
//! 3. `CosmosDriver` implementation

use crate::{
    change_feed::processor::records::ChangeFeedProcessorMode,
    diagnostics::DiagnosticsContext,
    driver::{
        dataflow::{split_feed_envelope, validate_exact_coverage, PipelineNodeState},
        pipeline::operation_pipeline::OperationOverrides,
        CosmosDriver,
    },
    error::{status_codes, CosmosError, CosmosStatus},
    models::{
        partition_key_range::PartitionKeyRangeStatus, ChangeFeedStartFrom, ContainerReference,
        ContinuationToken, CosmosOperation, EffectivePartitionKey, FeedRange, MaxItemCountHint,
        ResolvedToken, ResponseBody, SessionToken,
    },
    options::OperationOptions,
};
use async_trait::async_trait;
use azure_core::{fmt::SafeDebug, http::StatusCode};
use bytes::Bytes;
use std::sync::Arc;

// =============================================================================
// 1. Source Feed Page & ChangeFeedSource Trait
// =============================================================================

/// Single-range change feed page returned by a [`ChangeFeedSource`] poll.
#[derive(Clone, SafeDebug)]
#[non_exhaustive]
pub struct ChangeFeedPage {
    /// HTTP status code (`200 OK` or `304 Not Modified`).
    #[safe(true)]
    pub status: StatusCode,
    /// Per-document raw JSON slices (empty for `304` or empty `200`).
    pub items: Vec<Bytes>,
    /// Server continuation token (`ETag`) returned by the service, if any.
    pub continuation_token: Option<String>,
    /// Operation diagnostics captured for this source poll.
    pub diagnostics: Arc<DiagnosticsContext>,
    /// Optional `x-ms-session-token` returned by the service (used by lag estimation).
    pub session_token: Option<SessionToken>,
}

impl ChangeFeedPage {
    /// Creates a new change feed page.
    pub fn new(
        status: StatusCode,
        items: Vec<Bytes>,
        continuation_token: Option<String>,
        diagnostics: Arc<DiagnosticsContext>,
        session_token: Option<SessionToken>,
    ) -> Self {
        Self {
            status,
            items,
            continuation_token,
            diagnostics,
            session_token,
        }
    }
}

/// Abstract single-range source feed and topology lookup boundary.
///
/// Implemented directly on [`CosmosDriver`] for production execution and by
/// deterministic simulated feeds in unit and simulation tests.
#[async_trait]
pub trait ChangeFeedSource: Send + Sync {
    /// Polls one page of the change feed for a single lease's `feed_range`.
    ///
    /// Surfaces `410/1002`, `410/1007`, `410/1008`, or planning-time
    /// multi-range fan-out (synthetic `410/1002`) so the runtime can execute
    /// partition split and merge recovery rather than fanning out silently.
    async fn poll_range(
        &self,
        container: &ContainerReference,
        feed_range: &FeedRange,
        mode: ChangeFeedProcessorMode,
        start_from: &ChangeFeedStartFrom,
        continuation: Option<&str>,
        max_item_count: MaxItemCountHint,
    ) -> crate::error::Result<ChangeFeedPage>;

    /// Resolves online physical partition key ranges overlapping `feed_range`,
    /// clipped to `feed_range`, sorted ascending, and validated to tile
    /// `feed_range` contiguously without gaps.
    ///
    /// Propagates transient (`429`/`5xx`/non-online convergence) errors rather
    /// than flattening them so split recovery can retry cleanly.
    async fn resolve_overlapping_online_ranges(
        &self,
        container: &ContainerReference,
        feed_range: &FeedRange,
        force_refresh: bool,
    ) -> crate::error::Result<Vec<FeedRange>>;

    /// Scopes a parent lease's persisted continuation token for a split child.
    fn scope_continuation_for_child(
        &self,
        parent_continuation: Option<&str>,
        child_range: &FeedRange,
    ) -> Option<String> {
        scope_continuation_for_cfp_range(parent_continuation, child_range)
    }
}

// =============================================================================
// 2. Topology Detection, Range Clipping, & Continuation Scoping
// =============================================================================

/// Returns `true` when `error` signals a Cosmos partition split or merge
/// topology change (`410/1002`, `410/1007`, or `410/1008`).
pub(crate) fn is_topology_change_error(error: &CosmosError) -> bool {
    error.status().is_partition_topology_change()
}

/// Constructs a synthetic `410/1002 PartitionKeyRangeGone` error used when
/// cached topology already reveals a multi-range split before wire dispatch.
pub(crate) fn synthetic_split_error(message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(
            CosmosStatus::new(StatusCode::Gone)
                .with_sub_status(status_codes::substatus::PARTITION_KEY_RANGE_GONE.value()),
        )
        .with_message(message.into())
        .build()
}

/// Clips overlapping ranges to `parent_range`, sorts ascending by
/// `min_inclusive`, and validates exact contiguous coverage of `parent_range`.
pub(crate) fn clip_and_validate_overlapping_ranges(
    parent_range: &FeedRange,
    overlapping: &[FeedRange],
) -> crate::error::Result<Vec<FeedRange>> {
    let mut clipped: Vec<FeedRange> = overlapping
        .iter()
        .filter_map(|candidate| clip_feed_range(candidate, parent_range))
        .collect();

    clipped.sort_by(|a, b| a.min_inclusive().cmp(b.min_inclusive()));

    if clipped.is_empty() {
        return Err(CosmosError::builder()
            .with_status(CosmosStatus::new(StatusCode::ServiceUnavailable))
            .with_message(
                "topology refresh returned no online partition key ranges overlapping lease bounds",
            )
            .build());
    }

    validate_exact_coverage(parent_range, clipped.iter()).map_err(|err| {
        CosmosError::builder()
            .with_status(CosmosStatus::new(StatusCode::ServiceUnavailable))
            .with_message(format!(
                "refreshed online ranges do not contiguously cover lease bounds: {err}"
            ))
            .build()
    })?;

    Ok(clipped)
}

fn clip_feed_range(candidate: &FeedRange, bounds: &FeedRange) -> Option<FeedRange> {
    if !candidate.overlaps(bounds) {
        return None;
    }
    let min = candidate
        .min_inclusive()
        .max(bounds.min_inclusive())
        .clone();
    let max = candidate
        .max_exclusive()
        .min(bounds.max_exclusive())
        .clone();
    if min < max {
        FeedRange::new(min, max).ok()
    } else {
        None
    }
}

/// Scopes a persisted parent continuation token for a split child lease.
///
/// Cosmos DB natively accepts a parent's raw server ETag in `If-None-Match`
/// against post-split children. If a legacy client `c2.` change-feed token is
/// encountered, extracts the overlapping range's underlying server continuation
/// so single-range CFP requests stay valid on the narrowed child range.
pub(crate) fn scope_continuation_for_cfp_range(
    parent_continuation: Option<&str>,
    child_range: &FeedRange,
) -> Option<String> {
    let token_str = parent_continuation?;
    let parsed = ContinuationToken::from_string(token_str.to_owned());
    match parsed.resolve() {
        Ok(ResolvedToken::ServerOpaque(etag)) => Some(etag),
        Ok(ResolvedToken::Client(state)) => match state.into_root_node_state() {
            PipelineNodeState::Request {
                server_continuation,
                ..
            } => server_continuation,
            PipelineNodeState::UnorderedMerge { active_tokens, .. } => active_tokens
                .into_iter()
                .find(|rt| {
                    let min = EffectivePartitionKey::try_from(rt.min_epk.as_str()).ok();
                    let max = EffectivePartitionKey::try_from(rt.max_epk.as_str()).ok();
                    match (min, max) {
                        (Some(min), Some(max)) => {
                            FeedRange::new(min, max).is_ok_and(|r| r.overlaps(child_range))
                        }
                        _ => false,
                    }
                })
                .map(|rt| rt.server_continuation),
            _ => Some(token_str.to_owned()),
        },
        Err(_) => Some(token_str.to_owned()),
    }
}

// =============================================================================
// 3. CosmosDriver Implementation
// =============================================================================

#[async_trait]
impl ChangeFeedSource for CosmosDriver {
    async fn poll_range(
        &self,
        container: &ContainerReference,
        feed_range: &FeedRange,
        mode: ChangeFeedProcessorMode,
        start_from: &ChangeFeedStartFrom,
        continuation: Option<&str>,
        max_item_count: MaxItemCountHint,
    ) -> crate::error::Result<ChangeFeedPage> {
        let all_ranges = self
            .resolve_all_partition_key_ranges_or_err(container, false, OperationOptions::default())
            .await?;

        let overlapping: Vec<_> = all_ranges
            .iter()
            .filter(|pkr| {
                FeedRange::new(pkr.min_inclusive.clone(), pkr.max_exclusive.clone())
                    .is_ok_and(|pkr_range| pkr_range.overlaps(feed_range))
            })
            .collect();

        let online_overlapping: Vec<_> = overlapping
            .iter()
            .copied()
            .filter(|pkr| pkr.status == PartitionKeyRangeStatus::Online)
            .collect();

        // Planning-time multi-range fan-out (or missing/non-online cached range)
        // surfaces as synthetic 410/1002 so LeaseActor drives the 3-step split
        // recovery instead of silently fanning out across split children.
        if online_overlapping.len() != 1 || online_overlapping.len() != overlapping.len() {
            return Err(synthetic_split_error(format!(
                "cached topology maps lease range to {} online / {} total overlapping physical ranges",
                online_overlapping.len(),
                overlapping.len(),
            )));
        }

        let pkr = online_overlapping[0];
        let pkr_bounds = FeedRange::new(pkr.min_inclusive.clone(), pkr.max_exclusive.clone())?;

        let mut operation = match mode {
            ChangeFeedProcessorMode::LatestVersion => {
                CosmosOperation::change_feed(container.clone(), Some(feed_range.clone()))
            }
            ChangeFeedProcessorMode::AllVersionsAndDeletes => {
                CosmosOperation::change_feed_all_versions_and_deletes(
                    container.clone(),
                    Some(feed_range.clone()),
                )
            }
        }
        .with_max_item_count(max_item_count);

        if continuation.is_none() {
            operation = operation.with_change_feed_start(start_from.clone());
        }

        let narrowed_feed_range = if *feed_range == pkr_bounds {
            None
        } else {
            Some(feed_range.clone())
        };

        let overrides = OperationOverrides {
            partition_key_range_id: Some(pkr.id.clone()),
            resolved_partition_key_range_parents: pkr.parents.clone().unwrap_or_default(),
            pkrange_bounds: Some(pkr_bounds),
            feed_range: narrowed_feed_range,
            continuation: continuation.map(str::to_owned),
            ..Default::default()
        };

        let response = self
            .execute_cfp_range_read(&operation, overrides, &OperationOptions::default())
            .await?;

        let status = response.status().status_code();
        let headers = response.headers();
        let continuation_token = headers
            .etag
            .as_ref()
            .map(|etag| etag.as_ref().to_owned())
            .or_else(|| headers.continuation.clone());
        let session_token = headers.session_token.clone();
        let diagnostics = response.diagnostics().clone();

        let items = if status == StatusCode::NotModified {
            Vec::new()
        } else {
            match response.into_body() {
                ResponseBody::NoPayload => Vec::new(),
                ResponseBody::Bytes(bytes) => split_feed_envelope(&bytes)?,
                ResponseBody::Items(items) => items,
            }
        };

        Ok(ChangeFeedPage {
            status,
            items,
            continuation_token,
            diagnostics,
            session_token,
        })
    }

    async fn resolve_overlapping_online_ranges(
        &self,
        container: &ContainerReference,
        feed_range: &FeedRange,
        force_refresh: bool,
    ) -> crate::error::Result<Vec<FeedRange>> {
        let all_ranges = self
            .resolve_all_partition_key_ranges_or_err(
                container,
                force_refresh,
                OperationOptions::default(),
            )
            .await?;

        let mut online_overlapping = Vec::new();
        for pkr in &all_ranges {
            let candidate = FeedRange::new(pkr.min_inclusive.clone(), pkr.max_exclusive.clone())?;
            if !candidate.overlaps(feed_range) {
                continue;
            }
            if pkr.status != PartitionKeyRangeStatus::Online {
                // Retryable convergence signal while Cosmos finishes transitioning
                // a splitting/offline range (Spec 0034 §8 Stage 1).
                return Err(CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::ServiceUnavailable))
                    .with_message(format!(
                        "overlapping partition key range '{}' is not yet online ({:?})",
                        pkr.id, pkr.status
                    ))
                    .build());
            }
            online_overlapping.push(candidate);
        }

        clip_and_validate_overlapping_ranges(feed_range, &online_overlapping)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::EffectivePartitionKey;

    fn range(min: &str, max: &str) -> FeedRange {
        FeedRange::new(
            EffectivePartitionKey::try_from(min).unwrap(),
            EffectivePartitionKey::try_from(max).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn clip_and_validate_handles_split_and_merge_ranges() {
        let parent = range("00", "80");

        // 2-way split overlapping parent exactly.
        let children =
            clip_and_validate_overlapping_ranges(&parent, &[range("40", "80"), range("", "40")])
                .expect("clipped split children must tile parent");
        assert_eq!(children, vec![range("00", "40"), range("40", "80")]);

        // Physical merge: wider single physical range clipped down to lease bounds.
        let merged = clip_and_validate_overlapping_ranges(&parent, &[range("", "FF")])
            .expect("merged parent clips to logical lease bounds");
        assert_eq!(merged, vec![range("00", "80")]);

        // Gap fails with retryable 503 so Stage 1 retries convergence.
        let gap_err =
            clip_and_validate_overlapping_ranges(&parent, &[range("00", "30"), range("40", "80")])
                .expect_err("coverage gap must fail");
        assert_eq!(
            gap_err.status().status_code(),
            StatusCode::ServiceUnavailable
        );
    }

    #[test]
    fn detects_all_topology_change_sub_statuses() {
        for substatus in [
            status_codes::substatus::PARTITION_KEY_RANGE_GONE.value(),
            status_codes::substatus::COMPLETING_SPLIT.value(),
            status_codes::substatus::COMPLETING_PARTITION_MIGRATION.value(),
        ] {
            let err = CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::Gone).with_sub_status(substatus))
                .with_message("topology change")
                .build();
            assert!(is_topology_change_error(&err));
        }

        let unrelated_gone = CosmosError::builder()
            .with_status(CosmosStatus::new(StatusCode::Gone))
            .with_message("unrelated 410")
            .build();
        assert!(!is_topology_change_error(&unrelated_gone));
    }

    #[test]
    fn scope_continuation_passes_raw_etag_through() {
        let child = range("", "40");
        assert_eq!(
            scope_continuation_for_cfp_range(Some("\"42\""), &child),
            Some("\"42\"".to_owned())
        );
        assert_eq!(scope_continuation_for_cfp_range(None, &child), None);
    }
}
