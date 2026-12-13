// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Pull-based C ABI shim for the Cosmos DB Change Feed Processor.
//!
//! Wraps [`DriverProcessorRuntime`] over [`crate::completion::CompletionQueue`]
//! with zero Rust-to-host reverse callbacks, supporting both:
//!
//! - **Tier A**: the built-in [`CosmosDbLeaseStore`] via [`cosmos_cfp_create`].
//! - **Tier B**: a host-polled pluggable [`ChangeFeedLeaseStore`] via
//!   [`cosmos_cfp_lease_store_create`] and [`cosmos_cfp_create_with_lease_store`].

use std::{
    collections::HashMap,
    io,
    num::{NonZeroU32, NonZeroUsize},
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use async_trait::async_trait;
use azure_core::http::StatusCode;
use azure_data_cosmos_driver::{
    change_feed::processor::{
        BatchAckHandle, ChangeFeedCheckpointPolicy, ChangeFeedLeaseStore,
        ChangeFeedProcessorConfig, ChangeFeedProcessorMode, ConditionalOutcome, CosmosDbLeaseStore,
        CreateOutcome, DriverProcessorRuntime, LeaseStoreContext, LeaseStoreError, LeaseStoreKind,
        LeaseStoreListPage, LeaseStoreRecord, ReadyBatch, DEFAULT_DEFERRED_CHECKPOINT_INTERVAL,
    },
    error::CosmosStatus,
    models::{ChangeFeedStartFrom, MaxItemCountHint},
};
use bytes::Bytes;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex};

use crate::{
    completion::{CompletionQueue, OperationHandle, PendingCompletion},
    container_ref::ContainerRefHandle,
    driver::DriverHandle,
    error::{CosmosError, CosmosErrorCode, CosmosStatusCode, COSMOS_STATUS_SUCCESS},
    safety::{ffi_guard, MutexExt},
    string::{optional_text, required_text, validate_array, CosmosStringView},
    submit::{pre_flight_spawn, spawn_completion_task},
};

/// Bounded request-queue capacity for [`FfiLeaseStore`].
const DEFAULT_LEASE_STORE_QUEUE_CAPACITY: usize = 256;

// ─────────────────────────────────────────────────────────────────────────────
// Configuration enums & flat input struct
// ─────────────────────────────────────────────────────────────────────────────

/// Change feed mode for [`CosmosCfpConfig::feed_mode`].
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CosmosCfpFeedMode {
    /// Incremental change feed returning the latest version of created/updated items.
    CosmosCfpFeedModeLatestVersion = 0,
    /// Full-fidelity change feed returning all intermediate versions and deletes.
    CosmosCfpFeedModeAllVersionsAndDeletes = 1,
}

impl CosmosCfpFeedMode {
    fn from_i32(value: i32) -> Result<ChangeFeedProcessorMode, CosmosErrorCode> {
        match value {
            0 => Ok(ChangeFeedProcessorMode::LatestVersion),
            1 => Ok(ChangeFeedProcessorMode::AllVersionsAndDeletes),
            _ => Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue),
        }
    }
}

/// Checkpoint flush policy for [`CosmosCfpConfig::checkpoint_policy`].
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CosmosCfpCheckpointPolicy {
    /// Buffers checkpoints in memory and flushes on first checkpoint, after
    /// `deferred_checkpoint_interval_ms`, and on `stop()`.
    CosmosCfpCheckpointPolicyDeferred = 0,
    /// Persists the checkpoint after every acknowledged batch.
    CosmosCfpCheckpointPolicyEager = 1,
}

/// Initial feed start position for [`CosmosCfpConfig::start_from`].
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CosmosCfpStartFrom {
    /// Driver default (`Now`).
    CosmosCfpStartFromDefault = 0,
    /// Start from the beginning of the container history (`LatestVersion` only).
    CosmosCfpStartFromBeginning = 1,
    /// Start from the current point in time (`If-None-Match: *`).
    CosmosCfpStartFromNow = 2,
    /// Start from the RFC 3339 UTC timestamp in [`CosmosCfpConfig::start_time`]
    /// (`LatestVersion` only).
    CosmosCfpStartFromPointInTime = 3,
}

/// Flat caller-owned configuration passed to [`cosmos_cfp_create`] and
/// [`cosmos_cfp_create_with_lease_store`].
///
/// Construct with [`cosmos_cfp_config_default`] so all optional fields start at
/// their unset sentinels (`-1`), then set `workload_name`, `worker_name`, and
/// any overrides. All borrowed pointers are copied before creation returns.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CosmosCfpConfig {
    /// Required counted UTF-8 logical workload name shared across workers.
    pub workload_name: CosmosStringView,
    /// Required counted UTF-8 unique identifier for this worker instance.
    pub worker_name: CosmosStringView,
    /// Change feed delivery mode (`COSMOS_CFP_FEED_MODE_*`).
    pub feed_mode: i32,
    /// Checkpointing cadence (`COSMOS_CFP_CHECKPOINT_POLICY_*`).
    pub checkpoint_policy: i32,
    /// Optional deferred flush interval in milliseconds. `< 0` uses the driver
    /// default (`300000` ms). Must be `< 0` when `checkpoint_policy` is `Eager`.
    pub deferred_checkpoint_interval_ms: i64,
    /// Initial start position (`COSMOS_CFP_START_FROM_*`).
    pub start_from: i32,
    /// Counted RFC 3339 UTC timestamp; required iff `start_from` is
    /// `COSMOS_CFP_START_FROM_POINT_IN_TIME`, unset (`NULL, 0`) otherwise.
    pub start_time: CosmosStringView,
    /// Optional monotonic delay between empty (`304`) feed polls in milliseconds.
    /// `< 0` uses the driver default (`5000` ms); `0` disables empty-poll delay.
    pub feed_poll_delay_ms: i64,
    /// Optional monotonic lease heartbeat renewal interval in milliseconds.
    /// `< 0` uses the driver default (`10000` ms); must be `>= 1000` ms.
    pub lease_renew_interval_ms: i64,
    /// Optional monotonic lease expiration interval in milliseconds.
    /// `< 0` uses the driver default (`90000` ms); must be `>= 2 * lease_renew_interval_ms`.
    pub lease_expiration_interval_ms: i64,
    /// Optional page-size hint (`x-ms-max-item-count`).
    /// `< 0` uses the driver default (`100`); `0` selects `ServerDecides`; `> 0` sets `Limit(n)`.
    pub max_item_count: i32,
    /// Optional bounded poller concurrency `K`. `< 0` uses the driver default (`8`);
    /// `> 0` overrides it; `0` fails validation with `400 BadRequest`.
    pub poller_count: i32,
    /// Optional monotonic interval between periodic lease balancing scans in milliseconds.
    /// `-1` uses the driver default (`min(10000, lease_expiration_interval_ms / 2)`, at least
    /// `1000` ms); `>= 0` sets an explicit interval (validated `>= 1000` and
    /// `<= lease_expiration_interval_ms / 2`); `< -1` is rejected as an invalid option.
    pub lease_acquire_interval_ms: i64,
    /// Optional minimum target lease count floor for this worker.
    /// `-1` uses the driver default (`0`); `>= 0` sets the floor; `< -1` is rejected.
    pub min_scale_count: i32,
    /// Optional maximum lease ownership cap for this worker.
    /// `-1` leaves ownership unlimited; `> 0` enforces the cap; `0` or `< -1` is rejected.
    pub max_scale_count: i32,
    /// Optional cap on available leases acquired per scan cycle.
    /// `-1` uses the driver non-greedy default; `> 0` sets an explicit cap; `0` or `< -1` is rejected.
    pub max_leases_to_acquire_per_cycle: i32,
}

/// Returns a [`CosmosCfpConfig`] initialized with driver-default sentinels.
#[no_mangle]
pub extern "C" fn cosmos_cfp_config_default() -> CosmosCfpConfig {
    CosmosCfpConfig {
        workload_name: CosmosStringView::default(),
        worker_name: CosmosStringView::default(),
        feed_mode: CosmosCfpFeedMode::CosmosCfpFeedModeLatestVersion as i32,
        checkpoint_policy: CosmosCfpCheckpointPolicy::CosmosCfpCheckpointPolicyDeferred as i32,
        deferred_checkpoint_interval_ms: -1,
        start_from: CosmosCfpStartFrom::CosmosCfpStartFromDefault as i32,
        start_time: CosmosStringView::default(),
        feed_poll_delay_ms: -1,
        lease_renew_interval_ms: -1,
        lease_expiration_interval_ms: -1,
        max_item_count: -1,
        poller_count: -1,
        lease_acquire_interval_ms: -1,
        min_scale_count: -1,
        max_scale_count: -1,
        max_leases_to_acquire_per_cycle: -1,
    }
}

/// Copies and decodes a caller-supplied [`CosmosCfpConfig`] into a driver
/// [`ChangeFeedProcessorConfig`].
///
/// # Safety
/// `config` must be non-NULL and readable with valid [`CosmosStringView`] fields
/// for the duration of this call.
unsafe fn decode_cfp_config(
    config: *const CosmosCfpConfig,
    lease_store_kind: LeaseStoreKind,
) -> Result<ChangeFeedProcessorConfig, CosmosErrorCode> {
    let invalid = CosmosErrorCode::CosmosErrorCodeInvalidOptionValue;
    // SAFETY: caller verified `config` is non-NULL and initialized.
    let raw = unsafe { &*config };

    // SAFETY: input views remain live for this call.
    let workload_name = unsafe { required_text(raw.workload_name, invalid)? };
    // SAFETY: input views remain live for this call.
    let worker_name = unsafe { required_text(raw.worker_name, invalid)? };
    let feed_mode = CosmosCfpFeedMode::from_i32(raw.feed_mode)?;

    let checkpoint_policy = match raw.checkpoint_policy {
        0 => {
            let max_interval = if raw.deferred_checkpoint_interval_ms < 0 {
                DEFAULT_DEFERRED_CHECKPOINT_INTERVAL
            } else {
                Duration::from_millis(raw.deferred_checkpoint_interval_ms as u64)
            };
            ChangeFeedCheckpointPolicy::Deferred { max_interval }
        }
        1 => {
            if raw.deferred_checkpoint_interval_ms >= 0 {
                return Err(invalid);
            }
            ChangeFeedCheckpointPolicy::Eager
        }
        _ => return Err(invalid),
    };

    // SAFETY: input view remains live for this call.
    let start_time = unsafe { optional_text(raw.start_time, invalid)? };
    let start_from = match (raw.start_from, start_time) {
        (0 | 2, None) => ChangeFeedStartFrom::Now,
        (1, None) => ChangeFeedStartFrom::Beginning,
        (3, Some(ts)) => {
            let parsed = OffsetDateTime::parse(&ts, &Rfc3339).map_err(|_| invalid)?;
            ChangeFeedStartFrom::PointInTime(parsed)
        }
        _ => return Err(invalid),
    };

    let mut cfg = ChangeFeedProcessorConfig::new(workload_name, worker_name, feed_mode)
        .with_start_from(start_from)
        .with_checkpoint_policy(checkpoint_policy)
        .with_lease_store_kind(lease_store_kind);

    if raw.feed_poll_delay_ms >= 0 {
        cfg = cfg.with_feed_poll_delay(Duration::from_millis(raw.feed_poll_delay_ms as u64));
    }
    if raw.lease_renew_interval_ms >= 0 {
        cfg = cfg
            .with_lease_renew_interval(Duration::from_millis(raw.lease_renew_interval_ms as u64));
    }
    if raw.lease_expiration_interval_ms >= 0 {
        cfg = cfg.with_lease_expiration_interval(Duration::from_millis(
            raw.lease_expiration_interval_ms as u64,
        ));
    }
    if raw.max_item_count >= 0 {
        let hint = if raw.max_item_count == 0 {
            MaxItemCountHint::ServerDecides
        } else {
            MaxItemCountHint::Limit(NonZeroU32::new(raw.max_item_count as u32).ok_or(invalid)?)
        };
        cfg = cfg.with_max_item_count(hint);
    }
    if raw.poller_count >= 0 {
        cfg = cfg.with_poller_count(raw.poller_count as usize);
    }

    match raw.lease_acquire_interval_ms {
        -1 => {}
        v if v >= 0 => {
            cfg = cfg.with_lease_acquire_interval(Duration::from_millis(v as u64));
        }
        _ => return Err(invalid),
    }
    match raw.min_scale_count {
        -1 => {}
        v if v >= 0 => {
            cfg = cfg.with_min_scale_count(v as usize);
        }
        _ => return Err(invalid),
    }
    match raw.max_scale_count {
        -1 => {}
        v if v > 0 => {
            let cap = NonZeroUsize::new(v as usize).ok_or(invalid)?;
            cfg = cfg.with_max_scale_count(cap);
        }
        _ => return Err(invalid),
    }
    match raw.max_leases_to_acquire_per_cycle {
        -1 => {}
        v if v > 0 => {
            let cap = NonZeroUsize::new(v as usize).ok_or(invalid)?;
            cfg = cfg.with_max_leases_to_acquire_per_cycle(cap);
        }
        _ => return Err(invalid),
    }

    Ok(cfg)
}

// ─────────────────────────────────────────────────────────────────────────────
// Opaque handles & batch payload views
// ─────────────────────────────────────────────────────────────────────────────

/// Opaque C ABI handle for a Change Feed Processor (`cosmos_cfp_t`).
///
/// Reference-counted via `Arc` so in-flight async tasks (`start`, `next_batch`,
/// `stop`) remain sound if the caller frees the handle concurrently.
pub struct CfpHandle {
    inner: Arc<DriverProcessorRuntime>,
}

impl CfpHandle {
    fn into_raw(runtime: DriverProcessorRuntime) -> *mut Self {
        Arc::into_raw(Arc::new(Self {
            inner: Arc::new(runtime),
        })) as *mut Self
    }

    fn inner_arc(p: *const Self) -> Option<Arc<Self>> {
        if p.is_null() {
            return None;
        }
        // SAFETY: caller guarantees `p` came from `into_raw` and has not been freed.
        unsafe {
            Arc::increment_strong_count(p);
            Some(Arc::from_raw(p))
        }
    }

    fn drop_raw(p: *mut Self) {
        if p.is_null() {
            return;
        }
        // SAFETY: caller guarantees `p` came from `into_raw` and has not already been freed.
        unsafe {
            drop(Arc::from_raw(p as *const Self));
        }
    }
}

/// Opaque C ABI handle for acknowledging or abandoning one batch
/// (`cosmos_cfp_batch_ack_t`).
///
/// Obtained from [`crate::completion::cosmos_completion_take_cfp_batch_ack`] and
/// consumed exactly once by [`cosmos_cfp_batch_ack`] or
/// [`cosmos_cfp_batch_abandon`].
pub struct CfpBatchAckHandle {
    inner: BatchAckHandle,
}

impl CfpBatchAckHandle {
    pub(crate) fn into_raw(inner: BatchAckHandle) -> *mut Self {
        Box::into_raw(Box::new(Self { inner }))
    }

    fn take_raw(p: *mut Self) -> Option<BatchAckHandle> {
        if p.is_null() {
            return None;
        }
        // SAFETY: caller transfers sole ownership of `p` produced by `into_raw`.
        Some(unsafe { Box::from_raw(p) }.inner)
    }
}

/// Borrowed raw UTF-8 JSON bytes for one item in a [`CosmosCfpBatch`].
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CosmosCfpItemBytes {
    /// Readable item JSON bytes, valid until the owning completion is freed.
    pub data: *const u8,
    /// Byte length of `data`.
    pub len: usize,
}

/// Borrowed view of a ready change feed batch owned by a completion
/// (`cosmos_cfp_batch_t`).
///
/// Borrow via [`crate::completion::cosmos_completion_cfp_batch`]. All pointers
/// remain valid until [`crate::completion::cosmos_completion_queue_free_completions`]
/// frees the owning completion.
#[repr(C)]
pub struct CosmosCfpBatch {
    /// Borrowed counted UTF-8 canonical lease token (`<min>-<max>`).
    pub lease_token: CosmosStringView,
    /// Borrowed array of per-item raw JSON slices; NULL when `items_len == 0`.
    pub items: *const CosmosCfpItemBytes,
    /// Number of entries addressable from `items`.
    pub items_len: usize,
    /// Borrowed UTF-8 JSON array `[item0,item1,...]` concatenating all items
    /// in this batch (also mirrored on `completion.body` / `completion.body_len`).
    pub payload: *const u8,
    /// Byte length of `payload`.
    pub payload_len: usize,
}

