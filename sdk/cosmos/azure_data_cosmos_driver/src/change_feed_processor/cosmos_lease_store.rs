// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Built-in Cosmos DB [`ChangeFeedLeaseStore`] implementation.

use crate::{
    change_feed::processor::lease_store::{
        ChangeFeedLeaseStore, CreateOutcome, DeleteCondition, LeaseStoreContext, LeaseStoreError,
        LeaseStoreListPage, LeaseStoreRecord, LeaseStoreRecordKey, ReplaceOutcome,
    },
    diagnostics::{DiagnosticsContext, RequestDiagnostics},
    driver::CosmosDriver,
    error::{CosmosError, CosmosStatus},
    models::{
        ContainerReference, ContinuationToken, CosmosOperation, CosmosRequestHeaders,
        CosmosResponse, FeedRange, ItemReference, MaxItemCountHint, PartitionKey, Precondition,
    },
    options::{
        ContentResponseOnWrite, EndToEndOperationLatencyPolicy, OperationOptions, PlanOptions,
    },
};
use async_trait::async_trait;
use azure_core::http::StatusCode;
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{io, num::NonZeroU32, sync::Arc, time::Duration};

/// Maximum Cosmos DB item ID length in UTF-8 bytes.
const MAX_COSMOS_ITEM_ID_BYTES: usize = 1023;

const LIST_QUERY: &str = "SELECT c.recordId, c.payload, c.payload_b64, c._etag \
                          FROM c WHERE c.workloadKey = @workloadKey";

/// Callback invoked once per completed Cosmos lease-store operation with the
/// operation name and finalized [`DiagnosticsContext`].
pub type LeaseDiagnosticsObserver = Arc<dyn Fn(&str, &Arc<DiagnosticsContext>) + Send + Sync>;

/// Built-in Cosmos DB lease store backed by an `/id`-partitioned container.
///
/// Stores coordination records with direct validated physical IDs
/// (`cfp:<workload_key>:<record_id>`) and nested JSON payloads (falling back to
/// base64 `payload_b64` for non-JSON binary payloads).
#[derive(Clone)]
pub struct CosmosDbLeaseStore {
    driver: Arc<CosmosDriver>,
    container: ContainerReference,
    diagnostics_observer: Option<LeaseDiagnosticsObserver>,
}

impl std::fmt::Debug for CosmosDbLeaseStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CosmosDbLeaseStore")
            .field("container", &self.container)
            .field(
                "has_diagnostics_observer",
                &self.diagnostics_observer.is_some(),
            )
            .finish_non_exhaustive()
    }
}

impl CosmosDbLeaseStore {
    /// Creates a new Cosmos DB lease store targeting `container`.
    pub fn new(driver: Arc<CosmosDriver>, container: ContainerReference) -> Self {
        Self {
            driver,
            container,
            diagnostics_observer: None,
        }
    }

    /// Attaches an observer invoked once per completed Cosmos lease-store
    /// operation (both success and error) with the operation name and finalized
    /// [`DiagnosticsContext`].
    pub fn with_diagnostics_observer(mut self, observer: LeaseDiagnosticsObserver) -> Self {
        self.diagnostics_observer = Some(observer);
        self
    }

    /// Returns the resolved container reference used for lease storage.
    pub fn container(&self) -> &ContainerReference {
        &self.container
    }

    fn observe_diagnostics(&self, operation: &str, result: &Result<CosmosResponse, CosmosError>) {
        let Some(observer) = &self.diagnostics_observer else {
            return;
        };
        match result {
            Ok(response) => observer(operation, &response.diagnostics()),
            Err(error) => {
                if let Some(diagnostics) = error.diagnostics() {
                    observer(operation, &diagnostics);
                }
            }
        }
    }

    fn observe_error_diagnostics(&self, operation: &str, error: &CosmosError) {
        let Some(observer) = &self.diagnostics_observer else {
            return;
        };
        if let Some(diagnostics) = error.diagnostics() {
            observer(operation, &diagnostics);
        }
    }

    fn operation_options(ctx: &LeaseStoreContext) -> OperationOptions {
        let mut options = OperationOptions::default();
        if let Some(budget) = ctx.remaining_budget() {
            options.end_to_end_latency_policy = Some(EndToEndOperationLatencyPolicy::new(budget));
        }
        options
    }

