// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Built-in Cosmos DB [`ChangeFeedLeaseStore`] implementation.

use crate::{
    change_feed::processor::lease_store::{
        ChangeFeedLeaseStore, ConditionalOutcome, CreateOutcome, LeaseStoreContext,
        LeaseStoreError, LeaseStoreListPage, LeaseStoreRecord,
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeaseContainerValidationDoc {
    partition_key: LeaseContainerPartitionKey,
    #[serde(default)]
    default_ttl: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct LeaseContainerPartitionKey {
    paths: Vec<String>,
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

fn validate_container_properties(doc: &LeaseContainerValidationDoc) -> Result<(), LeaseStoreError> {
    if doc.partition_key.paths.len() != 1 || doc.partition_key.paths[0] != "/id" {
        return Err(LeaseStoreError::permanent(
            CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::BadRequest))
                .with_message(format!(
                    "lease container must use a single '/id' partition key, found {:?}",
                    doc.partition_key.paths
                ))
                .build(),
        )
        .with_write_not_applied());
    }

    match &doc.default_ttl {
        None | Some(serde_json::Value::Null) => Ok(()),
        Some(serde_json::Value::Number(n)) if n.as_i64() == Some(-1) => Ok(()),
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

        let op = CosmosOperation::read_container(self.container.clone());
        let result = self
            .driver
            .execute_singleton_operation(op, Self::operation_options(ctx))
            .await;
        self.observe_diagnostics("read_container", &result);
        let response = result.map_err(classify_cosmos_error)?;
        let doc: LeaseContainerValidationDoc = response
            .into_body()
            .into_single()
            .map_err(classify_cosmos_error)?;
        validate_container_properties(&doc)
    }

    async fn read(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
    ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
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
            Err(err) if err.status().is_not_found() => Ok(None),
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
        workload_key: &str,
        id: &str,
        payload: &[u8],
    ) -> Result<CreateOutcome, LeaseStoreError> {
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
                Ok(CreateOutcome::Applied(etag))
            }
            Err(err) if err.status().is_conflict() => Ok(CreateOutcome::AlreadyExists),
            Err(err) => Err(classify_cosmos_error(err)),
        }
    }

    async fn replace(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
        expected_concurrency_token: &str,
        payload: &[u8],
    ) -> Result<ConditionalOutcome<String>, LeaseStoreError> {
        require_non_blank_token(expected_concurrency_token)?;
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
                Ok(ConditionalOutcome::Applied(etag))
            }
            Err(err) if err.status().is_precondition_failed() => {
                Ok(ConditionalOutcome::ConcurrencyMismatch)
            }
            Err(err) if err.status().is_not_found() => Ok(ConditionalOutcome::NotFound),
            Err(err) => Err(classify_cosmos_error(err)),
        }
    }

    async fn delete(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
        expected_concurrency_token: &str,
    ) -> Result<ConditionalOutcome<()>, LeaseStoreError> {
        require_non_blank_token(expected_concurrency_token)?;
        let physical_id = build_physical_id(workload_key, id)?;
        let op = CosmosOperation::delete_item(self.item_reference(physical_id))
            .with_precondition(Precondition::if_match(
                expected_concurrency_token.to_owned(),
            ))
            .without_ambiguous_outcome_retry();

        let result = self
            .driver
            .execute_singleton_operation(op, Self::operation_options(ctx))
            .await;
        self.observe_diagnostics("delete_item", &result);
        match result {
            Ok(_) => Ok(ConditionalOutcome::Applied(())),
            Err(err) if err.status().is_precondition_failed() => {
                Ok(ConditionalOutcome::ConcurrencyMismatch)
            }
            Err(err) if err.status().is_not_found() => Ok(ConditionalOutcome::NotFound),
            Err(err) => Err(classify_cosmos_error(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_physical_id, classify_cosmos_error, decode_lease_record, serialize_lease_document,
        validate_container_properties, LeaseContainerPartitionKey, LeaseContainerValidationDoc,
        LeaseDocumentRead, MAX_COSMOS_ITEM_ID_BYTES,
    };
    use crate::{
        diagnostics::{
            DiagnosticsContextBuilder, ExecutionContext, PipelineKind, RequestSentStatus,
            TransportHttpVersion, TransportKind, TransportSecurity,
        },
        driver::routing::CosmosEndpoint,
        error::{status_codes, CosmosError, CosmosStatus},
        models::{ActivityId, CosmosResponseHeaders, CosmosResponsePayload, ResponseBody},
        options::DiagnosticsOptions,
    };
    use azure_core::http::{StatusCode, Url};
    use std::{sync::Arc, time::Duration};

    fn test_endpoint() -> CosmosEndpoint {
        CosmosEndpoint::global(Url::parse("https://eastus.documents.azure.com:443/").unwrap())
    }

    fn build_wire_error(status: CosmosStatus, retry_after_ms: Option<u64>) -> CosmosError {
        let mut diag = DiagnosticsContextBuilder::new(
            ActivityId::new_uuid(),
            Arc::new(DiagnosticsOptions::default()),
        );
        let handle = diag.start_request(
            ExecutionContext::Initial,
            PipelineKind::DataPlane,
            TransportSecurity::Secure,
            TransportKind::Gateway,
            TransportHttpVersion::Http2,
            &test_endpoint(),
        );
        diag.complete_request(handle, status.status_code(), status.sub_status());
        diag.set_operation_status(status.status_code(), status.sub_status());

        let mut headers = CosmosResponseHeaders::default();
        headers.retry_after_ms = retry_after_ms;
        CosmosError::builder()
            .with_status(status)
            .with_message("wire error")
            .with_response_parts(CosmosResponsePayload::new(ResponseBody::NoPayload, headers))
            .with_diagnostics(Arc::new(diag.complete()))
            .build()
    }

    fn build_transport_error(sent: RequestSentStatus, status: CosmosStatus) -> CosmosError {
        let mut diag = DiagnosticsContextBuilder::new(
            ActivityId::new_uuid(),
            Arc::new(DiagnosticsOptions::default()),
        );
        let handle = diag.start_request(
            ExecutionContext::Initial,
            PipelineKind::DataPlane,
            TransportSecurity::Secure,
            TransportKind::Gateway,
            TransportHttpVersion::Http2,
            &test_endpoint(),
        );
        diag.fail_transport_request(handle, "socket reset", sent, status);
        diag.set_operation_status(status.status_code(), status.sub_status());

        CosmosError::builder()
            .with_status(status)
            .with_message("transport error")
            .with_diagnostics(Arc::new(diag.complete()))
            .build()
    }

    #[test]
    fn physical_id_formats_directly_and_rejects_disallowed_or_oversized_inputs() {
        assert_eq!(
            build_physical_id("orders.v1_acct_db_coll", "00-80").unwrap(),
            "cfp:orders.v1_acct_db_coll:00-80"
        );
        assert_eq!(
            build_physical_id("orders_acct_db-1_coll+2=", ".info").unwrap(),
            "cfp:orders_acct_db-1_coll+2=:.info"
        );
        // Rejecting `:` ensures distinct (workload_key, record_id) pairs never collide.
        for (wk, id) in [
            ("", "00-80"),
            ("wk", ""),
            (" wk", "00-80"),
            ("wk ", "00-80"),
            ("wk", " 00-80"),
            ("wk/bad", "00-80"),
            ("wk\\bad", "00-80"),
            ("wk?bad", "00-80"),
            ("wk#bad", "00-80"),
            ("wk:bad", "00-80"),
            ("wk\nbad", "00-80"),
            ("wk", "00:80"),
            ("wk", "00/80"),
        ] {
            let err =
                build_physical_id(wk, id).expect_err(&format!("must reject ({wk:?}, {id:?})"));
            assert!(!err.is_transient());
            assert!(err.is_write_not_applied());
        }

        // Exact 1,023-byte boundary succeeds; 1,024 bytes fails fast.
        let exact_wk = "a".repeat(MAX_COSMOS_ITEM_ID_BYTES - "cfp::00-80".len());
        assert_eq!(
            build_physical_id(&exact_wk, "00-80").unwrap().len(),
            MAX_COSMOS_ITEM_ID_BYTES
        );
        let too_long_wk = "a".repeat(MAX_COSMOS_ITEM_ID_BYTES - "cfp::00-80".len() + 1);
        let err = build_physical_id(&too_long_wk, "00-80").unwrap_err();
        assert!(!err.is_transient());
        assert!(err.is_write_not_applied());
    }

    #[test]
    fn payload_serializes_json_nested_and_binary_via_payload_b64() {
        let json_bytes = br#"{"record_type":"lease","owner":"w1"}"#;
        let doc_bytes =
            serialize_lease_document("cfp:wk:00-FF", "wk", "00-FF", json_bytes).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&doc_bytes).unwrap();
        assert_eq!(value["id"], "cfp:wk:00-FF");
        assert_eq!(value["workloadKey"], "wk");
        assert_eq!(value["recordId"], "00-FF");
        assert_eq!(value["payload"]["owner"], "w1");
        assert!(value.get("payload_b64").is_none());

        let mut read_doc: LeaseDocumentRead = serde_json::from_slice(&doc_bytes).unwrap();
        read_doc.etag = Some("\"etag-1\"".to_owned());
        let record = decode_lease_record(read_doc, None).unwrap();
        let reparsed: serde_json::Value = serde_json::from_slice(&record.payload).unwrap();
        assert_eq!(reparsed["owner"], "w1");

        // Binary, empty, and literal `null` payloads round-trip byte-for-byte via payload_b64.
        for raw in [&[0x00u8, 0xFF, 0x80, 0x01][..], &[][..], b"null"] {
            let doc_bytes = serialize_lease_document("cfp:wk:bin", "wk", "bin", raw).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&doc_bytes).unwrap();
            assert!(value.get("payload").is_none());
            assert!(value.get("payload_b64").is_some());

            let mut read_doc: LeaseDocumentRead = serde_json::from_slice(&doc_bytes).unwrap();
            read_doc.etag = Some("\"etag-bin\"".to_owned());
            let record = decode_lease_record(read_doc, None).unwrap();
            assert_eq!(record.payload, raw);
        }
    }

    #[test]
    fn validate_container_properties_enforces_id_pk_and_no_positive_ttl() {
        let ok_cases = [
            None,
            Some(serde_json::Value::Null),
            Some(serde_json::json!(-1)),
        ];
        for ttl in ok_cases {
            let doc = LeaseContainerValidationDoc {
                partition_key: LeaseContainerPartitionKey {
                    paths: vec!["/id".to_owned()],
                },
                default_ttl: ttl,
            };
            validate_container_properties(&doc).expect("valid lease container should pass");
        }

        let positive_ttl = LeaseContainerValidationDoc {
            partition_key: LeaseContainerPartitionKey {
                paths: vec!["/id".to_owned()],
            },
            default_ttl: Some(serde_json::json!(60)),
        };
        let err = validate_container_properties(&positive_ttl).unwrap_err();
        assert!(!err.is_transient());
        assert!(err.is_write_not_applied());

        let wrong_pk = LeaseContainerValidationDoc {
            partition_key: LeaseContainerPartitionKey {
                paths: vec!["/pk".to_owned()],
            },
            default_ttl: None,
        };
        let err = validate_container_properties(&wrong_pk).unwrap_err();
        assert!(!err.is_transient());
        assert!(err.is_write_not_applied());
    }

    #[test]
    fn cosmos_error_classification_matrix() {
        // 429, 449, 410, wire 503 -> transient + write_not_applied.
        for status in [
            CosmosStatus::new(StatusCode::TooManyRequests),
            CosmosStatus::new(StatusCode::from(449)),
            CosmosStatus::new(StatusCode::Gone).with_sub_status(1002),
            CosmosStatus::new(StatusCode::ServiceUnavailable),
        ] {
            let err = classify_cosmos_error(build_wire_error(status, Some(750)));
            assert!(err.is_transient(), "expected transient for {status}");
            assert!(
                err.is_write_not_applied(),
                "expected write_not_applied for {status}"
            );
            assert_eq!(err.retry_after(), Some(Duration::from_millis(750)));
        }

        // Pre-send transport error -> transient + write_not_applied.
        let not_sent = classify_cosmos_error(build_transport_error(
            RequestSentStatus::NotSent,
            status_codes::TRANSPORT_CONNECTION_FAILED,
        ));
        assert!(not_sent.is_transient());
        assert!(not_sent.is_write_not_applied());

        // Post-send / Unknown transport drop -> transient + Unknown.
        for sent in [RequestSentStatus::Sent, RequestSentStatus::Unknown] {
            let dropped = classify_cosmos_error(build_transport_error(
                sent,
                status_codes::TRANSPORT_GENERATED_503,
            ));
            assert!(dropped.is_transient());
            assert!(!dropped.is_write_not_applied());
        }

        // 408, 500, 502, 504 -> transient + Unknown.
        for code in [408u16, 500, 502, 504] {
            let err = classify_cosmos_error(build_wire_error(
                CosmosStatus::new(StatusCode::from(code)),
                None,
            ));
            assert!(err.is_transient(), "expected transient for {code}");
            assert!(
                !err.is_write_not_applied(),
                "expected unknown write outcome for {code}"
            );
        }

        // 400, 401, 403, 413, 404/1003 -> permanent + write_not_applied.
        for status in [
            CosmosStatus::new(StatusCode::BadRequest),
            CosmosStatus::new(StatusCode::Unauthorized),
            CosmosStatus::new(StatusCode::Forbidden),
            CosmosStatus::new(StatusCode::PayloadTooLarge),
            CosmosStatus::new(StatusCode::NotFound).with_sub_status(1003),
        ] {
            let err = classify_cosmos_error(build_wire_error(status, None));
            assert!(!err.is_transient(), "expected permanent for {status}");
            assert!(
                err.is_write_not_applied(),
                "expected write_not_applied for {status}"
            );
        }

        // Unclassified non-transient error -> fail-safe permanent + Unknown.
        let unclassified = classify_cosmos_error(
            CosmosError::builder()
                .with_status(status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
                .with_message("corrupt payload")
                .with_diagnostics(Arc::new(
                    DiagnosticsContextBuilder::new(
                        ActivityId::new_uuid(),
                        Arc::new(DiagnosticsOptions::default()),
                    )
                    .complete(),
                ))
                .build(),
        );
        assert!(!unclassified.is_transient());
        assert!(!unclassified.is_write_not_applied());
    }

    #[cfg(all(feature = "__internal_in_memory_emulator", feature = "fault_injection"))]
    #[tokio::test]
    async fn resolve_all_partition_key_ranges_or_err_propagates_503_on_cold_and_refresh() {
        use crate::{
            fault_injection::{
                FaultInjectionConditionBuilder, FaultInjectionErrorType,
                FaultInjectionResultBuilder, FaultInjectionRuleBuilder, FaultOperationType,
            },
            in_memory_emulator::{
                ConsistencyLevel, InMemoryEmulatorHttpClient, VirtualAccountConfig, VirtualRegion,
            },
            models::AccountReference,
            options::{
                DriverOptions, OperationOptions, PartitionFailoverOptions,
                PartitionTopologyCacheMode,
            },
        };

        let config = VirtualAccountConfig::new(vec![VirtualRegion::new(
            "East US",
            Url::parse("https://eastus.emulator.local").unwrap(),
        )])
        .unwrap()
        .with_consistency(ConsistencyLevel::Session);
        let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
        emulator.store().create_database("db");
        emulator.store().create_container(
            "db",
            "coll",
            serde_json::from_value(serde_json::json!({
                "paths": ["/pk"],
                "kind": "Hash",
                "version": 2
            }))
            .unwrap(),
        );

        let rule = Arc::new(
            FaultInjectionRuleBuilder::new(
                "fail-pkranges-503",
                FaultInjectionResultBuilder::new()
                    .with_error(FaultInjectionErrorType::ServiceUnavailable)
                    .build(),
            )
            .with_condition(
                FaultInjectionConditionBuilder::new()
                    .with_operation_type(FaultOperationType::MetadataPartitionKeyRanges)
                    .build(),
            )
            .build(),
        );
        rule.disable();

        let runtime = emulator
            .runtime_builder_with_fault_rules(vec![Arc::clone(&rule)])
            .build()
            .await
            .unwrap();
        let account = AccountReference::with_account_key(
            Url::parse("https://eastus.emulator.local").unwrap(),
            "ZW11bGF0b3Ita2V5",
        );
        let options = DriverOptions::builder(account)
            .with_partition_failover_options(
                PartitionFailoverOptions::builder()
                    .with_partition_topology_cache_mode(PartitionTopologyCacheMode::Lazy)
                    .build()
                    .unwrap(),
            )
            .build();
        let driver = runtime.create_driver(options).await.unwrap();
        let container = driver
            .resolve_container("db", "coll", OperationOptions::default())
            .await
            .unwrap();

        // 1. Cold fetch failure propagates 503 instead of returning Ok(None).
        rule.enable();
        let cold_err = driver
            .resolve_all_partition_key_ranges_or_err(&container, false, OperationOptions::default())
            .await
            .expect_err("cold pkranges 503 must propagate");
        assert_eq!(
            cold_err.status().status_code(),
            StatusCode::ServiceUnavailable
        );

        // 2. Populate cache cleanly once fault is disabled.
        rule.disable();
        let ranges = driver
            .resolve_all_partition_key_ranges_or_err(&container, false, OperationOptions::default())
            .await
            .expect("cold pkranges should succeed when fault is disabled");
        assert!(!ranges.is_empty());

        // 3. Force-refresh failure propagates 503 even though a cached map exists.
        rule.enable();
        let refresh_err = driver
            .resolve_all_partition_key_ranges_or_err(&container, true, OperationOptions::default())
            .await
            .expect_err("force-refresh pkranges 503 must propagate");
        assert_eq!(
            refresh_err.status().status_code(),
            StatusCode::ServiceUnavailable
        );
    }
}