/// Completion-owned backing storage for [`CosmosCfpBatch`].
pub(crate) struct OwnedCfpBatch {
    view: CosmosCfpBatch,
    _lease_token: Box<str>,
    _items: Box<[Bytes]>,
    _item_views: Box<[CosmosCfpItemBytes]>,
    _payload: Box<[u8]>,
}

// SAFETY: pointers in `view` and `_item_views` reference this struct's own
// immutable heap allocations (`_lease_token`, `_items`, `_item_views`, `_payload`).
unsafe impl Send for OwnedCfpBatch {}
unsafe impl Sync for OwnedCfpBatch {}

impl OwnedCfpBatch {
    pub(crate) fn from_ready_batch(batch: ReadyBatch) -> (Self, BatchAckHandle) {
        let lease_token = batch.lease_token.into_boxed_str();
        let items = batch.items.into_boxed_slice();
        let item_views = items
            .iter()
            .map(|bytes| CosmosCfpItemBytes {
                data: if bytes.is_empty() {
                    ptr::null()
                } else {
                    bytes.as_ptr()
                },
                len: bytes.len(),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();

        let total_len =
            2usize + items.iter().map(Bytes::len).sum::<usize>() + items.len().saturating_sub(1);
        let mut payload_vec = Vec::with_capacity(total_len);
        payload_vec.push(b'[');
        for (idx, item) in items.iter().enumerate() {
            if idx > 0 {
                payload_vec.push(b',');
            }
            payload_vec.extend_from_slice(item);
        }
        payload_vec.push(b']');
        let payload = payload_vec.into_boxed_slice();

        let view = CosmosCfpBatch {
            lease_token: CosmosStringView {
                data: if lease_token.is_empty() {
                    ptr::null()
                } else {
                    lease_token.as_ptr()
                },
                len: lease_token.len(),
            },
            items: if item_views.is_empty() {
                ptr::null()
            } else {
                item_views.as_ptr()
            },
            items_len: item_views.len(),
            payload: if payload.is_empty() {
                ptr::null()
            } else {
                payload.as_ptr()
            },
            payload_len: payload.len(),
        };

        (
            Self {
                view,
                _lease_token: lease_token,
                _items: items,
                _item_views: item_views,
                _payload: payload,
            },
            batch.ack_handle,
        )
    }

    pub(crate) fn view(&self) -> &CosmosCfpBatch {
        &self.view
    }

    pub(crate) fn payload_ptr_len(&self) -> (*const u8, usize) {
        (self.view.payload, self.view.payload_len)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tier B: Host-polled pluggable lease store (FfiLeaseStore)
// ─────────────────────────────────────────────────────────────────────────────

/// Discriminant identifying which [`ChangeFeedLeaseStore`] method the driver is
/// requesting via [`cosmos_cfp_lease_store_next_op`].
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CosmosCfpLeaseOpKind {
    /// [`ChangeFeedLeaseStore::validate`].
    CosmosCfpLeaseOpKindValidate = 0,
    /// [`ChangeFeedLeaseStore::read`].
    CosmosCfpLeaseOpKindRead = 1,
    /// [`ChangeFeedLeaseStore::list`].
    CosmosCfpLeaseOpKindList = 2,
    /// [`ChangeFeedLeaseStore::create`].
    CosmosCfpLeaseOpKindCreate = 3,
    /// [`ChangeFeedLeaseStore::replace`].
    CosmosCfpLeaseOpKindReplace = 4,
    /// [`ChangeFeedLeaseStore::delete`].
    CosmosCfpLeaseOpKindDelete = 5,
}

/// Outcome discriminant supplied by the host in [`CosmosCfpLeaseOpResult::outcome`].
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CosmosCfpLeaseOpOutcome {
    /// Operation succeeded (`Validate`, `Read` hit, `List` page, `Create`/`Replace`
    /// `Applied(token)`, or `Delete` `Applied(())`).
    CosmosCfpLeaseOpOutcomeOk = 0,
    /// `Create` rejected because the record already exists.
    CosmosCfpLeaseOpOutcomeAlreadyExists = 1,
    /// `Replace` or `Delete` rejected because the concurrency token did not match.
    CosmosCfpLeaseOpOutcomeConcurrencyMismatch = 2,
    /// `Read` (`Ok(None)`) or `Replace`/`Delete` (`ConditionalOutcome::NotFound`).
    CosmosCfpLeaseOpOutcomeNotFound = 3,
    /// Store failure mapped to [`LeaseStoreError`].
    CosmosCfpLeaseOpOutcomeError = 4,
}

/// Borrowed view of one pending pluggable lease-store operation owned by a
/// completion (`cosmos_cfp_lease_op_t`).
///
/// Borrow via [`crate::completion::cosmos_completion_cfp_lease_op`]. Valid until
/// [`crate::completion::cosmos_completion_queue_free_completions`] frees the
/// owning completion. Copy any needed bytes before freeing.
#[repr(C)]
pub struct CosmosCfpLeaseOp {
    /// Non-zero operation identifier to pass back to
    /// [`cosmos_cfp_lease_store_complete_op`].
    pub op_id: u64,
    /// Which lease-store operation is requested.
    pub kind: CosmosCfpLeaseOpKind,
    /// Workload partition key (`Read`, `List`, `Create`, `Replace`, `Delete`);
    /// unset (`NULL, 0`) for `Validate`.
    pub workload_key: CosmosStringView,
    /// Record ID (`Read`, `Create`, `Replace`, `Delete`); unset otherwise.
    pub id: CosmosStringView,
    /// Expected concurrency token (`Replace`, `Delete`); unset otherwise.
    pub expected_concurrency_token: CosmosStringView,
    /// Optional list continuation (`List` only); unset when absent.
    pub continuation: CosmosStringView,
    /// Optional list page limit (`List` only); `< 0` when unspecified (`None`).
    pub limit: i64,
    /// Record payload bytes (`Create`, `Replace`); `NULL` when absent or empty.
    pub payload: *const u8,
    /// Byte length of `payload`.
    pub payload_len: usize,
    /// Remaining monotonic deadline budget in milliseconds, or `-1` when unset.
    pub remaining_budget_ms: i64,
}

/// Caller-owned borrowed view of one coordination record passed inside
/// [`CosmosCfpLeaseOpResult::records`].
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CosmosCfpLeaseRecord {
    /// Required counted UTF-8 logical record ID (`.info`, `.lock`, or `<min>-<max>`).
    pub id: CosmosStringView,
    /// Required counted UTF-8 optimistic concurrency token.
    pub concurrency_token: CosmosStringView,
    /// Borrowed payload bytes (`NULL` with `payload_len == 0` for empty payload).
    pub payload: *const u8,
    /// Byte length of `payload`.
    pub payload_len: usize,
}

/// Caller-owned result struct passed to [`cosmos_cfp_lease_store_complete_op`].
///
/// Construct with [`cosmos_cfp_lease_op_result_default`] and populate fields
/// required by `outcome`. All borrowed buffers are copied synchronously before
/// [`cosmos_cfp_lease_store_complete_op`] returns.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CosmosCfpLeaseOpResult {
    /// Outcome discriminant (`COSMOS_CFP_LEASE_OP_OUTCOME_*`).
    pub outcome: i32,
    /// New concurrency token for `Create` / `Replace` with `OutcomeOk`.
    pub concurrency_token: CosmosStringView,
    /// Borrowed records array for `Read` (`len == 1`) or `List` (`len >= 0`)
    /// with `OutcomeOk`. `NULL` with `records_len == 0` denotes an empty list.
    pub records: *const CosmosCfpLeaseRecord,
    /// Number of entries addressable from `records`.
    pub records_len: usize,
    /// Optional next-page continuation token for `List` with `OutcomeOk`;
    /// unset (`NULL, 0`) when listing is complete.
    pub continuation: CosmosStringView,
    /// For `OutcomeError`: `1` if transient (retryable), `0` if permanent.
    pub error_is_transient: u8,
    /// For `OutcomeError`: `1` only when storage was provably NOT mutated;
    /// `0` (fail-safe default) otherwise.
    pub error_write_not_applied: u8,
    /// For `OutcomeError`: optional retry delay hint in milliseconds; `< 0` if unset.
    pub error_retry_after_ms: i64,
    /// For `OutcomeError`: optional counted UTF-8 error message.
    pub error_message: CosmosStringView,
}

/// Returns a [`CosmosCfpLeaseOpResult`] initialized to `OutcomeOk` with unset
/// optional fields.
#[no_mangle]
pub extern "C" fn cosmos_cfp_lease_op_result_default() -> CosmosCfpLeaseOpResult {
    CosmosCfpLeaseOpResult {
        outcome: CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeOk as i32,
        concurrency_token: CosmosStringView::default(),
        records: ptr::null(),
        records_len: 0,
        continuation: CosmosStringView::default(),
        error_is_transient: 0,
        error_write_not_applied: 0,
        error_retry_after_ms: -1,
        error_message: CosmosStringView::default(),
    }
}

/// Completion-owned backing storage for [`CosmosCfpLeaseOp`].
pub(crate) struct OwnedCfpLeaseOp {
    view: CosmosCfpLeaseOp,
    _workload_key: Option<Box<str>>,
    _id: Option<Box<str>>,
    _expected_concurrency_token: Option<Box<str>>,
    _continuation: Option<Box<str>>,
    _payload: Option<Box<[u8]>>,
}

// SAFETY: pointers in `view` reference this struct's own immutable heap boxes.
unsafe impl Send for OwnedCfpLeaseOp {}
unsafe impl Sync for OwnedCfpLeaseOp {}

struct LeaseOpRequest {
    kind: CosmosCfpLeaseOpKind,
    workload_key: Option<String>,
    id: Option<String>,
    expected_concurrency_token: Option<String>,
    continuation: Option<String>,
    limit: Option<u32>,
    payload: Option<Vec<u8>>,
}

impl LeaseOpRequest {
    fn new(kind: CosmosCfpLeaseOpKind) -> Self {
        Self {
            kind,
            workload_key: None,
            id: None,
            expected_concurrency_token: None,
            continuation: None,
            limit: None,
            payload: None,
        }
    }
}

impl OwnedCfpLeaseOp {
    fn new(op_id: u64, req: LeaseOpRequest, remaining_budget: Option<Duration>) -> Self {
        let workload_key = req.workload_key.map(String::into_boxed_str);
        let id = req.id.map(String::into_boxed_str);
        let expected_concurrency_token = req.expected_concurrency_token.map(String::into_boxed_str);
        let continuation = req.continuation.map(String::into_boxed_str);
        let payload = req.payload.map(Vec::into_boxed_slice);

        let str_view = |opt: &Option<Box<str>>| -> CosmosStringView {
            match opt {
                None => CosmosStringView::default(),
                Some(s) => CosmosStringView {
                    data: if s.is_empty() {
                        b"".as_ptr()
                    } else {
                        s.as_ptr()
                    },
                    len: s.len(),
                },
            }
        };

        let (payload_ptr, payload_len) = match &payload {
            Some(bytes) if !bytes.is_empty() => (bytes.as_ptr(), bytes.len()),
            _ => (ptr::null(), 0),
        };

        let remaining_budget_ms =
            remaining_budget.map_or(-1, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));

        let view = CosmosCfpLeaseOp {
            op_id,
            kind: req.kind,
            workload_key: str_view(&workload_key),
            id: str_view(&id),
            expected_concurrency_token: str_view(&expected_concurrency_token),
            continuation: str_view(&continuation),
            limit: req.limit.map_or(-1, i64::from),
            payload: payload_ptr,
            payload_len,
            remaining_budget_ms,
        };

        Self {
            view,
            _workload_key: workload_key,
            _id: id,
            _expected_concurrency_token: expected_concurrency_token,
            _continuation: continuation,
            _payload: payload,
        }
    }

    pub(crate) fn view(&self) -> &CosmosCfpLeaseOp {
        &self.view
    }
}

enum FfiLeaseOpResponse {
    ValidateOk,
    Read(Option<LeaseStoreRecord>),
    List(LeaseStoreListPage),
    Create(CreateOutcome),
    Replace(ConditionalOutcome<String>),
    Delete(ConditionalOutcome<()>),
    Error(LeaseStoreError),
}

struct PendingLeaseOp {
    kind: CosmosCfpLeaseOpKind,
    tx: oneshot::Sender<FfiLeaseOpResponse>,
}

struct FfiLeaseStore {
    next_op_id: AtomicU64,
    closed: AtomicBool,
    close_tx: watch::Sender<bool>,
    close_rx: watch::Receiver<bool>,
    req_tx: mpsc::Sender<OwnedCfpLeaseOp>,
    req_rx: AsyncMutex<mpsc::Receiver<OwnedCfpLeaseOp>>,
    pending: Mutex<HashMap<u64, PendingLeaseOp>>,
}

/// Opaque C ABI handle for a host-polled pluggable lease store
/// (`cosmos_cfp_lease_store_t`).
pub struct CfpLeaseStoreHandle {
    inner: Arc<FfiLeaseStore>,
}

impl CfpLeaseStoreHandle {
    fn into_raw(inner: Arc<FfiLeaseStore>) -> *mut Self {
        Arc::into_raw(Arc::new(Self { inner })) as *mut Self
    }

    fn inner_arc(p: *const Self) -> Option<Arc<Self>> {
        if p.is_null() {
            return None;
        }
        // SAFETY: caller guarantees `p` came from `into_raw` and has not been freed.
        unsafe {
            Arc::increment_strong_count(p);
            Some(Arc::from_raw(p))
        }
    }

    fn drop_raw(p: *mut Self) {
        if p.is_null() {
            return;
        }
        // SAFETY: caller guarantees `p` came from `into_raw` and has not already been freed.
        unsafe {
            drop(Arc::from_raw(p as *const Self));
        }
    }
}

async fn wait_closed(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

impl FfiLeaseStore {
    fn new() -> Arc<Self> {
        let (req_tx, req_rx) = mpsc::channel(DEFAULT_LEASE_STORE_QUEUE_CAPACITY);
        let (close_tx, close_rx) = watch::channel(false);
        Arc::new(Self {
            next_op_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            close_tx,
            close_rx,
            req_tx,
            req_rx: AsyncMutex::new(req_rx),
            pending: Mutex::new(HashMap::new()),
        })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.close_tx.send(true);
        // Dropping every pending oneshot sender wakes all awaiting Rust calls
        // immediately with a permanent store error.
        let mut pending = self.pending.lock_recover();
        pending.clear();
    }

    async fn next_op(&self) -> Option<OwnedCfpLeaseOp> {
        let mut close_rx = self.close_rx.clone();
        loop {
            if self.is_closed() {
                return None;
            }
            let mut rx = tokio::select! {
                biased;
                _ = wait_closed(&mut close_rx) => return None,
                guard = self.req_rx.lock() => guard,
            };
            let op = tokio::select! {
                biased;
                _ = wait_closed(&mut close_rx) => return None,
                maybe_op = rx.recv() => maybe_op,
            };
            drop(rx);
            let op = op?;
            if self.is_closed() {
                return None;
            }
            // Skip requests whose Rust caller was cancelled before host pickup.
            if self.pending.lock_recover().contains_key(&op.view.op_id) {
                return Some(op);
            }
        }
    }

    async fn dispatch(
        &self,
        ctx: &LeaseStoreContext,
        request: LeaseOpRequest,
    ) -> Result<FfiLeaseOpResponse, LeaseStoreError> {
        if self.is_closed() {
            return Err(
                LeaseStoreError::permanent(io::Error::other("FFI lease store closed"))
                    .with_write_not_applied(),
            );
        }
        if ctx.is_cancelled() {
            return Err(LeaseStoreError::transient(io::Error::other(
                "lease store operation cancelled",
            ))
            .with_write_not_applied());
        }

        let op_id = self.next_op_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let kind = request.kind;

        // Register before enqueuing so `complete_op` never races ahead of insertion.
        {
            let mut pending = self.pending.lock_recover();
            if self.is_closed() {
                return Err(
                    LeaseStoreError::permanent(io::Error::other("FFI lease store closed"))
                        .with_write_not_applied(),
                );
            }
            pending.insert(op_id, PendingLeaseOp { kind, tx });
        }

        struct PendingGuard<'a> {
            store: &'a FfiLeaseStore,
            op_id: u64,
            armed: bool,
        }

        impl Drop for PendingGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.store.pending.lock_recover().remove(&self.op_id);
                }
            }
        }

        let mut guard = PendingGuard {
            store: self,
            op_id,
            armed: true,
        };