    fn write_operation_options(ctx: &LeaseStoreContext) -> OperationOptions {
        let mut options = Self::operation_options(ctx);
        // Create/replace only need the response `etag` header; suppress echoing the document body.
        options.content_response_on_write = Some(ContentResponseOnWrite::Disabled);
        options
    }

    fn item_reference(&self, physical_id: String) -> ItemReference {
        ItemReference::from_name(
            &self.container,
            PartitionKey::from(physical_id.clone()),
            physical_id,
        )
    }
}

fn invalid_physical_id_error(message: impl Into<String>) -> LeaseStoreError {
    LeaseStoreError::permanent(
        CosmosError::builder()
            .with_status(CosmosStatus::new(StatusCode::BadRequest))
            .with_message(message.into())
            .build(),
    )
    .with_write_not_applied()
}

fn validate_id_segment(label: &str, value: &str) -> Result<(), LeaseStoreError> {
    if value.is_empty() || value.trim() != value {
        return Err(invalid_physical_id_error(format!(
            "lease {label} must be non-empty without leading or trailing whitespace"
        )));
    }
    if let Some(ch) = value
        .chars()
        .find(|c| c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | ':'))
    {
        return Err(invalid_physical_id_error(format!(
            "lease {label} contains disallowed character {ch:?}"
        )));
    }
    Ok(())
}

/// Validates and builds the direct Cosmos DB physical item ID `cfp:<workload_key>:<record_id>`.
///
/// Fails fast with permanent `NotApplied` `400 BadRequest` instead of silently
/// escaping or hashing invalid inputs.
pub(crate) fn build_physical_id(
    workload_key: &str,
    record_id: &str,
) -> Result<String, LeaseStoreError> {
    validate_id_segment("workload_key", workload_key)?;
    validate_id_segment("record_id", record_id)?;

    let physical_id = format!("cfp:{workload_key}:{record_id}");
    if physical_id.len() > MAX_COSMOS_ITEM_ID_BYTES {
        return Err(invalid_physical_id_error(format!(
            "physical lease document id length ({} bytes) exceeds Cosmos DB's {MAX_COSMOS_ITEM_ID_BYTES}-byte limit",
            physical_id.len()
        )));
    }
    Ok(physical_id)
}

#[derive(Serialize)]
struct LeaseDocumentWrite<'a> {
    id: &'a str,
    #[serde(rename = "workloadKey")]
    workload_key: &'a str,
    #[serde(rename = "recordId")]
    record_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload_b64: Option<String>,
}

#[derive(Deserialize)]
struct DocumentsEnvelope<T> {
    #[serde(rename = "Documents")]
    documents: Vec<T>,
}

fn decode_feed_documents<T: serde::de::DeserializeOwned>(
    body: crate::models::ResponseBody,
) -> crate::error::Result<Vec<T>> {
    match body {
        bytes @ crate::models::ResponseBody::Bytes(_) => {
            let envelope: DocumentsEnvelope<T> = bytes.into_single()?;
            Ok(envelope.documents)
        }
        pre_split => pre_split.into_items(),
    }
}

#[derive(Deserialize)]
struct LeaseDocumentRead {
    #[serde(rename = "_etag")]
    etag: Option<String>,
    #[serde(rename = "recordId")]
    record_id: String,
    #[serde(default)]
    payload: Option<Box<RawValue>>,
    #[serde(default)]
    payload_b64: Option<String>,
}

#[derive(Serialize)]
struct ListQueryBody<'a> {
    query: &'static str,
    parameters: [ListQueryParameter<'a>; 1],
}

#[derive(Serialize)]
struct ListQueryParameter<'a> {
    name: &'static str,
    value: &'a str,
}

fn serialize_lease_document(
    physical_id: &str,
    workload_key: &str,
    record_id: &str,
    payload: &[u8],
) -> Result<Vec<u8>, LeaseStoreError> {
    // Store valid non-null UTF-8 JSON directly under `payload` for Portal SQL
    // queries; fall back to `payload_b64` for binary, empty, or `null` payloads.
    let (json_payload, b64_payload) = match serde_json::from_slice::<serde_json::Value>(payload) {
        Ok(value) if !value.is_null() => (Some(value), None),
        _ => (None, Some(BASE64_STANDARD.encode(payload))),
    };

    let doc = LeaseDocumentWrite {
        id: physical_id,
        workload_key,
        record_id,
        payload: json_payload,
        payload_b64: b64_payload,
    };

    serde_json::to_vec(&doc).map_err(|err| LeaseStoreError::permanent(err).with_write_not_applied())
}

fn decode_lease_record(
    doc: LeaseDocumentRead,
    fallback_etag: Option<String>,
) -> Result<LeaseStoreRecord, LeaseStoreError> {
    let concurrency_token = doc
        .etag
        .or(fallback_etag)
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| {
            LeaseStoreError::permanent(io::Error::new(
                io::ErrorKind::InvalidData,
                "stored lease document is missing a non-empty _etag",
            ))
        })?;

    let payload = match (doc.payload_b64, doc.payload) {
        (Some(b64), None) => BASE64_STANDARD.decode(&b64).map_err(|err| {
            LeaseStoreError::permanent(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("stored lease document has invalid payload_b64: {err}"),
            ))
        })?,
        (None, Some(raw)) => raw.get().as_bytes().to_vec(),
        (Some(_), Some(_)) => {
            return Err(LeaseStoreError::permanent(io::Error::new(
                io::ErrorKind::InvalidData,
                "stored lease document contains both payload and payload_b64",
            )));
        }
        (None, None) => {
            return Err(LeaseStoreError::permanent(io::Error::new(
                io::ErrorKind::InvalidData,
                "stored lease document is missing both payload and payload_b64",
            )));
        }
    };

    Ok(LeaseStoreRecord::new(
        doc.record_id,
        concurrency_token,
        payload,
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeaseContainerProperties {
    partition_key: crate::models::PartitionKeyDefinition,
    default_ttl: Option<i64>,
}

fn validate_container_properties(
    container: &LeaseContainerProperties,
) -> Result<(), LeaseStoreError> {
    let paths = container.partition_key.paths();
    if paths.len() != 1 || paths[0] != "/id" {
        return Err(LeaseStoreError::permanent(
            CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::BadRequest))
                .with_message(format!(
                    "lease container must use a single '/id' partition key, found {:?}",
                    paths
                ))
                .build(),
        )
        .with_write_not_applied());
    }

    match container.default_ttl {
        None | Some(-1) => Ok(()),
        Some(other) => Err(LeaseStoreError::permanent(
            CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::BadRequest))
                .with_message(format!(
                    "lease container must not enable a positive defaultTtl (found {other}); \
                     use absent, null, or -1 so leases are never expired by TTL"
                ))
                .build(),
        )
        .with_write_not_applied()),
    }
}

fn is_wire_status_proven_unprocessed(status: CosmosStatus) -> bool {
    let code = u16::from(status.status_code());
    matches!(
        code,
        400 | 401 | 403 | 404 | 409 | 410 | 412 | 413 | 429 | 449 | 503
    )
}

/// Returns `true` only when every recorded attempt in `diagnostics` proves the
/// request never mutated storage.
fn attempt_proven_not_applied(req: &RequestDiagnostics) -> bool {
    if !req
        .failed_transport_shards()
        .iter()
        .all(|shard| shard.request_sent().definitely_not_sent())
    {
        return false;
    }

    if req.request_sent().definitely_not_sent() {
        return true;
    }

    if req.timed_out() || req.error().is_some() {
        return false;
    }

    let status = *req.status();
    if status.is_transport_generated_503() {
        return false;
    }
    is_wire_status_proven_unprocessed(status)
}

fn all_attempts_proven_not_applied(error: &CosmosError) -> bool {
    let Some(diagnostics) = error.diagnostics_ref() else {
        return false;
    };
    let requests = diagnostics.requests();
    if requests.is_empty() {
        return false;
    }
    requests.iter().all(attempt_proven_not_applied)
}