        let req = OwnedCfpLeaseOp::new(op_id, request, ctx.remaining_budget());

        let mut close_rx = self.close_rx.clone();
        let enqueue = tokio::select! {
            biased;
            _ = wait_closed(&mut close_rx) => {
                Err(LeaseStoreError::permanent(io::Error::other("FFI lease store closed"))
                    .with_write_not_applied())
            }
            _ = ctx.cancelled() => {
                Err(LeaseStoreError::transient(io::Error::other("lease store operation cancelled"))
                    .with_write_not_applied())
            }
            send_res = self.req_tx.send(req) => {
                send_res.map_err(|_| {
                    LeaseStoreError::permanent(io::Error::other("FFI lease store closed"))
                        .with_write_not_applied()
                })
            }
        };
        if let Err(err) = enqueue {
            return Err(err);
        }

        // Once enqueued, the host may already be executing a mutation; close or
        // cancellation here stays fail-safe (does NOT set `write_not_applied`).
        tokio::select! {
            biased;
            res = rx => {
                guard.armed = false;
                res.map_err(|_| {
                    LeaseStoreError::permanent(io::Error::other(
                        "FFI lease store closed while operation was in flight",
                    ))
                })
            }
            _ = wait_closed(&mut close_rx) => {
                Err(LeaseStoreError::permanent(io::Error::other("FFI lease store closed")))
            }
            _ = ctx.cancelled() => {
                Err(LeaseStoreError::transient(io::Error::other("lease store operation cancelled")))
            }
        }
    }
}

#[async_trait]
impl ChangeFeedLeaseStore for FfiLeaseStore {
    async fn validate(&self, ctx: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
        let req = LeaseOpRequest::new(CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindValidate);
        match self.dispatch(ctx, req).await? {
            FfiLeaseOpResponse::ValidateOk => Ok(()),
            FfiLeaseOpResponse::Error(err) => Err(err),
            _ => Err(LeaseStoreError::permanent(io::Error::other(
                "unexpected response kind for validate",
            ))),
        }
    }

    async fn read(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
    ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
        let mut req = LeaseOpRequest::new(CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindRead);
        req.workload_key = Some(workload_key.to_owned());
        req.id = Some(id.to_owned());
        match self.dispatch(ctx, req).await? {
            FfiLeaseOpResponse::Read(rec) => Ok(rec),
            FfiLeaseOpResponse::Error(err) => Err(err),
            _ => Err(LeaseStoreError::permanent(io::Error::other(
                "unexpected response kind for read",
            ))),
        }
    }

    async fn list(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        continuation: Option<&str>,
        limit: Option<u32>,
    ) -> Result<LeaseStoreListPage, LeaseStoreError> {
        let mut req = LeaseOpRequest::new(CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindList);
        req.workload_key = Some(workload_key.to_owned());
        req.continuation = continuation.map(str::to_owned);
        req.limit = limit;
        match self.dispatch(ctx, req).await? {
            FfiLeaseOpResponse::List(page) => Ok(page),
            FfiLeaseOpResponse::Error(err) => Err(err),
            _ => Err(LeaseStoreError::permanent(io::Error::other(
                "unexpected response kind for list",
            ))),
        }
    }

    async fn create(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
        payload: &[u8],
    ) -> Result<CreateOutcome, LeaseStoreError> {
        let mut req = LeaseOpRequest::new(CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindCreate);
        req.workload_key = Some(workload_key.to_owned());
        req.id = Some(id.to_owned());
        req.payload = Some(payload.to_vec());
        match self.dispatch(ctx, req).await? {
            FfiLeaseOpResponse::Create(outcome) => Ok(outcome),
            FfiLeaseOpResponse::Error(err) => Err(err),
            _ => Err(LeaseStoreError::permanent(io::Error::other(
                "unexpected response kind for create",
            ))),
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
        let mut req = LeaseOpRequest::new(CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindReplace);
        req.workload_key = Some(workload_key.to_owned());
        req.id = Some(id.to_owned());
        req.expected_concurrency_token = Some(expected_concurrency_token.to_owned());
        req.payload = Some(payload.to_vec());
        match self.dispatch(ctx, req).await? {
            FfiLeaseOpResponse::Replace(outcome) => Ok(outcome),
            FfiLeaseOpResponse::Error(err) => Err(err),
            _ => Err(LeaseStoreError::permanent(io::Error::other(
                "unexpected response kind for replace",
            ))),
        }
    }

    async fn delete(
        &self,
        ctx: &LeaseStoreContext,
        workload_key: &str,
        id: &str,
        expected_concurrency_token: &str,
    ) -> Result<ConditionalOutcome<()>, LeaseStoreError> {
        let mut req = LeaseOpRequest::new(CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindDelete);
        req.workload_key = Some(workload_key.to_owned());
        req.id = Some(id.to_owned());
        req.expected_concurrency_token = Some(expected_concurrency_token.to_owned());
        match self.dispatch(ctx, req).await? {
            FfiLeaseOpResponse::Delete(outcome) => Ok(outcome),
            FfiLeaseOpResponse::Error(err) => Err(err),
            _ => Err(LeaseStoreError::permanent(io::Error::other(
                "unexpected response kind for delete",
            ))),
        }
    }
}

/// Decodes one borrowed [`CosmosCfpLeaseRecord`] into an owned [`LeaseStoreRecord`].
///
/// # Safety
/// `record` and all pointers inside it must be readable for this call.
unsafe fn decode_lease_record(
    record: &CosmosCfpLeaseRecord,
) -> Result<LeaseStoreRecord, CosmosErrorCode> {
    let invalid = CosmosErrorCode::CosmosErrorCodeInvalidOptionValue;
    // SAFETY: input views remain live for this call.
    let id = unsafe { required_text(record.id, invalid)? };
    // SAFETY: input views remain live for this call.
    let token = unsafe { required_text(record.concurrency_token, invalid)? };
    validate_array(record.payload, record.payload_len)?;
    let payload = if record.payload_len == 0 {
        Vec::new()
    } else {
        // SAFETY: bounds checked by `validate_array`; caller keeps bytes live.
        unsafe { std::slice::from_raw_parts(record.payload, record.payload_len) }.to_vec()
    };
    Ok(LeaseStoreRecord::new(id, token, payload))
}

/// Decodes a [`CosmosCfpLeaseOpResult`] against the expected `kind`.
///
/// # Safety
/// `result` and all referenced buffers must remain readable for this call.
unsafe fn decode_lease_op_result(
    kind: CosmosCfpLeaseOpKind,
    result: *const CosmosCfpLeaseOpResult,
) -> Result<FfiLeaseOpResponse, CosmosErrorCode> {
    let invalid = CosmosErrorCode::CosmosErrorCodeInvalidOptionValue;
    // SAFETY: caller verified `result` is non-NULL and readable.
    let raw = unsafe { &*result };

    if raw.outcome == CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeError as i32 {
        if raw.error_is_transient > 1 || raw.error_write_not_applied > 1 {
            return Err(invalid);
        }
        // SAFETY: input view remains live for this call.
        let msg = unsafe { optional_text(raw.error_message, invalid)? }
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "host lease store error".to_owned());
        let mut err = if raw.error_is_transient == 1 {
            LeaseStoreError::transient(io::Error::other(msg))
        } else {
            LeaseStoreError::permanent(io::Error::other(msg))
        };
        if raw.error_write_not_applied == 1 {
            err = err.with_write_not_applied();
        }
        if raw.error_retry_after_ms >= 0 {
            err = err.with_retry_after(Duration::from_millis(raw.error_retry_after_ms as u64));
        }
        return Ok(FfiLeaseOpResponse::Error(err));
    }