/// Maps a [`CosmosError`] to [`LeaseStoreError`] per Spec 0034: Change feed processor.
pub(crate) fn classify_cosmos_error(error: CosmosError) -> LeaseStoreError {
    let status = error.status();
    let code = u16::from(status.status_code());
    let retry_after = error
        .wire_payload()
        .and_then(|p| p.headers().retry_after_ms)
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis);
    let has_diagnostics_attempts = error
        .diagnostics_ref()
        .is_some_and(|d| !d.requests().is_empty());
    let attempts_not_applied = all_attempts_proven_not_applied(&error);

    let mut mapped = match code {
        // Definitive pre-mutation client/RBAC/container rejections.
        400 | 401 | 403 | 413 => {
            if !has_diagnostics_attempts || attempts_not_applied {
                LeaseStoreError::permanent(error).with_write_not_applied()
            } else {
                LeaseStoreError::permanent(error)
            }
        }
        // 404 with non-zero substatus (e.g., 404/1003 missing container), except
        // 404/1002 ReadSessionNotAvailable which is transient.
        404 if status.is_read_session_not_available() => {
            if !has_diagnostics_attempts || attempts_not_applied {
                LeaseStoreError::transient(error).with_write_not_applied()
            } else {
                LeaseStoreError::transient(error)
            }
        }
        404 => {
            if !has_diagnostics_attempts || attempts_not_applied {
                LeaseStoreError::permanent(error).with_write_not_applied()
            } else {
                LeaseStoreError::permanent(error)
            }
        }
        // Proven unprocessed transient service statuses.
        429 | 449 | 410 => {
            if !has_diagnostics_attempts || attempts_not_applied {
                LeaseStoreError::transient(error).with_write_not_applied()
            } else {
                LeaseStoreError::transient(error)
            }
        }
        // Service 503 is proven unprocessed when from the wire; synthetic transport
        // 503 is NotApplied only when every attempt is confirmed RequestSentStatus::NotSent.
        503 => {
            let service_wire_503 = error.is_from_wire() && !status.is_transport_generated_503();
            let proven = if has_diagnostics_attempts {
                attempts_not_applied
            } else {
                service_wire_503
            };
            if proven {
                LeaseStoreError::transient(error).with_write_not_applied()
            } else {
                LeaseStoreError::transient(error)
            }
        }
        // 408 (service timeout or client operation timeout) and wire 500/502/504:
        // transient with Unknown outcome unless diagnostics prove every attempt was NotSent.
        // Synthetic non-wire 500s (e.g., serialization or client-invariant errors) fall
        // through to the fail-safe permanent default.
        408 => {
            if has_diagnostics_attempts && attempts_not_applied {
                LeaseStoreError::transient(error).with_write_not_applied()
            } else {
                LeaseStoreError::transient(error)
            }
        }
        500 | 502 | 504 if error.is_from_wire() => {
            if has_diagnostics_attempts && attempts_not_applied {
                LeaseStoreError::transient(error).with_write_not_applied()
            } else {
                LeaseStoreError::transient(error)
            }
        }
        _ => LeaseStoreError::permanent(error),
    };

    if let Some(delay) = retry_after {
        mapped = mapped.with_retry_after(delay);
    }
    mapped
}

fn require_non_blank_token(token: &str) -> Result<(), LeaseStoreError> {
    if token.trim().is_empty() {
        return Err(LeaseStoreError::permanent(
            CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::BadRequest))
                .with_message("expected_concurrency_token must not be blank")
                .build(),
        )
        .with_write_not_applied());
    }
    Ok(())
}

#[async_trait]
impl ChangeFeedLeaseStore for CosmosDbLeaseStore {
    async fn validate(&self, ctx: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
        if self.container.is_by_rid() {
            return Err(LeaseStoreError::permanent(
                CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::BadRequest))
                    .with_message("lease container must be resolved by name")
                    .build(),
            )
            .with_write_not_applied());
        }

        let result = self
            .driver
            .execute_singleton_operation(
                CosmosOperation::read_container(self.container.clone()),
                Self::operation_options(ctx),
            )
            .await;
        self.observe_diagnostics("read_container", &result);
        let properties = result
            .map_err(classify_cosmos_error)?
            .into_body()
            .into_single()
            .map_err(classify_cosmos_error)?;
        validate_container_properties(&properties)
    }

    async fn read(
        &self,
        ctx: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
    ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
        let LeaseStoreRecordKey { workload_key, id } = key;
        let physical_id = build_physical_id(workload_key, id)?;
        let op = CosmosOperation::read_item(self.item_reference(physical_id));
        let result = self
            .driver
            .execute_singleton_operation(op, Self::operation_options(ctx))
            .await;
        self.observe_diagnostics("read_item", &result);
        match result {
            Ok(response) => {
                let header_etag = response.headers().etag.as_ref().map(ToString::to_string);
                let doc: LeaseDocumentRead = response
                    .into_body()
                    .into_single()
                    .map_err(classify_cosmos_error)?;
                decode_lease_record(doc, header_etag).map(Some)
            }
            Err(err) if is_missing_item(&err) => Ok(None),
            Err(err) => Err(classify_cosmos_error(err)),
        }
    }

    async fn list(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        continuation: Option<&str>,
        limit: Option<u32>,
    ) -> Result<LeaseStoreListPage, LeaseStoreError> {
        if limit == Some(0) {
            return Err(LeaseStoreError::permanent(
                CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::BadRequest))
                    .with_message("lease store list limit must be greater than zero")
                    .build(),
            )
            .with_write_not_applied());
        }

        let query_body = serde_json::to_vec(&ListQueryBody {
            query: LIST_QUERY,
            parameters: [ListQueryParameter {
                name: "@workloadKey",
                value: workload_key,
            }],
        })
        .map_err(|err| LeaseStoreError::permanent(err).with_write_not_applied())?;

        let mut headers = CosmosRequestHeaders::new();
        headers.enable_cross_partition_query = true;
        headers.max_item_count = limit.and_then(NonZeroU32::new).map(MaxItemCountHint::Limit);

        let operation =
            CosmosOperation::query_items(self.container.clone(), Some(FeedRange::full()))
                .with_request_headers(headers)
                .with_body(query_body);

        let options = Self::operation_options(ctx);
        let resume_token =
            continuation.map(|token| ContinuationToken::from_string(token.to_owned()));
        let plan_result = self
            .driver
            .plan_operation(
                operation,
                &options,
                resume_token.as_ref(),
                &PlanOptions::default(),
            )
            .await;
        let mut plan = match plan_result {
            Ok(plan) => plan,
            Err(err) => {
                self.observe_error_diagnostics("query_items", &err);
                return Err(classify_cosmos_error(err));
            }
        };

        let page_result = self
            .driver
            .execute_plan(&mut plan, Some(self.container.clone()), options)
            .await;
        let Some(response) = (match page_result {
            Ok(Some(response)) => {
                if let Some(observer) = &self.diagnostics_observer {
                    observer("query_items", &response.diagnostics());
                }
                Some(response)
            }
            Ok(None) => None,
            Err(err) => {
                self.observe_error_diagnostics("query_items", &err);
                return Err(classify_cosmos_error(err));
            }
        }) else {
            return Ok(LeaseStoreListPage::new(Vec::new(), None));
        };

        let docs: Vec<LeaseDocumentRead> =
            decode_feed_documents(response.into_body()).map_err(classify_cosmos_error)?;
        let mut records = Vec::with_capacity(docs.len());
        for doc in docs {
            records.push(decode_lease_record(doc, None)?);
        }

        // Return `continuation: None` immediately once the query plan drains to
        // avoid a wasted follow-up `list()` + query-plan round-trip.
        let next_continuation = if plan.is_drained().map_err(classify_cosmos_error)? {
            None
        } else {
            Some(
                plan.to_continuation_token()
                    .map_err(classify_cosmos_error)?
                    .as_str()
                    .to_owned(),
            )
        };

        Ok(LeaseStoreListPage::new(records, next_continuation))
    }

    async fn create(
        &self,
        ctx: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
        payload: &[u8],
    ) -> Result<CreateOutcome, LeaseStoreError> {
        let LeaseStoreRecordKey { workload_key, id } = key;
        let physical_id = build_physical_id(workload_key, id)?;
        let body = serialize_lease_document(&physical_id, workload_key, id, payload)?;
        let op = CosmosOperation::create_item(self.item_reference(physical_id))
            .with_body(body)
            .without_ambiguous_outcome_retry();

        let result = self
            .driver
            .execute_singleton_operation(op, Self::write_operation_options(ctx))
            .await;
        self.observe_diagnostics("create_item", &result);
        match result {
            Ok(response) => {
                let etag = response
                    .headers()
                    .etag
                    .as_ref()
                    .map(ToString::to_string)
                    .filter(|token| !token.trim().is_empty())
                    .ok_or_else(|| {
                        LeaseStoreError::permanent(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "create response is missing a non-empty etag header",
                        ))
                    })?;
                Ok(CreateOutcome::Created(etag))
            }
            Err(err) if err.status().is_conflict() => Ok(CreateOutcome::AlreadyExists),
            Err(err) => Err(classify_cosmos_error(err)),
        }
    }

    async fn replace(
        &self,
        ctx: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
        expected_concurrency_token: &str,
        payload: &[u8],
    ) -> Result<ReplaceOutcome, LeaseStoreError> {
        require_non_blank_token(expected_concurrency_token)?;
        let LeaseStoreRecordKey { workload_key, id } = key;
        let physical_id = build_physical_id(workload_key, id)?;
        let body = serialize_lease_document(&physical_id, workload_key, id, payload)?;
        let op = CosmosOperation::replace_item(self.item_reference(physical_id))
            .with_precondition(Precondition::if_match(
                expected_concurrency_token.to_owned(),
            ))
            .with_body(body)
            .without_ambiguous_outcome_retry();

        let result = self
            .driver
            .execute_singleton_operation(op, Self::write_operation_options(ctx))
            .await;
        self.observe_diagnostics("replace_item", &result);
        match result {
            Ok(response) => {
                let etag = response
                    .headers()
                    .etag
                    .as_ref()
                    .map(ToString::to_string)
                    .filter(|token| !token.trim().is_empty())
                    .ok_or_else(|| {
                        LeaseStoreError::permanent(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "replace response is missing a non-empty etag header",
                        ))
                    })?;
                Ok(ReplaceOutcome::Replaced(etag))
            }
            Err(err) if err.status().is_precondition_failed() => {
                Ok(ReplaceOutcome::ConcurrencyMismatch)
            }
            Err(err) if is_missing_item(&err) => Ok(ReplaceOutcome::NotFound),
            Err(err) => Err(classify_cosmos_error(err)),
        }
    }

    async fn delete(
        &self,
        ctx: &LeaseStoreContext,
        key: LeaseStoreRecordKey<'_>,
        condition: DeleteCondition<'_>,
    ) -> Result<(), LeaseStoreError> {
        let LeaseStoreRecordKey { workload_key, id } = key;
        let physical_id = build_physical_id(workload_key, id)?;
        let mut op = CosmosOperation::delete_item(self.item_reference(physical_id))
            .without_ambiguous_outcome_retry();
        if let DeleteCondition::IfMatch(token) = condition {
            require_non_blank_token(token)?;
            op = op.with_precondition(Precondition::if_match(token.to_owned()));
        }

        let result = self
            .driver
            .execute_singleton_operation(op, Self::operation_options(ctx))
            .await;
        self.observe_diagnostics("delete_item", &result);
        match result {
            Ok(_) => Ok(()),
            Err(err) if err.status().is_precondition_failed() => {
                Err(LeaseStoreError::permanent(err).with_write_not_applied())
            }
            Err(err) if is_missing_item(&err) => Ok(()),
            Err(err) => Err(classify_cosmos_error(err)),
        }
    }
}