    match (kind, raw.outcome) {
        (CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindValidate, 0) => {
            Ok(FfiLeaseOpResponse::ValidateOk)
        }
        (CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindRead, 0) => {
            if raw.records_len != 1 || raw.records.is_null() {
                return Err(invalid);
            }
            // SAFETY: non-NULL and length 1 checked above.
            let rec = unsafe { decode_lease_record(&*raw.records)? };
            Ok(FfiLeaseOpResponse::Read(Some(rec)))
        }
        (CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindRead, 3) => Ok(FfiLeaseOpResponse::Read(None)),
        (CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindList, 0) => {
            validate_array(raw.records, raw.records_len)?;
            let mut records = Vec::with_capacity(raw.records_len);
            for i in 0..raw.records_len {
                // SAFETY: bounds checked above; caller keeps slice readable.
                let rec = unsafe { decode_lease_record(&*raw.records.add(i))? };
                records.push(rec);
            }
            // SAFETY: input view remains live for this call.
            let continuation =
                unsafe { optional_text(raw.continuation, invalid)? }.filter(|s| !s.is_empty());
            Ok(FfiLeaseOpResponse::List(LeaseStoreListPage::new(
                records,
                continuation,
            )))
        }
        (CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindCreate, 0) => {
            // SAFETY: input view remains live for this call.
            let token = unsafe { required_text(raw.concurrency_token, invalid)? };
            if token.is_empty() {
                return Err(invalid);
            }
            Ok(FfiLeaseOpResponse::Create(CreateOutcome::Applied(token)))
        }
        (CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindCreate, 1) => {
            Ok(FfiLeaseOpResponse::Create(CreateOutcome::AlreadyExists))
        }
        (CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindReplace, 0) => {
            // SAFETY: input view remains live for this call.
            let token = unsafe { required_text(raw.concurrency_token, invalid)? };
            if token.is_empty() {
                return Err(invalid);
            }
            Ok(FfiLeaseOpResponse::Replace(ConditionalOutcome::Applied(
                token,
            )))
        }
        (CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindReplace, 2) => Ok(FfiLeaseOpResponse::Replace(
            ConditionalOutcome::ConcurrencyMismatch,
        )),
        (CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindReplace, 3) => {
            Ok(FfiLeaseOpResponse::Replace(ConditionalOutcome::NotFound))
        }
        (CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindDelete, 0) => {
            Ok(FfiLeaseOpResponse::Delete(ConditionalOutcome::Applied(())))
        }
        (CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindDelete, 2) => Ok(FfiLeaseOpResponse::Delete(
            ConditionalOutcome::ConcurrencyMismatch,
        )),
        (CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindDelete, 3) => {
            Ok(FfiLeaseOpResponse::Delete(ConditionalOutcome::NotFound))
        }
        _ => Err(invalid),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// FFI helpers
// ─────────────────────────────────────────────────────────────────────────────

fn write_pre_error(out_pre_error: *mut CosmosStatusCode, code: CosmosErrorCode) {
    if !out_pre_error.is_null() {
        // SAFETY: caller supplies a writable status slot when non-NULL.
        unsafe {
            *out_pre_error = code.as_status_code();
        }
    }
}

fn create_cfp_with_store(
    monitored_driver: *const DriverHandle,
    monitored_container: *const ContainerRefHandle,
    store: Arc<dyn ChangeFeedLeaseStore>,
    lease_store_kind: LeaseStoreKind,
    config: *const CosmosCfpConfig,
    out_cfp: *mut *mut CfpHandle,
    out_error: *mut *mut CosmosError,
) -> CosmosStatusCode {
    if !out_cfp.is_null() {
        // SAFETY: caller guarantees `out_cfp` is writable when non-NULL.
        unsafe {
            *out_cfp = ptr::null_mut();
        }
    }
    if !out_error.is_null() {
        // SAFETY: caller guarantees `out_error` is writable when non-NULL.
        unsafe {
            *out_error = ptr::null_mut();
        }
    }
    if out_cfp.is_null() || config.is_null() {
        return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
    }
    let Some(monitored_driver) = DriverHandle::inner_arc(monitored_driver) else {
        return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
    };
    let Some(monitored_container) = ContainerRefHandle::from_ptr(monitored_container) else {
        return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
    };

    // SAFETY: `config` is non-NULL and valid for the duration of this call.
    let driver_config = match unsafe { decode_cfp_config(config, lease_store_kind) } {
        Ok(cfg) => cfg,
        Err(code) => return code.as_status_code(),
    };

    match DriverProcessorRuntime::for_cosmos_driver(
        driver_config,
        monitored_container.inner.clone(),
        store,
        Arc::clone(&monitored_driver.inner),
    ) {
        Ok(runtime) => {
            let handle = CfpHandle::into_raw(runtime);
            // SAFETY: `out_cfp` was checked non-NULL above.
            unsafe {
                *out_cfp = handle;
            }
            COSMOS_STATUS_SUCCESS
        }
        Err(driver_err) => {
            let status = CosmosStatusCode::from_driver_error(&driver_err);
            if !out_error.is_null() {
                // SAFETY: `out_error` is writable when non-NULL.
                unsafe {
                    *out_error = CosmosError::into_raw(driver_err);
                }
            }
            status
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// FFI: Tier A & shared processor lifecycle
// ─────────────────────────────────────────────────────────────────────────────

/// Creates a Change Feed Processor backed by the built-in Cosmos DB lease store
/// (`CosmosDbLeaseStore`).
///
/// Validates `config` locally without performing network I/O. On success, writes
/// an owned `cosmos_cfp_t *` to `*out_cfp` (free with [`cosmos_cfp_free`]) and
/// returns `COSMOS_STATUS_SUCCESS`. On driver validation failure, populates
/// `*out_error` when non-NULL and returns the packed status code.
#[no_mangle]
pub extern "C" fn cosmos_cfp_create(
    monitored_driver: *const DriverHandle,
    monitored_container: *const ContainerRefHandle,
    lease_driver: *const DriverHandle,
    lease_container: *const ContainerRefHandle,
    config: *const CosmosCfpConfig,
    out_cfp: *mut *mut CfpHandle,
    out_error: *mut *mut CosmosError,
) -> CosmosStatusCode {
    ffi_guard(
        CosmosErrorCode::CosmosErrorCodeInternalError.as_status_code(),
        || {
            let Some(lease_driver) = DriverHandle::inner_arc(lease_driver) else {
                if !out_cfp.is_null() {
                    // SAFETY: caller guarantees `out_cfp` is writable when non-NULL.
                    unsafe { *out_cfp = ptr::null_mut() };
                }
                if !out_error.is_null() {
                    // SAFETY: caller guarantees `out_error` is writable when non-NULL.
                    unsafe { *out_error = ptr::null_mut() };
                }
                return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
            };
            let Some(lease_container) = ContainerRefHandle::from_ptr(lease_container) else {
                if !out_cfp.is_null() {
                    // SAFETY: caller guarantees `out_cfp` is writable when non-NULL.
                    unsafe { *out_cfp = ptr::null_mut() };
                }
                if !out_error.is_null() {
                    // SAFETY: caller guarantees `out_error` is writable when non-NULL.
                    unsafe { *out_error = ptr::null_mut() };
                }
                return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
            };
            let store: Arc<dyn ChangeFeedLeaseStore> = Arc::new(CosmosDbLeaseStore::new(
                Arc::clone(&lease_driver.inner),
                lease_container.inner.clone(),
            ));
            create_cfp_with_store(
                monitored_driver,
                monitored_container,
                store,
                LeaseStoreKind::CosmosDb,
                config,
                out_cfp,
                out_error,
            )
        },
    )
}

/// Creates a Change Feed Processor backed by a host-polled pluggable lease store
/// created with [`cosmos_cfp_lease_store_create`].
///
/// The processor holds its own reference to `lease_store`; the caller may reuse
/// the same `lease_store` across stop/restart cycles and free it once done.
#[no_mangle]
pub extern "C" fn cosmos_cfp_create_with_lease_store(
    monitored_driver: *const DriverHandle,
    monitored_container: *const ContainerRefHandle,
    lease_store: *const CfpLeaseStoreHandle,
    config: *const CosmosCfpConfig,
    out_cfp: *mut *mut CfpHandle,
    out_error: *mut *mut CosmosError,
) -> CosmosStatusCode {
    ffi_guard(
        CosmosErrorCode::CosmosErrorCodeInternalError.as_status_code(),
        || {
            let Some(lease_store) = CfpLeaseStoreHandle::inner_arc(lease_store) else {
                if !out_cfp.is_null() {
                    // SAFETY: caller guarantees `out_cfp` is writable when non-NULL.
                    unsafe { *out_cfp = ptr::null_mut() };
                }
                if !out_error.is_null() {
                    // SAFETY: caller guarantees `out_error` is writable when non-NULL.
                    unsafe { *out_error = ptr::null_mut() };
                }
                return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
            };
            let store: Arc<dyn ChangeFeedLeaseStore> =
                Arc::clone(&lease_store.inner) as Arc<dyn ChangeFeedLeaseStore>;
            create_cfp_with_store(
                monitored_driver,
                monitored_container,
                store,
                LeaseStoreKind::Custom,
                config,
                out_cfp,
                out_error,
            )
        },
    )
}

/// Submits [`DriverProcessorRuntime::start`] onto `queue`.
///
/// Delivers an `OK` completion on success or an `ERROR` completion on bootstrap
/// or validation failure. Free the returned handle with
/// [`crate::completion::cosmos_operation_handle_free`].
#[no_mangle]
pub extern "C" fn cosmos_cfp_start(
    cfp: *const CfpHandle,
    queue: *mut CompletionQueue,
    user_data: isize,
    out_pre_error: *mut CosmosStatusCode,
) -> *mut OperationHandle {
    ffi_guard(ptr::null_mut(), || {
        let Some(cfp) = CfpHandle::inner_arc(cfp) else {
            write_pre_error(
                out_pre_error,
                CosmosErrorCode::CosmosErrorCodeInvalidArgument,
            );
            return ptr::null_mut();
        };
        let (ctx, op_handle) = match pre_flight_spawn(queue, user_data) {
            Ok(pair) => pair,
            Err(code) => {
                write_pre_error(out_pre_error, code);
                return ptr::null_mut();
            }
        };
        write_pre_error(out_pre_error, CosmosErrorCode::CosmosErrorCodeSuccess);
        let runtime = Arc::clone(ctx.queue.runtime());
        spawn_completion_task(
            ctx,
            runtime,
            move |ud, op_inner, include_details| async move {
                match cfp.inner.start().await {
                    Ok(()) => PendingCompletion::ok_response(ud, op_inner, None, None),
                    Err(err) => PendingCompletion::error(ud, op_inner, err, include_details),
                }
            },
        );
        op_handle
    })
}

/// Submits [`DriverProcessorRuntime::next_batch`] onto `queue`.
///
/// When a batch is available, the completion has `outcome == OK`,
/// [`crate::completion::cosmos_completion_cfp_batch`] returns a non-NULL
/// `cosmos_cfp_batch_t *`, `completion.body` / `body_len` mirrors the JSON array
/// payload `[item0,...]`, and
/// [`crate::completion::cosmos_completion_take_cfp_batch_ack`] detaches the
/// `cosmos_cfp_batch_ack_t *` handle.
///
/// When the processor has stopped (`None`), the completion has `outcome == OK`
/// with `cosmos_completion_cfp_batch(&c) == NULL` and `body == NULL` (clean EOF).
#[no_mangle]
pub extern "C" fn cosmos_cfp_next_batch(
    cfp: *const CfpHandle,
    queue: *mut CompletionQueue,
    user_data: isize,
    out_pre_error: *mut CosmosStatusCode,
) -> *mut OperationHandle {
    ffi_guard(ptr::null_mut(), || {
        let Some(cfp) = CfpHandle::inner_arc(cfp) else {
            write_pre_error(
                out_pre_error,
                CosmosErrorCode::CosmosErrorCodeInvalidArgument,
            );
            return ptr::null_mut();
        };
        let (ctx, op_handle) = match pre_flight_spawn(queue, user_data) {
            Ok(pair) => pair,
            Err(code) => {
                write_pre_error(out_pre_error, code);
                return ptr::null_mut();
            }
        };
        write_pre_error(out_pre_error, CosmosErrorCode::CosmosErrorCodeSuccess);
        let runtime = Arc::clone(ctx.queue.runtime());
        spawn_completion_task(
            ctx,
            runtime,
            move |ud, op_inner, _include_details| async move {
                match cfp.inner.next_batch().await {
                    Some(batch) => PendingCompletion::ok_cfp_batch(ud, op_inner, batch),
                    None => PendingCompletion::ok_response(ud, op_inner, None, None),
                }
            },
        );
        op_handle
    })
}

/// Submits [`BatchAckHandle::ack`] onto `queue` and consumes `ack`.
///
/// `ack` is **always** consumed when non-NULL, even if pre-flight queue
/// validation fails (in which case the handle is dropped cleanly without
/// advancing the checkpoint so its poller permit is never leaked). Never pass
/// `ack` to any function after calling this entry point.
#[no_mangle]
pub extern "C" fn cosmos_cfp_batch_ack(
    ack: *mut CfpBatchAckHandle,
    callback_duration_ms: u64,
    queue: *mut CompletionQueue,
    user_data: isize,
    out_pre_error: *mut CosmosStatusCode,
) -> *mut OperationHandle {
    ffi_guard(ptr::null_mut(), || {
        let Some(ack_handle) = CfpBatchAckHandle::take_raw(ack) else {
            write_pre_error(
                out_pre_error,
                CosmosErrorCode::CosmosErrorCodeInvalidArgument,
            );
            return ptr::null_mut();
        };
        let (ctx, op_handle) = match pre_flight_spawn(queue, user_data) {
            Ok(pair) => pair,
            Err(code) => {
                // `ack_handle` drops here, releasing the permit without advancing progress.
                write_pre_error(out_pre_error, code);
                return ptr::null_mut();
            }
        };
        write_pre_error(out_pre_error, CosmosErrorCode::CosmosErrorCodeSuccess);
        let runtime = Arc::clone(ctx.queue.runtime());
        let duration = Duration::from_millis(callback_duration_ms);
        spawn_completion_task(
            ctx,
            runtime,
            move |ud, op_inner, _include_details| async move {
                ack_handle.ack(duration).await;
                PendingCompletion::ok_response(ud, op_inner, None, None)
            },
        );
        op_handle
    })
}

/// Synchronously abandons a batch for at-least-once replay and consumes `ack`.
///
/// `reason` is an optional counted UTF-8 string (`NULL / 0` defaults to
/// `"abandoned"`). `ack` is always consumed when non-NULL, even if `reason` is
/// malformed, so its poller permit is never leaked.
#[no_mangle]
pub extern "C" fn cosmos_cfp_batch_abandon(
    ack: *mut CfpBatchAckHandle,
    reason: CosmosStringView,
) -> CosmosStatusCode {
    ffi_guard(
        CosmosErrorCode::CosmosErrorCodeInternalError.as_status_code(),
        || {
            let Some(ack_handle) = CfpBatchAckHandle::take_raw(ack) else {
                return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
            };
            // SAFETY: input view remains live for this call.
            match unsafe {
                optional_text(reason, CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
            } {
                Ok(maybe_reason) => {
                    let label = maybe_reason
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("abandoned");
                    ack_handle.abandon(label);
                    COSMOS_STATUS_SUCCESS
                }
                Err(code) => {
                    ack_handle.abandon("abandoned");
                    code.as_status_code()
                }
            }
        },
    )
}

/// Submits [`DriverProcessorRuntime::stop`] onto `queue`.
///
/// Cooperatively flushes Deferred checkpoints, releases owned leases, joins
/// background tasks, and causes any in-flight [`cosmos_cfp_next_batch`] to
/// complete with clean EOF.
#[no_mangle]
pub extern "C" fn cosmos_cfp_stop(
    cfp: *const CfpHandle,
    queue: *mut CompletionQueue,
    user_data: isize,
    out_pre_error: *mut CosmosStatusCode,
) -> *mut OperationHandle {
    ffi_guard(ptr::null_mut(), || {
        let Some(cfp) = CfpHandle::inner_arc(cfp) else {
            write_pre_error(
                out_pre_error,
                CosmosErrorCode::CosmosErrorCodeInvalidArgument,
            );
            return ptr::null_mut();
        };
        let (ctx, op_handle) = match pre_flight_spawn(queue, user_data) {
            Ok(pair) => pair,
            Err(code) => {
                write_pre_error(out_pre_error, code);
                return ptr::null_mut();
            }
        };
        write_pre_error(out_pre_error, CosmosErrorCode::CosmosErrorCodeSuccess);
        let runtime = Arc::clone(ctx.queue.runtime());
        spawn_completion_task(
            ctx,
            runtime,
            move |ud, op_inner, include_details| async move {
                match cfp.inner.stop().await {
                    Ok(()) => PendingCompletion::ok_response(ud, op_inner, None, None),
                    Err(err) => PendingCompletion::error(ud, op_inner, err, include_details),
                }
            },
        );
        op_handle
    })
}

/// Frees a `cosmos_cfp_t *` handle without blocking. NULL is a no-op.
///
/// Signals best-effort cancellation so any in-flight `next_batch` completes
/// with EOF even if [`cosmos_cfp_stop`] was not called first.
#[no_mangle]
pub extern "C" fn cosmos_cfp_free(cfp: *mut CfpHandle) {
    ffi_guard((), || {
        if let Some(handle) = CfpHandle::inner_arc(cfp) {
            handle.inner.request_cancel();
        }
        CfpHandle::drop_raw(cfp);
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// FFI: Tier B host-polled lease store
// ─────────────────────────────────────────────────────────────────────────────

/// Creates a host-polled pluggable lease store handle (`cosmos_cfp_lease_store_t`).
///
/// Drive pending requests by calling [`cosmos_cfp_lease_store_next_op`] on a
/// completion queue and resolving each request synchronously with
/// [`cosmos_cfp_lease_store_complete_op`]. Free with
/// [`cosmos_cfp_lease_store_free`].
#[no_mangle]
pub extern "C" fn cosmos_cfp_lease_store_create() -> *mut CfpLeaseStoreHandle {
    ffi_guard(ptr::null_mut(), || {
        CfpLeaseStoreHandle::into_raw(FfiLeaseStore::new())
    })
}

/// Submits an async wait for the next pending lease-store operation onto `queue`.
///
/// When an operation is pending, the completion has `outcome == OK` and
/// [`crate::completion::cosmos_completion_cfp_lease_op`] returns a non-NULL
/// `cosmos_cfp_lease_op_t *`. When the store is closed via
/// [`cosmos_cfp_lease_store_close`] or [`cosmos_cfp_lease_store_free`], the
/// completion has `outcome == OK` with `cosmos_completion_cfp_lease_op(&c) == NULL`
/// (clean EOF).
#[no_mangle]
pub extern "C" fn cosmos_cfp_lease_store_next_op(
    store: *const CfpLeaseStoreHandle,
    queue: *mut CompletionQueue,
    user_data: isize,
    out_pre_error: *mut CosmosStatusCode,
) -> *mut OperationHandle {
    ffi_guard(ptr::null_mut(), || {
        let Some(store) = CfpLeaseStoreHandle::inner_arc(store) else {
            write_pre_error(
                out_pre_error,
                CosmosErrorCode::CosmosErrorCodeInvalidArgument,
            );
            return ptr::null_mut();
        };
        let (ctx, op_handle) = match pre_flight_spawn(queue, user_data) {
            Ok(pair) => pair,
            Err(code) => {
                write_pre_error(out_pre_error, code);
                return ptr::null_mut();
            }
        };
        write_pre_error(out_pre_error, CosmosErrorCode::CosmosErrorCodeSuccess);
        let runtime = Arc::clone(ctx.queue.runtime());
        spawn_completion_task(
            ctx,
            runtime,
            move |ud, op_inner, _include_details| async move {
                match store.inner.next_op().await {
                    Some(op) => PendingCompletion::ok_cfp_lease_op(ud, op_inner, op),
                    None => PendingCompletion::ok_response(ud, op_inner, None, None),
                }
            },
        );
        op_handle
    })
}

/// Synchronously completes one pending pluggable lease-store operation `op_id`.
///
/// Copies all fields from `result` before returning and wakes the awaiting
/// Rust `ChangeFeedLeaseStore` call. Returns:
/// - `COSMOS_STATUS_SUCCESS` (`0`) when delivered.
/// - `400` / `CLIENT_FFI_*` when `store` or `result` is NULL, `op_id == 0`, or
///   `result` is malformed or incompatible with the pending operation's kind.
/// - `404` (`COSMOS_STATUS_HTTP(rc) == 404`) if `op_id` is no longer pending
///   (already completed, cancelled, or store closed).
#[no_mangle]
pub extern "C" fn cosmos_cfp_lease_store_complete_op(
    store: *const CfpLeaseStoreHandle,
    op_id: u64,
    result: *const CosmosCfpLeaseOpResult,
) -> CosmosStatusCode {
    ffi_guard(
        CosmosErrorCode::CosmosErrorCodeInternalError.as_status_code(),
        || {
            if op_id == 0 || result.is_null() {
                return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
            }
            let Some(store) = CfpLeaseStoreHandle::inner_arc(store) else {
                return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
            };

            let kind = {
                let pending = store.inner.pending.lock_recover();
                let Some(entry) = pending.get(&op_id) else {
                    return CosmosStatusCode::from_status(CosmosStatus::new(StatusCode::NotFound));
                };
                entry.kind
            };

            // Validate and copy host buffers before removing `op_id` so a
            // malformed response never strands the awaiting Rust future.
            // SAFETY: `result` is non-NULL and readable for this call.
            let decoded = match unsafe { decode_lease_op_result(kind, result) } {
                Ok(resp) => resp,
                Err(code) => return code.as_status_code(),
            };

            let entry = store.inner.pending.lock_recover().remove(&op_id);
            let Some(entry) = entry else {
                return CosmosStatusCode::from_status(CosmosStatus::new(StatusCode::NotFound));
            };

            if entry.tx.send(decoded).is_ok() {
                COSMOS_STATUS_SUCCESS
            } else {
                CosmosStatusCode::from_status(CosmosStatus::new(StatusCode::NotFound))
            }
        },
    )
}

/// Closes a host-polled pluggable lease store without freeing its handle.
///
/// Idempotent. Wakes any in-flight [`cosmos_cfp_lease_store_next_op`] with
/// clean EOF and fails any awaiting Rust lease-store calls with a permanent
/// error. NULL is a no-op.
#[no_mangle]
pub extern "C" fn cosmos_cfp_lease_store_close(store: *const CfpLeaseStoreHandle) {
    ffi_guard((), || {
        if let Some(store) = CfpLeaseStoreHandle::inner_arc(store) {
            store.inner.close();
        }
    });
}

/// Closes and frees a `cosmos_cfp_lease_store_t *` handle without blocking.
/// NULL is a no-op.
#[no_mangle]
pub extern "C" fn cosmos_cfp_lease_store_free(store: *mut CfpLeaseStoreHandle) {
    ffi_guard((), || {
        if let Some(handle) = CfpLeaseStoreHandle::inner_arc(store) {
            handle.inner.close();
        }
        CfpLeaseStoreHandle::drop_raw(store);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        completion::{
            cosmos_completion_cfp_batch, cosmos_completion_cfp_lease_op,
            cosmos_completion_queue_create, cosmos_completion_queue_free,
            cosmos_completion_queue_free_completions, cosmos_completion_queue_shutdown,
            cosmos_completion_queue_wait, cosmos_completion_take_cfp_batch_ack,
            cosmos_operation_handle_free, CosmosCompletion, CosmosCompletionOutcome,
        },
        container_ref::{cosmos_container_ref_free, cosmos_driver_resolve_container_blocking},
        driver::cosmos_driver_free,
        error::cosmos_error_free,
        runtime::{cosmos_runtime_free, RuntimeContext},
        string::view,
    };
    use azure_data_cosmos_driver::{
        in_memory_emulator::{
            ConsistencyLevel, ContainerConfig, InMemoryEmulatorHttpClient, VirtualAccountConfig,
            VirtualRegion,
        },
        models::{
            AccountReference, CosmosOperation, ItemReference, PartitionKey, PartitionKeyDefinition,
        },
        options::{DriverOptions, OperationOptions},
    };
    use std::{collections::HashSet, mem::MaybeUninit, sync::atomic::AtomicUsize, thread};
    use url::Url;

    const GATEWAY_URL: &str = "https://eastus.emulator.local";
    const ACCOUNT_KEY: &str = "ZW11bGF0b3Ita2V5";
    const DB_NAME: &str = "cfpdb";
    const MONITORED_COLL: &str = "monitored";
    const LEASE_COLL: &str = "leases";

    struct EmulatorFixture {
        runtime: *mut RuntimeContext,
        driver: *mut DriverHandle,
        monitored: *mut ContainerRefHandle,
        leases: *mut ContainerRefHandle,
    }

    impl EmulatorFixture {
        fn new(with_lease_container: bool) -> Self {
            Self::new_with_partitions(2, with_lease_container)
        }

        fn new_with_partitions(partition_count: u32, with_lease_container: bool) -> Self {
            let endpoint = Url::parse(GATEWAY_URL).unwrap();
            let config =
                VirtualAccountConfig::new(vec![VirtualRegion::new("East US", endpoint.clone())])
                    .unwrap()
                    .with_consistency(ConsistencyLevel::Session);
            let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
            emulator.store().create_database(DB_NAME);
            emulator.store().create_container_with_config(
                DB_NAME,
                MONITORED_COLL,
                PartitionKeyDefinition::new(vec!["/pk".into()]),
                ContainerConfig::new()
                    .with_partition_count(partition_count)
                    .build()
                    .unwrap(),
            );
            if with_lease_container {
                emulator.store().create_container_with_config(
                    DB_NAME,
                    LEASE_COLL,
                    PartitionKeyDefinition::new(vec!["/id".into()]),
                    ContainerConfig::new()
                        .with_partition_count(1)
                        .build()
                        .unwrap(),
                );
            }

            let tokio = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();

            let (driver_runtime, driver) = tokio.block_on(async {
                let driver_runtime = emulator.runtime_builder().build().await.unwrap();
                let account = AccountReference::with_account_key(endpoint, ACCOUNT_KEY);
                let driver = driver_runtime
                    .create_driver(DriverOptions::builder(account).build())
                    .await
                    .unwrap();
                (driver_runtime, driver)
            });

            let runtime = Arc::into_raw(Arc::new(RuntimeContext {
                tokio: std::mem::ManuallyDrop::new(tokio),
                driver: driver_runtime,
            })) as *mut RuntimeContext;
            let driver = DriverHandle::from_arc_into_raw(Arc::new(DriverHandle { inner: driver }));

            let mut monitored = ptr::null_mut();
            let mut err = ptr::null_mut();
            let rc = cosmos_driver_resolve_container_blocking(
                runtime,
                driver,
                view(DB_NAME.as_bytes()),
                view(MONITORED_COLL.as_bytes()),
                &mut monitored,
                &mut err,
            );
            assert_eq!(
                rc, COSMOS_STATUS_SUCCESS,
                "monitored container must resolve"
            );
            assert!(err.is_null());

            let mut leases = ptr::null_mut();
            if with_lease_container {
                let rc = cosmos_driver_resolve_container_blocking(
                    runtime,
                    driver,
                    view(DB_NAME.as_bytes()),
                    view(LEASE_COLL.as_bytes()),
                    &mut leases,
                    &mut err,
                );
                assert_eq!(rc, COSMOS_STATUS_SUCCESS, "lease container must resolve");
                assert!(err.is_null());
            }

            Self {
                runtime,
                driver,
                monitored,
                leases,
            }
        }

        fn write_item(&self, id: &str, pk: &str) {
            let rt = RuntimeContext::inner_arc(self.runtime).unwrap();
            let drv = DriverHandle::inner_arc(self.driver).unwrap();
            let container = ContainerRefHandle::from_ptr(self.monitored)
                .unwrap()
                .inner
                .clone();
            let body = serde_json::json!({ "id": id, "pk": pk });
            rt.tokio
                .block_on(
                    drv.inner.execute_singleton_operation(
                        CosmosOperation::create_item(ItemReference::from_name(
                            &container,
                            PartitionKey::from(pk.to_owned()),
                            id.to_owned(),
                        ))
                        .with_body(serde_json::to_vec(&body).unwrap()),
                        OperationOptions::default(),
                    ),
                )
                .expect("create_item must succeed");
        }
    }

    impl Drop for EmulatorFixture {
        fn drop(&mut self) {
            cosmos_container_ref_free(self.leases);
            cosmos_container_ref_free(self.monitored);
            cosmos_driver_free(self.driver);
            cosmos_runtime_free(self.runtime);
        }
    }

    fn wait_one_completion(queue: *mut CompletionQueue, timeout_ms: u32) -> CosmosCompletion {
        let mut slot = MaybeUninit::<CosmosCompletion>::uninit();
        let n = cosmos_completion_queue_wait(queue, slot.as_mut_ptr(), 1, timeout_ms);
        assert_eq!(n, 1, "expected 1 completion within {timeout_ms}ms");
        // SAFETY: `cosmos_completion_queue_wait` initialized 1 slot.
        unsafe { slot.assume_init() }
    }

    fn copy_string_view(sv: CosmosStringView) -> String {
        if sv.data.is_null() || sv.len == 0 {
            return String::new();
        }
        // SAFETY: borrowed view is valid while owning completion is alive.
        let bytes = unsafe { std::slice::from_raw_parts(sv.data, sv.len) };
        std::str::from_utf8(bytes).unwrap().to_owned()
    }

    fn extract_batch_item_ids(batch: &CosmosCfpBatch) -> Vec<String> {
        // SAFETY: `items` points to `items_len` readable `CosmosCfpItemBytes`.
        let items = unsafe { std::slice::from_raw_parts(batch.items, batch.items_len) };
        items
            .iter()
            .map(|item| {
                // SAFETY: each item slice is readable until completion free.
                let bytes = unsafe { std::slice::from_raw_parts(item.data, item.len) };
                let value: serde_json::Value = serde_json::from_slice(bytes).unwrap();
                value
                    .get("current")
                    .and_then(|cur| cur.get("id"))
                    .or_else(|| value.get("id"))
                    .and_then(serde_json::Value::as_str)
                    .expect("change feed item must carry an id")
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn tier_a_cosmos_lease_store_e2e_create_start_abandon_replay_ack_stop_free() {
        let fixture = EmulatorFixture::new(true);
        let queue = cosmos_completion_queue_create(fixture.runtime, ptr::null());
        assert!(!queue.is_null());

        let mut cfg = cosmos_cfp_config_default();
        cfg.workload_name = view(b"tier-a-smoke");
        cfg.worker_name = view(b"worker-a");
        cfg.feed_mode = CosmosCfpFeedMode::CosmosCfpFeedModeLatestVersion as i32;
        cfg.checkpoint_policy = CosmosCfpCheckpointPolicy::CosmosCfpCheckpointPolicyEager as i32;
        cfg.start_from = CosmosCfpStartFrom::CosmosCfpStartFromBeginning as i32;
        cfg.feed_poll_delay_ms = 20;
        cfg.lease_renew_interval_ms = 1_000;
        cfg.lease_expiration_interval_ms = 2_000;
        cfg.max_item_count = 10;

        let mut cfp = ptr::null_mut();
        let mut err = ptr::null_mut();
        let rc = cosmos_cfp_create(
            fixture.driver,
            fixture.monitored,
            fixture.driver,
            fixture.leases,
            &cfg,
            &mut cfp,
            &mut err,
        );
        assert_eq!(rc, COSMOS_STATUS_SUCCESS);
        assert!(!cfp.is_null());
        assert!(err.is_null());

        // Start processor.
        let mut pre_err = CosmosStatusCode(-1);
        let start_op = cosmos_cfp_start(cfp, queue, 101, &mut pre_err);
        assert!(!start_op.is_null());
        assert_eq!(pre_err, COSMOS_STATUS_SUCCESS);
        let mut start_c = wait_one_completion(queue, 10_000);
        assert_eq!(
            start_c.outcome,
            CosmosCompletionOutcome::CosmosCompletionOutcomeOk
        );
        assert_eq!(start_c.status, COSMOS_STATUS_SUCCESS);
        assert_eq!(start_c.user_data, 101);
        cosmos_completion_queue_free_completions(&mut start_c, 1);
        cosmos_operation_handle_free(start_op);

        // Write two items to the same partition so both land in one batch.
        fixture.write_item("item-1", "pk-same");
        fixture.write_item("item-2", "pk-same");

        // Receive first batch, verify per-item slices + JSON array payload + diagnostics.
        let batch_op_1 = cosmos_cfp_next_batch(cfp, queue, 201, &mut pre_err);
        assert!(!batch_op_1.is_null());
        assert_eq!(pre_err, COSMOS_STATUS_SUCCESS);
        let mut batch_c_1 = wait_one_completion(queue, 10_000);
        assert_eq!(
            batch_c_1.outcome,
            CosmosCompletionOutcome::CosmosCompletionOutcomeOk
        );
        assert_eq!(batch_c_1.user_data, 201);
        assert!(!batch_c_1.diagnostics.is_null());

        let batch_ptr_1 = cosmos_completion_cfp_batch(&batch_c_1);
        assert!(!batch_ptr_1.is_null());
        // SAFETY: borrowed from live completion.
        let batch_1 = unsafe { &*batch_ptr_1 };
        let lease_token_1 = copy_string_view(batch_1.lease_token);
        assert!(!lease_token_1.is_empty());
        let first_ids = extract_batch_item_ids(batch_1);
        assert!(!first_ids.is_empty());

        // Verify JSON array payload matches both `batch.payload` and `completion.body`.
        assert_eq!(batch_1.payload, batch_c_1.body);
        assert_eq!(batch_1.payload_len, batch_c_1.body_len);
        // SAFETY: payload is valid while completion is live.
        let payload_json: Vec<serde_json::Value> = serde_json::from_slice(unsafe {
            std::slice::from_raw_parts(batch_1.payload, batch_1.payload_len)
        })
        .expect("concatenated payload must be a valid JSON array");
        assert_eq!(payload_json.len(), first_ids.len());

        // Detach ack handle once; second take must return NULL.
        let ack_1 = cosmos_completion_take_cfp_batch_ack(&mut batch_c_1);
        assert!(!ack_1.is_null());
        assert!(cosmos_completion_take_cfp_batch_ack(&mut batch_c_1).is_null());
        cosmos_completion_queue_free_completions(&mut batch_c_1, 1);
        cosmos_operation_handle_free(batch_op_1);

        // Abandon batch -> forces at-least-once replay without advancing checkpoint.
        assert_eq!(
            cosmos_cfp_batch_abandon(ack_1, view(b"simulated_failure")),
            COSMOS_STATUS_SUCCESS
        );

        // Next batch must replay the exact same items on the same lease token.
        let batch_op_2 = cosmos_cfp_next_batch(cfp, queue, 202, &mut pre_err);
        assert!(!batch_op_2.is_null());
        let mut batch_c_2 = wait_one_completion(queue, 10_000);
        assert_eq!(
            batch_c_2.outcome,
            CosmosCompletionOutcome::CosmosCompletionOutcomeOk
        );
        let batch_ptr_2 = cosmos_completion_cfp_batch(&batch_c_2);
        assert!(!batch_ptr_2.is_null());
        // SAFETY: borrowed from live completion.
        let batch_2 = unsafe { &*batch_ptr_2 };
        assert_eq!(copy_string_view(batch_2.lease_token), lease_token_1);
        let replayed_ids = extract_batch_item_ids(batch_2);
        assert_eq!(replayed_ids, first_ids);

        let ack_2 = cosmos_completion_take_cfp_batch_ack(&mut batch_c_2);
        assert!(!ack_2.is_null());
        cosmos_completion_queue_free_completions(&mut batch_c_2, 1);
        cosmos_operation_handle_free(batch_op_2);

        // Acknowledge replayed batch.
        let ack_op = cosmos_cfp_batch_ack(ack_2, 12, queue, 301, &mut pre_err);
        assert!(!ack_op.is_null());
        assert_eq!(pre_err, COSMOS_STATUS_SUCCESS);
        let mut ack_c = wait_one_completion(queue, 10_000);
        assert_eq!(
            ack_c.outcome,
            CosmosCompletionOutcome::CosmosCompletionOutcomeOk
        );
        assert_eq!(ack_c.user_data, 301);
        cosmos_completion_queue_free_completions(&mut ack_c, 1);
        cosmos_operation_handle_free(ack_op);

        // Drain any second batch if item-1 and item-2 arrived separately.
        let mut seen: HashSet<String> = replayed_ids.into_iter().collect();
        while seen.len() < 2 {
            let op = cosmos_cfp_next_batch(cfp, queue, 205, &mut pre_err);
            assert!(!op.is_null());
            let mut c = wait_one_completion(queue, 10_000);
            let b = cosmos_completion_cfp_batch(&c);
            assert!(!b.is_null());
            // SAFETY: borrowed from live completion.
            for id in extract_batch_item_ids(unsafe { &*b }) {
                seen.insert(id);
            }
            let ack = cosmos_completion_take_cfp_batch_ack(&mut c);
            cosmos_completion_queue_free_completions(&mut c, 1);
            cosmos_operation_handle_free(op);
            let a_op = cosmos_cfp_batch_ack(ack, 1, queue, 305, &mut pre_err);
            let mut a_c = wait_one_completion(queue, 10_000);
            assert_eq!(
                a_c.outcome,
                CosmosCompletionOutcome::CosmosCompletionOutcomeOk
            );
            cosmos_completion_queue_free_completions(&mut a_c, 1);
            cosmos_operation_handle_free(a_op);
        }
        assert_eq!(
            seen,
            HashSet::from(["item-1".to_owned(), "item-2".to_owned()])
        );

        // Pending next_batch resolves with clean EOF when stop runs.
        let eof_op = cosmos_cfp_next_batch(cfp, queue, 299, &mut pre_err);
        assert!(!eof_op.is_null());
        let stop_op = cosmos_cfp_stop(cfp, queue, 401, &mut pre_err);
        assert!(!stop_op.is_null());

        let mut saw_eof = false;
        let mut saw_stop = false;
        for _ in 0..2 {
            let mut c = wait_one_completion(queue, 10_000);
            assert_eq!(
                c.outcome,
                CosmosCompletionOutcome::CosmosCompletionOutcomeOk
            );
            assert_eq!(c.status, COSMOS_STATUS_SUCCESS);
            match c.user_data {
                299 => {
                    assert!(
                        cosmos_completion_cfp_batch(&c).is_null(),
                        "EOF batch must be NULL"
                    );
                    assert!(cosmos_completion_take_cfp_batch_ack(&mut c).is_null());
                    assert!(c.body.is_null());
                    assert_eq!(c.body_len, 0);
                    saw_eof = true;
                }
                401 => saw_stop = true,
                other => panic!("unexpected user_data {other}"),
            }
            cosmos_completion_queue_free_completions(&mut c, 1);
        }
        assert!(saw_eof && saw_stop);
        cosmos_operation_handle_free(eof_op);
        cosmos_operation_handle_free(stop_op);

        cosmos_cfp_free(cfp);
        cosmos_completion_queue_shutdown(queue);
        cosmos_completion_queue_free(queue);
    }

    #[test]
    fn tier_b_host_polled_map_lease_store_e2e_start_ingest_ack_stop_restart_without_replay() {
        let fixture = EmulatorFixture::new(false);
        let cfp_queue = cosmos_completion_queue_create(fixture.runtime, ptr::null());
        let store_queue = cosmos_completion_queue_create(fixture.runtime, ptr::null());
        assert!(!cfp_queue.is_null() && !store_queue.is_null());

        let store = cosmos_cfp_lease_store_create();
        assert!(!store.is_null());

        // Share raw pointers into the host lease-store poller thread via usize.
        let store_addr = store as usize;
        let store_queue_addr = store_queue as usize;
        let ops_handled = Arc::new(AtomicUsize::new(0));
        let ops_handled_clone = Arc::clone(&ops_handled);

        // Plain OS thread mimicking a Go goroutine driving the C ABI with zero reverse callbacks.
        let poller = thread::spawn(move || {
            let store_ptr = store_addr as *const CfpLeaseStoreHandle;
            let queue_ptr = store_queue_addr as *mut CompletionQueue;
            let mut records: HashMap<(String, String), (String, Vec<u8>)> = HashMap::new();
            let mut next_etag: u64 = 1;

            loop {
                let mut pre_err = CosmosStatusCode(-1);
                let op_handle =
                    cosmos_cfp_lease_store_next_op(store_ptr, queue_ptr, 900, &mut pre_err);
                assert!(!op_handle.is_null());
                assert_eq!(pre_err, COSMOS_STATUS_SUCCESS);

                let mut c = wait_one_completion(queue_ptr, 10_000);
                assert_eq!(
                    c.outcome,
                    CosmosCompletionOutcome::CosmosCompletionOutcomeOk
                );
                let op_ptr = cosmos_completion_cfp_lease_op(&c);
                if op_ptr.is_null() {
                    // Clean EOF: store closed.
                    cosmos_completion_queue_free_completions(&mut c, 1);
                    cosmos_operation_handle_free(op_handle);
                    break;
                }

                // SAFETY: borrowed from live completion `c`.
                let op = unsafe { &*op_ptr };
                ops_handled_clone.fetch_add(1, Ordering::Relaxed);

                let workload_key = copy_string_view(op.workload_key);
                let id = copy_string_view(op.id);
                let expected = copy_string_view(op.expected_concurrency_token);
                let payload = if op.payload.is_null() || op.payload_len == 0 {
                    Vec::new()
                } else {
                    // SAFETY: borrowed payload valid while completion is live.
                    unsafe { std::slice::from_raw_parts(op.payload, op.payload_len) }.to_vec()
                };

                let mut res = cosmos_cfp_lease_op_result_default();
                let owned_token: String;
                let mut owned_entries: Vec<(String, String, Vec<u8>)> = Vec::new();
                let mut ffi_records: Vec<CosmosCfpLeaseRecord> = Vec::new();

                match op.kind {
                    CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindValidate => {
                        res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeOk as i32;
                    }
                    CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindRead => {
                        if let Some((etag, bytes)) = records.get(&(workload_key, id.clone())) {
                            owned_entries.push((id, etag.clone(), bytes.clone()));
                            let (eid, etok, epayload) = &owned_entries[0];
                            ffi_records.push(CosmosCfpLeaseRecord {
                                id: view(eid.as_bytes()),
                                concurrency_token: view(etok.as_bytes()),
                                payload: epayload.as_ptr(),
                                payload_len: epayload.len(),
                            });
                            res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeOk as i32;
                            res.records = ffi_records.as_ptr();
                            res.records_len = 1;
                        } else {
                            res.outcome =
                                CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeNotFound as i32;
                        }
                    }
                    CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindList => {
                        for ((wk, rec_id), (etag, bytes)) in &records {
                            if wk == &workload_key {
                                owned_entries.push((rec_id.clone(), etag.clone(), bytes.clone()));
                            }
                        }
                        for (rec_id, etag, bytes) in &owned_entries {
                            ffi_records.push(CosmosCfpLeaseRecord {
                                id: view(rec_id.as_bytes()),
                                concurrency_token: view(etag.as_bytes()),
                                payload: bytes.as_ptr(),
                                payload_len: bytes.len(),
                            });
                        }
                        res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeOk as i32;
                        res.records = if ffi_records.is_empty() {
                            ptr::null()
                        } else {
                            ffi_records.as_ptr()
                        };
                        res.records_len = ffi_records.len();
                    }
                    CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindCreate => {
                        let key = (workload_key, id);
                        if let std::collections::hash_map::Entry::Vacant(entry) = records.entry(key)
                        {
                            owned_token = format!("etag-{next_etag}");
                            next_etag += 1;
                            entry.insert((owned_token.clone(), payload));
                            res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeOk as i32;
                            res.concurrency_token = view(owned_token.as_bytes());
                        } else {
                            res.outcome =
                                CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeAlreadyExists
                                    as i32;
                        }
                    }
                    CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindReplace => {
                        let key = (workload_key, id);
                        match records.get_mut(&key) {
                            None => {
                                res.outcome =
                                    CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeNotFound as i32;
                            }
                            Some((current_etag, current_payload)) if current_etag != &expected => {
                                let _ = current_payload;
                                res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeConcurrencyMismatch as i32;
                            }
                            Some((current_etag, current_payload)) => {
                                owned_token = format!("etag-{next_etag}");
                                next_etag += 1;
                                *current_etag = owned_token.clone();
                                *current_payload = payload;
                                res.outcome =
                                    CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeOk as i32;
                                res.concurrency_token = view(owned_token.as_bytes());
                            }
                        }
                    }
                    CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindDelete => {
                        let key = (workload_key, id);
                        match records.get(&key) {
                            None => {
                                res.outcome =
                                    CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeNotFound as i32;
                            }
                            Some((current_etag, _)) if current_etag != &expected => {
                                res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeConcurrencyMismatch as i32;
                            }
                            Some(_) => {
                                records.remove(&key);
                                res.outcome =
                                    CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeOk as i32;
                            }
                        }
                    }
                }

                let complete_rc = cosmos_cfp_lease_store_complete_op(store_ptr, op.op_id, &res);
                assert_eq!(
                    complete_rc, COSMOS_STATUS_SUCCESS,
                    "complete_op must succeed for op_id {}",
                    op.op_id
                );

                cosmos_completion_queue_free_completions(&mut c, 1);
                cosmos_operation_handle_free(op_handle);
            }
        });

        let run_worker = |worker_name: &[u8], expected_ids: HashSet<String>| {
            let mut cfg = cosmos_cfp_config_default();
            cfg.workload_name = view(b"tier-b-smoke");
            cfg.worker_name = view(worker_name);
            cfg.feed_mode = CosmosCfpFeedMode::CosmosCfpFeedModeLatestVersion as i32;
            cfg.checkpoint_policy =
                CosmosCfpCheckpointPolicy::CosmosCfpCheckpointPolicyEager as i32;
            cfg.start_from = CosmosCfpStartFrom::CosmosCfpStartFromBeginning as i32;
            cfg.feed_poll_delay_ms = 20;
            cfg.lease_renew_interval_ms = 1_000;
            cfg.lease_expiration_interval_ms = 2_000;
            cfg.max_item_count = 10;

            let mut cfp = ptr::null_mut();
            let mut err = ptr::null_mut();
            let rc = cosmos_cfp_create_with_lease_store(
                fixture.driver,
                fixture.monitored,
                store,
                &cfg,
                &mut cfp,
                &mut err,
            );
            assert_eq!(rc, COSMOS_STATUS_SUCCESS);
            assert!(!cfp.is_null() && err.is_null());

            let mut pre_err = CosmosStatusCode(-1);
            let start_op = cosmos_cfp_start(cfp, cfp_queue, 1, &mut pre_err);
            assert!(!start_op.is_null() && pre_err == COSMOS_STATUS_SUCCESS);
            let mut start_c = wait_one_completion(cfp_queue, 10_000);
            assert_eq!(
                start_c.outcome,
                CosmosCompletionOutcome::CosmosCompletionOutcomeOk
            );
            cosmos_completion_queue_free_completions(&mut start_c, 1);
            cosmos_operation_handle_free(start_op);

            let mut seen = Vec::new();
            while seen.len() < expected_ids.len() {
                let batch_op = cosmos_cfp_next_batch(cfp, cfp_queue, 2, &mut pre_err);
                assert!(!batch_op.is_null());
                let mut batch_c = wait_one_completion(cfp_queue, 10_000);
                assert_eq!(
                    batch_c.outcome,
                    CosmosCompletionOutcome::CosmosCompletionOutcomeOk
                );
                let batch_ptr = cosmos_completion_cfp_batch(&batch_c);
                assert!(!batch_ptr.is_null());
                // SAFETY: borrowed from live completion.
                seen.extend(extract_batch_item_ids(unsafe { &*batch_ptr }));
                let ack = cosmos_completion_take_cfp_batch_ack(&mut batch_c);
                assert!(!ack.is_null());
                cosmos_completion_queue_free_completions(&mut batch_c, 1);
                cosmos_operation_handle_free(batch_op);

                let ack_op = cosmos_cfp_batch_ack(ack, 3, cfp_queue, 3, &mut pre_err);
                assert!(!ack_op.is_null());
                let mut ack_c = wait_one_completion(cfp_queue, 10_000);
                assert_eq!(
                    ack_c.outcome,
                    CosmosCompletionOutcome::CosmosCompletionOutcomeOk
                );
                cosmos_completion_queue_free_completions(&mut ack_c, 1);
                cosmos_operation_handle_free(ack_op);
            }

            let seen_set: HashSet<String> = seen.iter().cloned().collect();
            assert_eq!(
                seen.len(),
                expected_ids.len(),
                "no duplicate or replayed items"
            );
            assert_eq!(seen_set, expected_ids);

            let stop_op = cosmos_cfp_stop(cfp, cfp_queue, 4, &mut pre_err);
            assert!(!stop_op.is_null());
            let mut stop_c = wait_one_completion(cfp_queue, 10_000);
            assert_eq!(
                stop_c.outcome,
                CosmosCompletionOutcome::CosmosCompletionOutcomeOk
            );
            cosmos_completion_queue_free_completions(&mut stop_c, 1);
            cosmos_operation_handle_free(stop_op);

            cosmos_cfp_free(cfp);
        };

        // Run 1: ingest initial items and persist checkpoints in the host map.
        fixture.write_item("doc-1", "pk-1");
        fixture.write_item("doc-2", "pk-1");
        run_worker(
            b"worker-1",
            HashSet::from(["doc-1".to_owned(), "doc-2".to_owned()]),
        );

        // Run 2: write a new item and restart a fresh processor sharing the host map.
        // Only "doc-3" must be delivered (zero replay of "doc-1"/"doc-2").
        fixture.write_item("doc-3", "pk-1");
        run_worker(b"worker-2", HashSet::from(["doc-3".to_owned()]));

        // Close store -> wakes poller thread with clean EOF.
        cosmos_cfp_lease_store_close(store);
        poller
            .join()
            .expect("lease store poller thread must exit cleanly");
        assert!(ops_handled.load(Ordering::Relaxed) >= 5);

        cosmos_cfp_lease_store_free(store);
        cosmos_completion_queue_shutdown(cfp_queue);
        cosmos_completion_queue_free(cfp_queue);
        cosmos_completion_queue_shutdown(store_queue);
        cosmos_completion_queue_free(store_queue);
    }

    #[test]
    fn config_validation_and_lease_store_error_paths() {
        let fixture = EmulatorFixture::new(true);

        // Invalid renew interval (< 1s) populates rich out_error with HTTP 400.
        let mut cfg = cosmos_cfp_config_default();
        cfg.workload_name = view(b"bad-cfg");
        cfg.worker_name = view(b"worker-1");
        cfg.lease_renew_interval_ms = 100;
        let mut cfp = ptr::null_mut();
        let mut err = ptr::null_mut();
        let rc = cosmos_cfp_create(
            fixture.driver,
            fixture.monitored,
            fixture.driver,
            fixture.leases,
            &cfg,
            &mut cfp,
            &mut err,
        );
        assert_eq!((rc.0 as u32) >> 16, 400);
        assert!(cfp.is_null());
        assert!(!err.is_null());
        cosmos_error_free(err);

        // Unknown op_id returns HTTP 404; closing store fails in-flight Rust calls permanently.
        let store = cosmos_cfp_lease_store_create();
        let ok_res = cosmos_cfp_lease_op_result_default();
        let rc = cosmos_cfp_lease_store_complete_op(store, 999_999, &ok_res);
        assert_eq!((rc.0 as u32) >> 16, 404);

        let rt = RuntimeContext::inner_arc(fixture.runtime).unwrap();
        let inner_store = CfpLeaseStoreHandle::inner_arc(store).unwrap();
        let inner_for_task = Arc::clone(&inner_store.inner);
        let handle = rt.tokio.spawn(async move {
            inner_for_task
                .validate(&LeaseStoreContext::background())
                .await
        });

        let queue = cosmos_completion_queue_create(fixture.runtime, ptr::null());
        let mut pre_err = CosmosStatusCode(-1);
        let next_op = cosmos_cfp_lease_store_next_op(store, queue, 1, &mut pre_err);
        let mut c = wait_one_completion(queue, 5_000);
        let op = unsafe { &*cosmos_completion_cfp_lease_op(&c) };
        assert_eq!(op.kind, CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindValidate);

        // Reject mismatched outcome (`AlreadyExists` is invalid for `Validate`) without stranding `op_id`.
        let mut bad_res = cosmos_cfp_lease_op_result_default();
        bad_res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeAlreadyExists as i32;
        assert_eq!(
            cosmos_cfp_lease_store_complete_op(store, op.op_id, &bad_res),
            CosmosErrorCode::CosmosErrorCodeInvalidOptionValue.as_status_code()
        );

        // Complete with structured transient error + retry_after + write_not_applied.
        let mut err_res = cosmos_cfp_lease_op_result_default();
        err_res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeError as i32;
        err_res.error_is_transient = 1;
        err_res.error_write_not_applied = 1;
        err_res.error_retry_after_ms = 250;
        err_res.error_message = view(b"throttled");
        assert_eq!(
            cosmos_cfp_lease_store_complete_op(store, op.op_id, &err_res),
            COSMOS_STATUS_SUCCESS
        );
        cosmos_completion_queue_free_completions(&mut c, 1);
        cosmos_operation_handle_free(next_op);

        let store_err = rt
            .tokio
            .block_on(handle)
            .unwrap()
            .expect_err("validate must surface error");
        assert!(store_err.is_transient());
        assert!(store_err.is_write_not_applied());
        assert_eq!(store_err.retry_after(), Some(Duration::from_millis(250)));
        assert!(store_err.to_string().contains("throttled"));

        // Closing store immediately fails subsequent calls with permanent error.
        cosmos_cfp_lease_store_close(store);
        let closed_err = rt
            .tokio
            .block_on(inner_store.inner.validate(&LeaseStoreContext::background()))
            .expect_err("closed store must fail");
        assert!(!closed_err.is_transient());
        assert!(closed_err.is_write_not_applied());

        // NULL frees are safe no-ops.
        cosmos_cfp_free(ptr::null_mut());
        cosmos_cfp_lease_store_free(ptr::null_mut());
        cosmos_cfp_lease_store_free(store);
        cosmos_completion_queue_shutdown(queue);
        cosmos_completion_queue_free(queue);
    }

    #[test]
    fn multi_worker_config_fields_validate_sentinels_and_driver_bounds() {
        let fixture = EmulatorFixture::new(true);

        let defaults = cosmos_cfp_config_default();
        assert_eq!(defaults.lease_acquire_interval_ms, -1);
        assert_eq!(defaults.min_scale_count, -1);
        assert_eq!(defaults.max_scale_count, -1);
        assert_eq!(defaults.max_leases_to_acquire_per_cycle, -1);

        let make_base = || {
            let mut cfg = cosmos_cfp_config_default();
            cfg.workload_name = view(b"mw-cfg-test");
            cfg.worker_name = view(b"worker-1");
            cfg.lease_renew_interval_ms = 1_000;
            cfg.lease_expiration_interval_ms = 2_000;
            cfg
        };

        // Pre-flight FFI sentinel rejections (< -1, or 0 for NonZero fields).
        let invalid_cases: Vec<CosmosCfpConfig> = vec![
            {
                let mut c = make_base();
                c.lease_acquire_interval_ms = -2;
                c
            },
            {
                let mut c = make_base();
                c.min_scale_count = -2;
                c
            },
            {
                let mut c = make_base();
                c.max_scale_count = 0;
                c
            },
            {
                let mut c = make_base();
                c.max_scale_count = -2;
                c
            },
            {
                let mut c = make_base();
                c.max_leases_to_acquire_per_cycle = 0;
                c
            },
            {
                let mut c = make_base();
                c.max_leases_to_acquire_per_cycle = -2;
                c
            },
        ];
        for cfg in invalid_cases {
            let mut cfp = ptr::null_mut();
            let mut err = ptr::null_mut();
            let rc = cosmos_cfp_create(
                fixture.driver,
                fixture.monitored,
                fixture.driver,
                fixture.leases,
                &cfg,
                &mut cfp,
                &mut err,
            );
            assert_eq!(
                rc,
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue.as_status_code()
            );
            assert!(cfp.is_null());
            assert!(err.is_null());
        }

        // Driver-level 400 validation (acquire interval bounds + min_scale_count > max_scale_count).
        let driver_400_cases: Vec<CosmosCfpConfig> = vec![
            {
                let mut c = make_base();
                c.lease_acquire_interval_ms = 500;
                c
            },
            {
                let mut c = make_base();
                c.lease_acquire_interval_ms = 1_500; // > expiration / 2 (1000)
                c
            },
            {
                let mut c = make_base();
                c.min_scale_count = 3;
                c.max_scale_count = 2;
                c
            },
        ];
        for cfg in driver_400_cases {
            let mut cfp = ptr::null_mut();
            let mut err = ptr::null_mut();
            let rc = cosmos_cfp_create(
                fixture.driver,
                fixture.monitored,
                fixture.driver,
                fixture.leases,
                &cfg,
                &mut cfp,
                &mut err,
            );
            assert_eq!((rc.0 as u32) >> 16, 400);
            assert!(cfp.is_null());
            assert!(!err.is_null());
            cosmos_error_free(err);
        }

        // Valid multi-worker settings propagate intact to the driver runtime.
        let mut valid = make_base();
        valid.lease_acquire_interval_ms = 1_000;
        valid.min_scale_count = 1;
        valid.max_scale_count = 2;
        valid.max_leases_to_acquire_per_cycle = 3;
        let mut cfp = ptr::null_mut();
        let mut err = ptr::null_mut();
        let rc = cosmos_cfp_create(
            fixture.driver,
            fixture.monitored,
            fixture.driver,
            fixture.leases,
            &valid,
            &mut cfp,
            &mut err,
        );
        assert_eq!(rc, COSMOS_STATUS_SUCCESS);
        assert!(!cfp.is_null() && err.is_null());

        let snapshot = CfpHandle::inner_arc(cfp).unwrap().inner.status();
        assert_eq!(
            snapshot.config.lease_acquire_interval,
            Duration::from_millis(1_000)
        );
        assert_eq!(snapshot.config.min_scale_count, 1);
        assert_eq!(snapshot.config.max_scale_count, NonZeroUsize::new(2));
        assert_eq!(
            snapshot.config.max_leases_to_acquire_per_cycle,
            NonZeroUsize::new(3)
        );

        cosmos_cfp_free(cfp);
    }

    /// Spawns a plain OS thread mimicking a Go host goroutine driving a
    /// `cosmos_cfp_lease_store_t` over an in-memory map with atomic CAS.
    fn spawn_host_map_lease_store_poller(
        store: *const CfpLeaseStoreHandle,
        store_queue: *mut CompletionQueue,
        ops_handled: Arc<AtomicUsize>,
    ) -> thread::JoinHandle<()> {
        let store_addr = store as usize;
        let store_queue_addr = store_queue as usize;

        thread::spawn(move || {
            let store_ptr = store_addr as *const CfpLeaseStoreHandle;
            let queue_ptr = store_queue_addr as *mut CompletionQueue;
            let mut records: HashMap<(String, String), (String, Vec<u8>)> = HashMap::new();
            let mut next_etag: u64 = 1;

            loop {
                let mut pre_err = CosmosStatusCode(-1);
                let op_handle =
                    cosmos_cfp_lease_store_next_op(store_ptr, queue_ptr, 900, &mut pre_err);
                assert!(!op_handle.is_null());
                assert_eq!(pre_err, COSMOS_STATUS_SUCCESS);

                let mut c = wait_one_completion(queue_ptr, 15_000);
                assert_eq!(
                    c.outcome,
                    CosmosCompletionOutcome::CosmosCompletionOutcomeOk
                );
                let op_ptr = cosmos_completion_cfp_lease_op(&c);
                if op_ptr.is_null() {
                    cosmos_completion_queue_free_completions(&mut c, 1);
                    cosmos_operation_handle_free(op_handle);
                    break;
                }

                // SAFETY: borrowed from live completion `c`.
                let op = unsafe { &*op_ptr };
                ops_handled.fetch_add(1, Ordering::Relaxed);

                let workload_key = copy_string_view(op.workload_key);
                let id = copy_string_view(op.id);
                let expected = copy_string_view(op.expected_concurrency_token);
                let payload = if op.payload.is_null() || op.payload_len == 0 {
                    Vec::new()
                } else {
                    // SAFETY: borrowed payload valid while completion is live.
                    unsafe { std::slice::from_raw_parts(op.payload, op.payload_len) }.to_vec()
                };

                let mut res = cosmos_cfp_lease_op_result_default();
                let owned_token: String;
                let mut owned_entries: Vec<(String, String, Vec<u8>)> = Vec::new();
                let mut ffi_records: Vec<CosmosCfpLeaseRecord> = Vec::new();

                match op.kind {
                    CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindValidate => {
                        res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeOk as i32;
                    }
                    CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindRead => {
                        if let Some((etag, bytes)) = records.get(&(workload_key, id.clone())) {
                            owned_entries.push((id, etag.clone(), bytes.clone()));
                            let (eid, etok, epayload) = &owned_entries[0];
                            ffi_records.push(CosmosCfpLeaseRecord {
                                id: view(eid.as_bytes()),
                                concurrency_token: view(etok.as_bytes()),
                                payload: epayload.as_ptr(),
                                payload_len: epayload.len(),
                            });
                            res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeOk as i32;
                            res.records = ffi_records.as_ptr();
                            res.records_len = 1;
                        } else {
                            res.outcome =
                                CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeNotFound as i32;
                        }
                    }
                    CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindList => {
                        for ((wk, rec_id), (etag, bytes)) in &records {
                            if wk == &workload_key {
                                owned_entries.push((rec_id.clone(), etag.clone(), bytes.clone()));
                            }
                        }
                        for (rec_id, etag, bytes) in &owned_entries {
                            ffi_records.push(CosmosCfpLeaseRecord {
                                id: view(rec_id.as_bytes()),
                                concurrency_token: view(etag.as_bytes()),
                                payload: bytes.as_ptr(),
                                payload_len: bytes.len(),
                            });
                        }
                        res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeOk as i32;
                        res.records = if ffi_records.is_empty() {
                            ptr::null()
                        } else {
                            ffi_records.as_ptr()
                        };
                        res.records_len = ffi_records.len();
                    }
                    CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindCreate => {
                        let key = (workload_key, id);
                        if let std::collections::hash_map::Entry::Vacant(entry) = records.entry(key)
                        {
                            owned_token = format!("etag-{next_etag}");
                            next_etag += 1;
                            entry.insert((owned_token.clone(), payload));
                            res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeOk as i32;
                            res.concurrency_token = view(owned_token.as_bytes());
                        } else {
                            res.outcome =
                                CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeAlreadyExists
                                    as i32;
                        }
                    }
                    CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindReplace => {
                        let key = (workload_key, id);
                        match records.get_mut(&key) {
                            None => {
                                res.outcome =
                                    CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeNotFound as i32;
                            }
                            Some((current_etag, _)) if current_etag != &expected => {
                                res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeConcurrencyMismatch as i32;
                            }
                            Some((current_etag, current_payload)) => {
                                owned_token = format!("etag-{next_etag}");
                                next_etag += 1;
                                *current_etag = owned_token.clone();
                                *current_payload = payload;
                                res.outcome =
                                    CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeOk as i32;
                                res.concurrency_token = view(owned_token.as_bytes());
                            }
                        }
                    }
                    CosmosCfpLeaseOpKind::CosmosCfpLeaseOpKindDelete => {
                        let key = (workload_key, id);
                        match records.get(&key) {
                            None => {
                                res.outcome =
                                    CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeNotFound as i32;
                            }
                            Some((current_etag, _)) if current_etag != &expected => {
                                res.outcome = CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeConcurrencyMismatch as i32;
                            }
                            Some(_) => {
                                records.remove(&key);
                                res.outcome =
                                    CosmosCfpLeaseOpOutcome::CosmosCfpLeaseOpOutcomeOk as i32;
                            }
                        }
                    }
                }

                let complete_rc = cosmos_cfp_lease_store_complete_op(store_ptr, op.op_id, &res);
                assert_eq!(
                    complete_rc, COSMOS_STATUS_SUCCESS,
                    "complete_op must succeed for op_id {}",
                    op.op_id
                );

                cosmos_completion_queue_free_completions(&mut c, 1);
                cosmos_operation_handle_free(op_handle);
            }
        })
    }

    fn start_cfp_sync(cfp: *const CfpHandle, queue: *mut CompletionQueue, cookie: isize) {
        let mut pre_err = CosmosStatusCode(-1);
        let op = cosmos_cfp_start(cfp, queue, cookie, &mut pre_err);
        assert!(!op.is_null() && pre_err == COSMOS_STATUS_SUCCESS);
        let mut c = wait_one_completion(queue, 15_000);
        assert_eq!(
            c.outcome,
            CosmosCompletionOutcome::CosmosCompletionOutcomeOk
        );
        cosmos_completion_queue_free_completions(&mut c, 1);
        cosmos_operation_handle_free(op);
    }

    fn stop_cfp_sync(cfp: *const CfpHandle, queue: *mut CompletionQueue, cookie: isize) {
        let mut pre_err = CosmosStatusCode(-1);
        let op = cosmos_cfp_stop(cfp, queue, cookie, &mut pre_err);
        assert!(!op.is_null() && pre_err == COSMOS_STATUS_SUCCESS);
        let mut c = wait_one_completion(queue, 15_000);
        assert_eq!(
            c.outcome,
            CosmosCompletionOutcome::CosmosCompletionOutcomeOk
        );
        cosmos_completion_queue_free_completions(&mut c, 1);
        cosmos_operation_handle_free(op);
    }

    /// Spawns an OS thread pulling batches from `cfp` via `cosmos_cfp_next_batch`
    /// and acknowledging them via `cosmos_cfp_batch_ack` until clean EOF.
    fn spawn_cfp_worker_puller(
        cfp: *const CfpHandle,
        queue: *mut CompletionQueue,
        delivered_ids: Arc<Mutex<HashSet<String>>>,
        delivered_leases: Arc<Mutex<HashSet<String>>>,
    ) -> thread::JoinHandle<()> {
        let cfp_addr = cfp as usize;
        let queue_addr = queue as usize;
        thread::spawn(move || {
            let cfp_ptr = cfp_addr as *const CfpHandle;
            let queue_ptr = queue_addr as *mut CompletionQueue;
            loop {
                let mut pre_err = CosmosStatusCode(-1);
                let batch_op = cosmos_cfp_next_batch(cfp_ptr, queue_ptr, 10, &mut pre_err);
                assert!(!batch_op.is_null() && pre_err == COSMOS_STATUS_SUCCESS);
                let mut batch_c = wait_one_completion(queue_ptr, 15_000);
                assert_eq!(
                    batch_c.outcome,
                    CosmosCompletionOutcome::CosmosCompletionOutcomeOk
                );

                let batch_ptr = cosmos_completion_cfp_batch(&batch_c);
                if batch_ptr.is_null() {
                    cosmos_completion_queue_free_completions(&mut batch_c, 1);
                    cosmos_operation_handle_free(batch_op);
                    break;
                }

                // SAFETY: borrowed from live completion.
                let batch = unsafe { &*batch_ptr };
                let lease_token = copy_string_view(batch.lease_token);
                let ids = extract_batch_item_ids(batch);
                delivered_leases.lock().unwrap().insert(lease_token);
                delivered_ids.lock().unwrap().extend(ids);

                let ack = cosmos_completion_take_cfp_batch_ack(&mut batch_c);
                assert!(!ack.is_null());
                cosmos_completion_queue_free_completions(&mut batch_c, 1);
                cosmos_operation_handle_free(batch_op);

                let ack_op = cosmos_cfp_batch_ack(ack, 1, queue_ptr, 11, &mut pre_err);
                assert!(!ack_op.is_null() && pre_err == COSMOS_STATUS_SUCCESS);
                let mut ack_c = wait_one_completion(queue_ptr, 15_000);
                assert_eq!(
                    ack_c.outcome,
                    CosmosCompletionOutcome::CosmosCompletionOutcomeOk
                );
                cosmos_completion_queue_free_completions(&mut ack_c, 1);
                cosmos_operation_handle_free(ack_op);
            }
        })
    }

    fn wait_for_condition(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(25));
        }
        pred()
    }

    #[test]
    fn multi_worker_tier_a_rebalances_and_delivers_all_changes() {
        let fixture = EmulatorFixture::new_with_partitions(4, true);
        let control_q = cosmos_completion_queue_create(fixture.runtime, ptr::null());
        let w1_q = cosmos_completion_queue_create(fixture.runtime, ptr::null());
        let w2_q = cosmos_completion_queue_create(fixture.runtime, ptr::null());

        for i in 0..24 {
            fixture.write_item(&format!("doc-{i}"), &format!("pk-{i}"));
        }

        let make_cfg = |worker: &'static [u8], max_scale: i32, max_per_cycle: i32| {
            let mut cfg = cosmos_cfp_config_default();
            cfg.workload_name = view(b"mw-tier-a");
            cfg.worker_name = view(worker);
            cfg.feed_mode = CosmosCfpFeedMode::CosmosCfpFeedModeLatestVersion as i32;
            cfg.checkpoint_policy =
                CosmosCfpCheckpointPolicy::CosmosCfpCheckpointPolicyEager as i32;
            cfg.start_from = CosmosCfpStartFrom::CosmosCfpStartFromBeginning as i32;
            cfg.feed_poll_delay_ms = 20;
            cfg.lease_renew_interval_ms = 1_000;
            cfg.lease_expiration_interval_ms = 2_000;
            cfg.lease_acquire_interval_ms = 1_000;
            cfg.max_scale_count = max_scale;
            cfg.max_leases_to_acquire_per_cycle = max_per_cycle;
            cfg.max_item_count = 4;
            cfg
        };

        let mut cfp1 = ptr::null_mut();
        let mut cfp2 = ptr::null_mut();
        let mut err = ptr::null_mut();
        let cfg1 = make_cfg(b"worker-1", -1, 4);
        assert_eq!(
            cosmos_cfp_create(
                fixture.driver,
                fixture.monitored,
                fixture.driver,
                fixture.leases,
                &cfg1,
                &mut cfp1,
                &mut err,
            ),
            COSMOS_STATUS_SUCCESS
        );
        let cfg2 = make_cfg(b"worker-2", 2, -1);
        assert_eq!(
            cosmos_cfp_create(
                fixture.driver,
                fixture.monitored,
                fixture.driver,
                fixture.leases,
                &cfg2,
                &mut cfp2,
                &mut err,
            ),
            COSMOS_STATUS_SUCCESS
        );

        let rt1 = CfpHandle::inner_arc(cfp1).unwrap();
        let rt2 = CfpHandle::inner_arc(cfp2).unwrap();

        let w1_ids = Arc::new(Mutex::new(HashSet::<String>::new()));
        let w2_ids = Arc::new(Mutex::new(HashSet::<String>::new()));
        let w1_leases = Arc::new(Mutex::new(HashSet::<String>::new()));
        let w2_leases = Arc::new(Mutex::new(HashSet::<String>::new()));

        // Start Worker 1 alone first so it owns all 4 leases.
        start_cfp_sync(cfp1, control_q, 1);
        let t1 = spawn_cfp_worker_puller(cfp1, w1_q, Arc::clone(&w1_ids), Arc::clone(&w1_leases));
        assert!(
            wait_for_condition(Duration::from_secs(10), || {
                rt1.inner.status().owned_lease_count == 4 && w1_ids.lock().unwrap().len() == 24
            }),
            "worker-1 must acquire all 4 leases and drain wave 1 (owned={}, seen={})",
            rt1.inner.status().owned_lease_count,
            w1_ids.lock().unwrap().len()
        );

        // Start Worker 2 with max_scale_count = 2 -> triggers active stealing to 2 + 2.
        start_cfp_sync(cfp2, control_q, 2);
        let t2 = spawn_cfp_worker_puller(cfp2, w2_q, Arc::clone(&w2_ids), Arc::clone(&w2_leases));
        assert!(
            wait_for_condition(Duration::from_secs(12), || {
                let s1 = rt1.inner.status().owned_lease_count;
                let s2 = rt2.inner.status().owned_lease_count;
                assert!(s2 <= 2, "worker-2 exceeded max_scale_count=2: {s2}");
                s1 == 2 && s2 == 2
            }),
            "active rebalancing must converge to 2 + 2 leases (w1={}, w2={})",
            rt1.inner.status().owned_lease_count,
            rt2.inner.status().owned_lease_count
        );

        // Wave 2: write 24 more items across all 4 partitions while balanced.
        for i in 24..48 {
            fixture.write_item(&format!("doc-{i}"), &format!("pk-{i}"));
        }

        let expected: HashSet<String> = (0..48).map(|i| format!("doc-{i}")).collect();
        assert!(
            wait_for_condition(Duration::from_secs(12), || {
                let union: HashSet<String> = w1_ids
                    .lock()
                    .unwrap()
                    .union(&w2_ids.lock().unwrap())
                    .cloned()
                    .collect();
                union.len() == 48
            }),
            "all 48 items must be delivered across both workers"
        );

        let union: HashSet<String> = w1_ids
            .lock()
            .unwrap()
            .union(&w2_ids.lock().unwrap())
            .cloned()
            .collect();
        assert_eq!(union, expected);
        assert!(!w1_leases.lock().unwrap().is_empty());
        assert!(
            !w2_leases.lock().unwrap().is_empty(),
            "worker-2 must actively deliver batches after stealing leases"
        );
        assert!(rt2.inner.status().owned_lease_count <= 2);

        stop_cfp_sync(cfp1, control_q, 3);
        stop_cfp_sync(cfp2, control_q, 4);
        t1.join().expect("worker-1 puller exits cleanly");
        t2.join().expect("worker-2 puller exits cleanly");

        drop(rt1);
        drop(rt2);
        cosmos_cfp_free(cfp1);
        cosmos_cfp_free(cfp2);
        for q in [w1_q, w2_q, control_q] {
            cosmos_completion_queue_shutdown(q);
            cosmos_completion_queue_free(q);
        }
    }

    #[test]
    fn multi_worker_tier_b_host_polled_lease_store_rebalances_with_max_scale_count() {
        let fixture = EmulatorFixture::new_with_partitions(4, false);
        let control_q = cosmos_completion_queue_create(fixture.runtime, ptr::null());
        let store_q = cosmos_completion_queue_create(fixture.runtime, ptr::null());
        let w1_q = cosmos_completion_queue_create(fixture.runtime, ptr::null());
        let w2_q = cosmos_completion_queue_create(fixture.runtime, ptr::null());

        let store = cosmos_cfp_lease_store_create();
        assert!(!store.is_null());
        let ops_handled = Arc::new(AtomicUsize::new(0));
        let store_poller =
            spawn_host_map_lease_store_poller(store, store_q, Arc::clone(&ops_handled));

        for i in 0..40 {
            fixture.write_item(&format!("item-{i}"), &format!("pk-{i}"));
        }

        let make_cfg = |worker: &'static [u8]| {
            let mut cfg = cosmos_cfp_config_default();
            cfg.workload_name = view(b"mw-tier-b");
            cfg.worker_name = view(worker);
            cfg.feed_mode = CosmosCfpFeedMode::CosmosCfpFeedModeLatestVersion as i32;
            cfg.checkpoint_policy =
                CosmosCfpCheckpointPolicy::CosmosCfpCheckpointPolicyEager as i32;
            cfg.start_from = CosmosCfpStartFrom::CosmosCfpStartFromBeginning as i32;
            cfg.feed_poll_delay_ms = 20;
            cfg.lease_renew_interval_ms = 1_000;
            cfg.lease_expiration_interval_ms = 2_000;
            cfg.lease_acquire_interval_ms = 1_000;
            cfg.max_scale_count = 2;
            cfg.max_leases_to_acquire_per_cycle = 2;
            cfg.max_item_count = 5;
            cfg
        };

        let mut cfp1 = ptr::null_mut();
        let mut cfp2 = ptr::null_mut();
        let mut err = ptr::null_mut();
        let cfg1 = make_cfg(b"tier-b-w1");
        let cfg2 = make_cfg(b"tier-b-w2");
        assert_eq!(
            cosmos_cfp_create_with_lease_store(
                fixture.driver,
                fixture.monitored,
                store,
                &cfg1,
                &mut cfp1,
                &mut err,
            ),
            COSMOS_STATUS_SUCCESS
        );
        assert_eq!(
            cosmos_cfp_create_with_lease_store(
                fixture.driver,
                fixture.monitored,
                store,
                &cfg2,
                &mut cfp2,
                &mut err,
            ),
            COSMOS_STATUS_SUCCESS
        );

        let rt1 = CfpHandle::inner_arc(cfp1).unwrap();
        let rt2 = CfpHandle::inner_arc(cfp2).unwrap();

        start_cfp_sync(cfp1, control_q, 1);
        start_cfp_sync(cfp2, control_q, 2);

        let w1_ids = Arc::new(Mutex::new(HashSet::<String>::new()));
        let w2_ids = Arc::new(Mutex::new(HashSet::<String>::new()));
        let w1_leases = Arc::new(Mutex::new(HashSet::<String>::new()));
        let w2_leases = Arc::new(Mutex::new(HashSet::<String>::new()));

        let t1 = spawn_cfp_worker_puller(cfp1, w1_q, Arc::clone(&w1_ids), Arc::clone(&w1_leases));
        let t2 = spawn_cfp_worker_puller(cfp2, w2_q, Arc::clone(&w2_ids), Arc::clone(&w2_leases));

        let expected: HashSet<String> = (0..40).map(|i| format!("item-{i}")).collect();
        assert!(
            wait_for_condition(Duration::from_secs(12), || {
                let s1 = rt1.inner.status().owned_lease_count;
                let s2 = rt2.inner.status().owned_lease_count;
                assert!(
                    s1 <= 2 && s2 <= 2,
                    "max_scale_count=2 exceeded: w1={s1}, w2={s2}"
                );
                let union: HashSet<String> = w1_ids
                    .lock()
                    .unwrap()
                    .union(&w2_ids.lock().unwrap())
                    .cloned()
                    .collect();
                s1 == 2 && s2 == 2 && union.len() == 40
            }),
            "both Tier B workers must balance to 2+2 leases and deliver all 40 items"
        );

        let union: HashSet<String> = w1_ids
            .lock()
            .unwrap()
            .union(&w2_ids.lock().unwrap())
            .cloned()
            .collect();
        assert_eq!(union, expected);
        assert_eq!(w1_leases.lock().unwrap().len(), 2);
        assert_eq!(w2_leases.lock().unwrap().len(), 2);
        assert!(w1_leases
            .lock()
            .unwrap()
            .is_disjoint(&w2_leases.lock().unwrap()));

        stop_cfp_sync(cfp1, control_q, 3);
        stop_cfp_sync(cfp2, control_q, 4);
        t1.join().expect("tier-b worker-1 exits cleanly");
        t2.join().expect("tier-b worker-2 exits cleanly");

        cosmos_cfp_lease_store_close(store);
        store_poller.join().expect("host map poller exits cleanly");
        assert!(ops_handled.load(Ordering::Relaxed) >= 10);

        drop(rt1);
        drop(rt2);
        cosmos_cfp_free(cfp1);
        cosmos_cfp_free(cfp2);
        cosmos_cfp_lease_store_free(store);
        for q in [w1_q, w2_q, store_q, control_q] {
            cosmos_completion_queue_shutdown(q);
            cosmos_completion_queue_free(q);
        }
    }

    #[test]
    fn concurrent_next_batch_pulls_respect_k_permit_backpressure() {
        let fixture = EmulatorFixture::new_with_partitions(4, true);
        let queue = cosmos_completion_queue_create(fixture.runtime, ptr::null());
        assert!(!queue.is_null());

        // Populate all 4 physical partitions with multiple items.
        for i in 0..40 {
            fixture.write_item(&format!("bp-{i}"), &format!("pk-{i}"));
        }

        let mut cfg = cosmos_cfp_config_default();
        cfg.workload_name = view(b"bp-k2-wl");
        cfg.worker_name = view(b"bp-worker");
        cfg.feed_mode = CosmosCfpFeedMode::CosmosCfpFeedModeLatestVersion as i32;
        cfg.checkpoint_policy = CosmosCfpCheckpointPolicy::CosmosCfpCheckpointPolicyEager as i32;
        cfg.start_from = CosmosCfpStartFrom::CosmosCfpStartFromBeginning as i32;
        cfg.feed_poll_delay_ms = 20;
        cfg.lease_renew_interval_ms = 1_000;
        cfg.lease_expiration_interval_ms = 2_000;
        cfg.lease_acquire_interval_ms = 1_000;
        cfg.max_leases_to_acquire_per_cycle = 4;
        cfg.max_item_count = 1;
        cfg.poller_count = 2; // K = 2 permits

        let mut cfp = ptr::null_mut();
        let mut err = ptr::null_mut();
        assert_eq!(
            cosmos_cfp_create(
                fixture.driver,
                fixture.monitored,
                fixture.driver,
                fixture.leases,
                &cfg,
                &mut cfp,
                &mut err,
            ),
            COSMOS_STATUS_SUCCESS
        );
        let rt = CfpHandle::inner_arc(cfp).unwrap();

        start_cfp_sync(cfp, queue, 1);

        // Submit 3 concurrent `cosmos_cfp_next_batch` pulls while K = 2.
        let mut pre_err = CosmosStatusCode(-1);
        let op1 = cosmos_cfp_next_batch(cfp, queue, 101, &mut pre_err);
        let op2 = cosmos_cfp_next_batch(cfp, queue, 102, &mut pre_err);
        let op3 = cosmos_cfp_next_batch(cfp, queue, 103, &mut pre_err);
        assert!(!op1.is_null() && !op2.is_null() && !op3.is_null());

        // First 2 pulls deliver 2 distinct leases and hold both K = 2 permits un-acked.
        let mut held_acks = Vec::new();
        let mut held_leases = HashSet::new();
        for _ in 0..2 {
            let mut c = wait_one_completion(queue, 10_000);
            assert_eq!(
                c.outcome,
                CosmosCompletionOutcome::CosmosCompletionOutcomeOk
            );
            let batch_ptr = cosmos_completion_cfp_batch(&c);
            assert!(!batch_ptr.is_null());
            // SAFETY: borrowed from live completion.
            held_leases.insert(copy_string_view(unsafe { (*batch_ptr).lease_token }));
            let ack = cosmos_completion_take_cfp_batch_ack(&mut c);
            assert!(!ack.is_null());
            held_acks.push(ack);
            cosmos_completion_queue_free_completions(&mut c, 1);
        }
        assert_eq!(
            held_leases.len(),
            2,
            "parallel pulls must deliver 2 distinct leases concurrently"
        );
        let snap = rt.inner.status();
        assert_eq!(snap.active_handler_count, 2);
        assert_eq!(snap.buffered_batches, 0);

        // Backpressure check: while both K = 2 BatchAckHandles are held, the 3rd pull must block.
        let mut probe = MaybeUninit::<CosmosCompletion>::uninit();
        let ready = cosmos_completion_queue_wait(queue, probe.as_mut_ptr(), 1, 250);
        assert_eq!(
            ready, 0,
            "3rd next_batch must remain blocked while all K=2 BatchAckHandle permits are held"
        );
        let snap_after = rt.inner.status();
        assert_eq!(snap_after.active_handler_count, 2);
        assert_eq!(snap_after.buffered_batches, 0);

        // Ack one held batch -> frees 1 permit -> unblocks the 3rd pending next_batch.
        let ack_op_1 = cosmos_cfp_batch_ack(held_acks.remove(0), 5, queue, 201, &mut pre_err);
        assert!(!ack_op_1.is_null() && pre_err == COSMOS_STATUS_SUCCESS);

        let mut saw_ack_1 = false;
        let mut third_ack = ptr::null_mut();
        for _ in 0..2 {
            let mut c = wait_one_completion(queue, 10_000);
            assert_eq!(
                c.outcome,
                CosmosCompletionOutcome::CosmosCompletionOutcomeOk
            );
            if c.user_data == 201 {
                saw_ack_1 = true;
            } else {
                assert!(!cosmos_completion_cfp_batch(&c).is_null());
                third_ack = cosmos_completion_take_cfp_batch_ack(&mut c);
                assert!(!third_ack.is_null());
            }
            cosmos_completion_queue_free_completions(&mut c, 1);
        }
        assert!(saw_ack_1 && !third_ack.is_null());
        held_acks.push(third_ack);

        // Release remaining held acks cleanly before stopping.
        let mut ack_ops = vec![ack_op_1];
        for (idx, ack) in held_acks.into_iter().enumerate() {
            let a_op = cosmos_cfp_batch_ack(ack, 2, queue, 300 + idx as isize, &mut pre_err);
            assert!(!a_op.is_null());
            let mut c = wait_one_completion(queue, 10_000);
            assert_eq!(
                c.outcome,
                CosmosCompletionOutcome::CosmosCompletionOutcomeOk
            );
            cosmos_completion_queue_free_completions(&mut c, 1);
            ack_ops.push(a_op);
        }

        stop_cfp_sync(cfp, queue, 400);
        assert_eq!(rt.inner.status().active_handler_count, 0);

        for op in [op1, op2, op3].into_iter().chain(ack_ops) {
            cosmos_operation_handle_free(op);
        }
        drop(rt);
        cosmos_cfp_free(cfp);
        cosmos_completion_queue_shutdown(queue);
        cosmos_completion_queue_free(queue);
    }

    #[test]
    fn cfp_ffi_propagates_tracing_span_and_target() {
        use tracing::field::{Field, Visit};
        use tracing::{Event, Subscriber};
        use tracing_subscriber::layer::{Context as LayerContext, SubscriberExt};
        use tracing_subscriber::registry::LookupSpan;
        use tracing_subscriber::Layer;

        #[derive(Default)]
        struct EventNameVisitor(Option<String>);

        impl Visit for EventNameVisitor {
            fn record_str(&mut self, field: &Field, value: &str) {
                if field.name() == "event" {
                    self.0 = Some(value.to_owned());
                }
            }

            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "event" && self.0.is_none() {
                    self.0 = Some(format!("{value:?}").trim_matches('"').to_owned());
                }
            }
        }

        #[derive(Clone, Debug)]
        struct CapturedEvent {
            target: String,
            event: Option<String>,
            in_caller_span: bool,
        }

        #[derive(Clone, Default)]
        struct SpanCaptureLayer {
            events: Arc<Mutex<Vec<CapturedEvent>>>,
        }

        impl SpanCaptureLayer {
            fn global() -> &'static Self {
                static GLOBAL: std::sync::OnceLock<SpanCaptureLayer> = std::sync::OnceLock::new();
                GLOBAL.get_or_init(|| {
                    let layer = SpanCaptureLayer::default();
                    let subscriber = tracing_subscriber::Registry::default().with(layer.clone());
                    let _ = tracing::subscriber::set_global_default(subscriber);
                    layer
                })
            }

            fn snapshot(&self) -> Vec<CapturedEvent> {
                self.events.lock().unwrap().clone()
            }
        }

        impl<S> Layer<S> for SpanCaptureLayer
        where
            S: Subscriber + for<'a> LookupSpan<'a>,
        {
            fn on_event(&self, event: &Event<'_>, ctx: LayerContext<'_, S>) {
                let target = event.metadata().target();
                if target != "azure_data_cosmos::change_feed" && target != "cfp" {
                    return;
                }
                let mut visitor = EventNameVisitor::default();
                event.record(&mut visitor);
                let in_caller_span = ctx
                    .event_scope(event)
                    .map(|scope| scope.into_iter().any(|s| s.name() == "cfp_ffi_caller"))
                    .unwrap_or(false);
                self.events.lock().unwrap().push(CapturedEvent {
                    target: target.to_owned(),
                    event: visitor.0,
                    in_caller_span,
                });
            }
        }

        let capture = SpanCaptureLayer::global();
        let fixture = EmulatorFixture::new(true);
        let queue = cosmos_completion_queue_create(fixture.runtime, ptr::null());
        assert!(!queue.is_null());

        let mut cfg = cosmos_cfp_config_default();
        cfg.workload_name = view(b"cfp-span-wl");
        cfg.worker_name = view(b"cfp-span-worker");
        cfg.start_from = CosmosCfpStartFrom::CosmosCfpStartFromBeginning as i32;
        cfg.feed_poll_delay_ms = 20;
        cfg.lease_renew_interval_ms = 1_000;
        cfg.lease_expiration_interval_ms = 2_000;

        let mut cfp = ptr::null_mut();
        let mut err = ptr::null_mut();
        assert_eq!(
            cosmos_cfp_create(
                fixture.driver,
                fixture.monitored,
                fixture.driver,
                fixture.leases,
                &cfg,
                &mut cfp,
                &mut err,
            ),
            COSMOS_STATUS_SUCCESS
        );

        {
            let _guard = tracing::info_span!("cfp_ffi_caller").entered();
            start_cfp_sync(cfp, queue, 1);

            assert!(
                wait_for_condition(Duration::from_secs(10), || {
                    capture.snapshot().iter().any(|ev| {
                        ev.target == "azure_data_cosmos::change_feed"
                            && ev.event.as_deref() == Some("cfp.lease_acquired")
                            && ev.in_caller_span
                    })
                }),
                "spawned CFP tasks must inherit caller span and emit azure_data_cosmos::change_feed events; captured={:?}",
                capture.snapshot()
            );

            stop_cfp_sync(cfp, queue, 2);
        }

        let events = capture.snapshot();
        assert!(
            !events.iter().any(|ev| ev.target == "cfp"),
            "no legacy target=\"cfp\" events may be emitted"
        );
        assert!(
            events.iter().any(|ev| {
                ev.target == "azure_data_cosmos::change_feed"
                    && ev.event.as_deref() == Some("cfp.run_started")
                    && ev.in_caller_span
            }),
            "cfp.run_started must propagate through caller span"
        );
        assert!(
            events.iter().any(|ev| {
                ev.target == "azure_data_cosmos::change_feed"
                    && ev.event.as_deref() == Some("cfp.run_stopped")
                    && ev.in_caller_span
            }),
            "cfp.run_stopped must propagate through caller span"
        );

        cosmos_cfp_free(cfp);
        cosmos_completion_queue_shutdown(queue);
        cosmos_completion_queue_free(queue);
    }
}