fn is_missing_item(error: &CosmosError) -> bool {
    let status = error.status();
    status.is_not_found() && status.sub_status().is_none_or(|code| code.value() == 0)
}

#[cfg(all(test, feature = "__internal_in_memory_emulator"))]
mod tests {
    use super::{ChangeFeedLeaseStore, CosmosDbLeaseStore, LeaseStoreContext};
    use crate::{
        change_feed::processor::test_support::with_test_runtime,
        in_memory_emulator::ContainerConfig, options::OperationOptions,
    };
    use serde_json::{json, Value};

    #[test]
    fn lease_container_requires_id_and_no_positive_default_ttl() {
        with_test_runtime(async |runtime, _| {
            for (name, path, properties, valid) in [
                ("absent", "/id", json!({}), true),
                ("null", "/id", json!({"defaultTtl":Value::Null}), true),
                ("disabled", "/id", json!({"defaultTtl":-1}), true),
                ("path", "/pk", json!({}), false),
                ("positive", "/id", json!({"defaultTtl":60}), false),
            ] {
                runtime
                    .emulator
                    .store()
                    .create_container_with_properties_internal(
                        "db",
                        name,
                        path.into(),
                        ContainerConfig::new()
                            .with_partition_count(1)
                            .build()
                            .unwrap(),
                        properties.as_object().unwrap().clone(),
                    );
                let container = runtime
                    .driver
                    .resolve_container("db", name, OperationOptions::default())
                    .await
                    .unwrap();
                let store = CosmosDbLeaseStore::new(runtime.driver.clone(), container);
                let result = store.validate(&LeaseStoreContext::background()).await;
                if valid {
                    result.unwrap_or_else(|err| panic!("{name}: {err}"));
                } else {
                    assert!(
                        result.is_err_and(|err| !err.is_transient()),
                        "{name} must fail permanently"
                    );
                }
            }
        });
    }
}
