// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Monotonic retry, timeout, and panic-isolation boundary for CFP I/O.
//!
//! Implements the timing and retry rules from Spec 0034: Change feed processor §7.
//!
//! # Layout
//!
//! 1. Lease-store retries & panic isolation (`30s` budget, up to 6 attempts)
//! 2. Source change-feed read retries (`6s` per attempt, positive `Retry-After` on `429`/`5xx`)
//! 3. Shared monotonic timeout & cancellation primitives

use crate::{
    change_feed::processor::lease_store::{CancellationSignal, LeaseStoreContext, LeaseStoreError},
    clock::Clock,
    error::{status_codes, CosmosError, CosmosStatus},
    timeout::with_timeout,
};
use azure_core::http::StatusCode;
use futures::{
    future::{self, Either},
    pin_mut, FutureExt,
};
use std::{
    any::Any,
    future::Future,
    io,
    panic::{catch_unwind, AssertUnwindSafe},
    time::{Duration, Instant},
};

// =============================================================================
// 1. Lease-Store Retries & Panic Isolation
// =============================================================================

/// Default monotonic per-operation budget for lease-store calls.
pub(crate) const LEASE_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum total attempts for a retryable lease-store operation.
pub(crate) const LEASE_OPERATION_MAX_ATTEMPTS: u32 = 6;

/// Default exponential backoff schedule (milliseconds) between lease-store retries.
pub(crate) const LEASE_RETRY_BACKOFF_MS: [u64; 5] = [100, 200, 400, 800, 1600];

#[derive(Clone, Copy)]
enum StoreOperationKind {
    Read,
    Mutation,
}

/// Executes a read-only lease-store operation (`validate`, `read`, `list`)
/// with the unified `30s` monotonic budget and up to 6 retry attempts.
pub(crate) async fn execute_lease_store_read<F, Fut, T>(
    operation: &str,
    clock: &Clock,
    cancellation: Option<&CancellationSignal>,
    make_future: F,
) -> Result<T, LeaseStoreError>
where
    F: FnMut(LeaseStoreContext) -> Fut,
    Fut: Future<Output = Result<T, LeaseStoreError>>,
{
    execute_lease_store_op(
        operation,
        StoreOperationKind::Read,
        clock,
        None,
        cancellation,
        make_future,
    )
    .await
}

/// Executes a mutating lease-store operation (`create`, `replace`, `delete`)
/// with the unified `30s` monotonic budget (optionally capped by
/// `authority_expiry`) and up to 6 attempts on proven `NotApplied` errors.
pub(crate) async fn execute_lease_store_mutation<F, Fut, T>(
    operation: &str,
    clock: &Clock,
    authority_expiry: Option<Instant>,
    cancellation: Option<&CancellationSignal>,
    make_future: F,
) -> Result<T, LeaseStoreError>
where
    F: FnMut(LeaseStoreContext) -> Fut,
    Fut: Future<Output = Result<T, LeaseStoreError>>,
{
    execute_lease_store_op(
        operation,
        StoreOperationKind::Mutation,
        clock,
        authority_expiry,
        cancellation,
        make_future,
    )
    .await
}

async fn execute_lease_store_op<F, Fut, T>(
    operation: &str,
    kind: StoreOperationKind,
    clock: &Clock,
    authority_expiry: Option<Instant>,
    cancellation: Option<&CancellationSignal>,
    mut make_future: F,
) -> Result<T, LeaseStoreError>
where
    F: FnMut(LeaseStoreContext) -> Fut,
    Fut: Future<Output = Result<T, LeaseStoreError>>,
{
    let op_started = clock.now();
    let default_deadline = op_started + LEASE_OPERATION_TIMEOUT;
    let deadline = match authority_expiry {
        Some(expiry) => default_deadline.min(expiry),
        None => default_deadline,
    };

    for attempt in 1..=LEASE_OPERATION_MAX_ATTEMPTS {
        let result =
            invoke_store_once(operation, clock, deadline, cancellation, &mut make_future).await;
        let err = match result {
            Ok(value) => {
                tracing::debug!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.lease_store_op",
                    operation,
                    attempt,
                    duration_ms = clock.now().saturating_duration_since(op_started).as_millis() as u64,
                    outcome = "ok",
                    "lease store operation completed"
                );
                return Ok(value);
            }
            Err(err) => err,
        };

        let retryable = match kind {
            StoreOperationKind::Read => err.is_transient(),
            StoreOperationKind::Mutation => err.is_transient() && err.is_write_not_applied(),
        };

        if !retryable || attempt == LEASE_OPERATION_MAX_ATTEMPTS {
            let outcome = if err.is_write_not_applied() {
                "error_not_applied"
            } else {
                "error_unknown"
            };
            tracing::debug!(
                target: "azure_data_cosmos::change_feed",
                event = "cfp.lease_store_op",
                operation,
                attempt,
                duration_ms = clock.now().saturating_duration_since(op_started).as_millis() as u64,
                is_transient = err.is_transient(),
                write_not_applied = err.is_write_not_applied(),
                outcome,
                "lease store operation failed"
            );
            return Err(err);
        }

        let remaining = deadline.saturating_duration_since(clock.now());
        if remaining.is_zero() {
            // Preserve the confirmed NotApplied error rather than synthesizing an Unknown timeout.
            return Err(err);
        }

        let default_delay = Duration::from_millis(
            LEASE_RETRY_BACKOFF_MS
                .get((attempt - 1) as usize)
                .copied()
                .unwrap_or(1600),
        );
        let wait = err.retry_after().unwrap_or(default_delay).min(remaining);

        tracing::debug!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.retry_scheduled",
            operation,
            attempt,
            delay_ms = wait.as_millis() as u64,
            "scheduling lease store retry"
        );

        if !sleep_or_cancel(clock, wait, cancellation).await {
            return Err(err);
        }

        if clock.now() >= deadline {
            // Backoff sleep reached the deadline after a confirmed failure; return it verbatim.
            return Err(err);
        }
    }

    unreachable!("retry loop always returns on attempt == LEASE_OPERATION_MAX_ATTEMPTS")
}

/// Invokes a single lease-store operation with synchronous and asynchronous
/// `catch_unwind` isolation, monotonic timeout enforcement, and cancellation.
pub(crate) async fn invoke_store_once<F, Fut, T>(
    operation: &str,
    clock: &Clock,
    deadline: Instant,
    cancellation: Option<&CancellationSignal>,
    make_future: F,
) -> Result<T, LeaseStoreError>
where
    F: FnOnce(LeaseStoreContext) -> Fut,
    Fut: Future<Output = Result<T, LeaseStoreError>>,
{
    let remaining = deadline.saturating_duration_since(clock.now());
    if remaining.is_zero() {
        return Err(LeaseStoreError::transient(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("lease store '{operation}' monotonic budget elapsed before dispatch"),
        ))
        .with_write_not_applied());
    }
    let ctx =
        LeaseStoreContext::with_deadline(clock.clone(), Some(deadline), cancellation.cloned());
    if ctx.is_cancelled() {
        return Err(LeaseStoreError::transient(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("lease store '{operation}' cancelled before dispatch"),
        ))
        .with_write_not_applied());
    }

    let fut = match catch_unwind(AssertUnwindSafe(|| make_future(ctx))) {
        Ok(fut) => fut,
        Err(payload) => return Err(store_panic_error(operation, payload)),
    };

    let guarded = AssertUnwindSafe(fut).catch_unwind();
    match await_with_timeout_and_cancel(guarded, remaining, clock, cancellation).await {
        TimedOutcome::Completed(Ok(result)) => result,
        TimedOutcome::Completed(Err(payload)) => Err(store_panic_error(operation, payload)),
        TimedOutcome::TimedOut => Err(LeaseStoreError::transient(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("lease store '{operation}' timed out after monotonic budget elapsed"),
        ))),
        TimedOutcome::Cancelled => Err(LeaseStoreError::transient(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("lease store '{operation}' cancelled while in flight"),
        ))),
    }
}

fn store_panic_error(operation: &str, payload: Box<dyn Any + Send>) -> LeaseStoreError {
    let detail = panic_payload_message(payload);
    tracing::error!(
        target: "azure_data_cosmos::change_feed",
        event = "cfp.store_panic",
        operation,
        panic = %detail,
        "lease store provider panicked; treating write outcome as unknown"
    );
    LeaseStoreError::permanent(io::Error::other(format!(
        "lease store '{operation}' panicked: {detail}"
    )))
}

fn panic_payload_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_owned()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

// =============================================================================
// 2. Source Change-Feed Read Retries
// =============================================================================

/// Per-attempt monotonic timeout for source change feed reads.
pub(crate) const SOURCE_IO_TIMEOUT: Duration = Duration::from_secs(6);

/// Maximum total outer invocations for a source change feed read.
pub(crate) const SOURCE_READ_MAX_ATTEMPTS: u32 = 6;

/// Executes a source change feed read with a `6s` monotonic timeout per attempt
/// and up to 6 total invocations, retrying only on `429` or `5xx` with a
/// positive `Retry-After` header and waiting the full header delay.
pub(crate) async fn execute_source_read<F, Fut, T>(
    clock: &Clock,
    cancellation: Option<&CancellationSignal>,
    mut read_fn: F,
) -> crate::error::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = crate::error::Result<T>>,
{
    for attempt in 1..=SOURCE_READ_MAX_ATTEMPTS {
        if cancellation.is_some_and(CancellationSignal::is_cancelled) {
            return Err(source_timeout_error("source change feed read cancelled"));
        }

        let error =
            match await_with_timeout_and_cancel(read_fn(), SOURCE_IO_TIMEOUT, clock, cancellation)
                .await
            {
                TimedOutcome::Completed(Ok(value)) => return Ok(value),
                TimedOutcome::Completed(Err(error)) => error,
                TimedOutcome::TimedOut => {
                    return Err(source_timeout_error(format!(
                        "source change feed read timed out after {SOURCE_IO_TIMEOUT:?}"
                    )));
                }
                TimedOutcome::Cancelled => {
                    return Err(source_timeout_error(
                        "source change feed read cancelled while in flight",
                    ));
                }
            };

        if attempt == SOURCE_READ_MAX_ATTEMPTS {
            return Err(error);
        }

        let Some(retry_delay) = source_retry_after_delay(&error) else {
            return Err(error);
        };

        tracing::debug!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.retry_scheduled",
            operation = "source_read",
            attempt,
            delay_ms = retry_delay.as_millis() as u64,
            "scheduling source change feed retry after server Retry-After"
        );

        if !sleep_or_cancel(clock, retry_delay, cancellation).await {
            return Err(error);
        }
    }

    unreachable!("retry loop always returns on attempt == SOURCE_READ_MAX_ATTEMPTS")
}

/// Extracts the positive `Retry-After` delay from a `429` or `5xx` Cosmos error.
pub(crate) fn source_retry_after_delay(error: &CosmosError) -> Option<Duration> {
    let code = u16::from(error.status().status_code());
    if code != 429 && !(500..600).contains(&code) {
        return None;
    }
    let ms = error.wire_payload()?.headers().retry_after_ms?;
    (ms > 0).then(|| Duration::from_millis(ms))
}

fn source_timeout_error(message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::from_parts(
            StatusCode::RequestTimeout,
            Some(status_codes::substatus::CLIENT_OPERATION_TIMEOUT),
        ))
        .with_message(message.into())
        .build()
}

// =============================================================================
// 3. Shared Monotonic Timeout & Cancellation Primitives
// =============================================================================

enum TimedOutcome<T> {
    Completed(T),
    TimedOut,
    Cancelled,
}

async fn await_with_timeout_and_cancel<F: Future>(
    fut: F,
    timeout: Duration,
    clock: &Clock,
    cancellation: Option<&CancellationSignal>,
) -> TimedOutcome<F::Output> {
    let timed = with_timeout(timeout, fut, clock.clone());
    let raced = match cancellation {
        Some(signal) => {
            let cancel = signal.cancelled();
            pin_mut!(timed, cancel);
            match future::select(timed, cancel).await {
                Either::Left((res, _)) => res,
                Either::Right(((), _)) => return TimedOutcome::Cancelled,
            }
        }
        None => timed.await,
    };

    match raced {
        Ok(output) => TimedOutcome::Completed(output),
        Err(_) => TimedOutcome::TimedOut,
    }
}

/// Sleeps for `delay` on `clock`, aborting early if `cancellation` triggers.
///
/// Returns `true` if the sleep completed normally, or `false` if cancelled.
pub(crate) async fn sleep_or_cancel(
    clock: &Clock,
    delay: Duration,
    cancellation: Option<&CancellationSignal>,
) -> bool {
    if delay.is_zero() {
        return !cancellation.is_some_and(CancellationSignal::is_cancelled);
    }
    let sleep = clock.sleep(delay);
    match cancellation {
        Some(signal) => {
            if signal.is_cancelled() {
                return false;
            }
            let cancel = signal.cancelled();
            pin_mut!(sleep, cancel);
            matches!(future::select(sleep, cancel).await, Either::Left(((), _)))
        }
        None => {
            sleep.await;
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        execute_lease_store_mutation, execute_lease_store_read, execute_source_read,
        invoke_store_once, LEASE_OPERATION_TIMEOUT, SOURCE_IO_TIMEOUT,
    };
    use crate::{
        change_feed::processor::lease_store::{
            ChangeFeedLeaseStore, ConditionalOutcome, CreateOutcome, LeaseStoreContext,
            LeaseStoreError, LeaseStoreListPage, LeaseStoreRecord,
        },
        clock::Clock,
        diagnostics::DiagnosticsContextBuilder,
        error::{status_codes, CosmosError, CosmosStatus},
        models::{ActivityId, CosmosResponseHeaders, CosmosResponsePayload, ResponseBody},
        options::DiagnosticsOptions,
    };
    use async_trait::async_trait;
    use azure_core::http::StatusCode;
    use futures::future;
    use std::{
        io,
        sync::{
            atomic::{AtomicU32, Ordering},
            Arc,
        },
        time::Duration,
    };

    fn wire_error_with_retry_after(
        status_code: StatusCode,
        retry_after_ms: Option<u64>,
    ) -> CosmosError {
        let mut headers = CosmosResponseHeaders::default();
        headers.retry_after_ms = retry_after_ms;
        CosmosError::builder()
            .with_status(CosmosStatus::new(status_code))
            .with_message(format!("simulated HTTP {}", u16::from(status_code)))
            .with_response_parts(CosmosResponsePayload::new(ResponseBody::NoPayload, headers))
            .with_diagnostics(Arc::new(
                DiagnosticsContextBuilder::new(
                    ActivityId::new_uuid(),
                    Arc::new(DiagnosticsOptions::default()),
                )
                .complete(),
            ))
            .build()
    }

    // U-ERR-01: Store retry backoff sleep hits 30s deadline after confirmed NotApplied error.
    #[tokio::test]
    async fn backoff_hitting_deadline_preserves_not_applied_error() {
        let clock = Clock::new_test();
        let attempts = Arc::new(AtomicU32::new(0));
        let attempts_ref = Arc::clone(&attempts);
        let clock_ref = clock.clone();

        let fut = execute_lease_store_mutation("replace", &clock, None, None, move |_ctx| {
            let attempts_ref = Arc::clone(&attempts_ref);
            let clock_ref = clock_ref.clone();
            async move {
                attempts_ref.fetch_add(1, Ordering::SeqCst);
                // Simulate a slow NotApplied RPC that consumes 29.95s of the 30s budget,
                // leaving 50ms remaining while the default backoff is 100ms.
                clock_ref.sleep(Duration::from_millis(29_950)).await;
                Err::<(), _>(
                    LeaseStoreError::transient(io::Error::other("429 throttled"))
                        .with_write_not_applied(),
                )
            }
        });

        let mut fut = Box::pin(fut);
        assert!(futures::poll!(fut.as_mut()).is_pending());

        // Finish the first attempt at 29.95s.
        clock.advance(Duration::from_millis(29_950));
        assert!(futures::poll!(fut.as_mut()).is_pending());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Advance past the remaining 50ms of the 30s budget; backoff sleep hits deadline.
        clock.advance(Duration::from_millis(50));
        let err = fut
            .await
            .expect_err("must return confirmed NotApplied error");
        assert!(err.is_transient());
        assert!(
            err.is_write_not_applied(),
            "backoff hitting deadline must preserve NotApplied, not convert to Unknown"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    // U-ERR-01 (authority cap variant): Authority expiry tighter than 30s caps backoff and preserves NotApplied.
    #[tokio::test]
    async fn backoff_hitting_authority_expiry_preserves_not_applied_error() {
        let clock = Clock::new_test();
        let expiry = clock.now() + Duration::from_millis(50);
        let attempts = Arc::new(AtomicU32::new(0));
        let attempts_ref = Arc::clone(&attempts);

        let mut fut = Box::pin(execute_lease_store_mutation(
            "heartbeat",
            &clock,
            Some(expiry),
            None,
            move |_ctx| {
                attempts_ref.fetch_add(1, Ordering::SeqCst);
                async {
                    Err::<(), _>(
                        LeaseStoreError::transient(io::Error::other("429 throttled"))
                            .with_write_not_applied(),
                    )
                }
            },
        ));

        assert!(futures::poll!(fut.as_mut()).is_pending());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        clock.advance(Duration::from_millis(49));
        assert!(futures::poll!(fut.as_mut()).is_pending());

        clock.advance(Duration::from_millis(1));
        let err = fut.await.expect_err("must fail at authority expiry");
        assert!(err.is_transient());
        assert!(err.is_write_not_applied());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    // U-ERR-02: Custom store retry_after waits min(d, remaining_budget) instead of default 100..1600ms.
    #[tokio::test]
    async fn custom_retry_after_waits_exact_duration_and_clamps_to_remaining_budget() {
        let clock = Clock::new_test();
        let attempts = Arc::new(AtomicU32::new(0));
        let attempts_ref = Arc::clone(&attempts);

        let mut fut = Box::pin(execute_lease_store_mutation(
            "create",
            &clock,
            None,
            None,
            move |_ctx| {
                let n = attempts_ref.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    if n == 1 {
                        Err(
                            LeaseStoreError::transient(io::Error::other("custom throttle"))
                                .with_write_not_applied()
                                .with_retry_after(Duration::from_millis(2_500)),
                        )
                    } else {
                        Ok("etag-2".to_owned())
                    }
                }
            },
        ));

        assert!(futures::poll!(fut.as_mut()).is_pending());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Must NOT fire at default 100ms or at 2499ms.
        clock.advance(Duration::from_millis(100));
        assert!(futures::poll!(fut.as_mut()).is_pending());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        clock.advance(Duration::from_millis(2_399));
        assert!(futures::poll!(fut.as_mut()).is_pending());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Fires at exact 2500ms.
        clock.advance(Duration::from_millis(1));
        let token = fut.await.expect("second attempt should succeed");
        assert_eq!(token, "etag-2");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        // Now verify clamping when retry_after exceeds remaining 30s budget.
        let clock2 = Clock::new_test();
        let attempts2 = Arc::new(AtomicU32::new(0));
        let attempts2_ref = Arc::clone(&attempts2);
        let mut fut2 = Box::pin(execute_lease_store_mutation(
            "create",
            &clock2,
            None,
            None,
            move |_ctx| {
                attempts2_ref.fetch_add(1, Ordering::SeqCst);
                async {
                    Err::<(), _>(
                        LeaseStoreError::transient(io::Error::other("huge retry-after"))
                            .with_write_not_applied()
                            .with_retry_after(Duration::from_secs(120)),
                    )
                }
            },
        ));

        assert!(futures::poll!(fut2.as_mut()).is_pending());
        clock2.advance(LEASE_OPERATION_TIMEOUT - Duration::from_millis(1));
        assert!(futures::poll!(fut2.as_mut()).is_pending());
        clock2.advance(Duration::from_millis(1));
        let err = fut2.await.expect_err("must stop at 30s budget");
        assert!(err.is_transient());
        assert!(err.is_write_not_applied());
        assert_eq!(attempts2.load(Ordering::SeqCst), 1);
    }

    // Mutations with Unknown outcome (write_not_applied == false) never retry blindly.
    #[tokio::test]
    async fn unknown_outcome_mutation_does_not_retry() {
        let clock = Clock::new_test();
        let attempts = Arc::new(AtomicU32::new(0));
        let attempts_ref = Arc::clone(&attempts);

        let err = execute_lease_store_mutation("replace", &clock, None, None, move |_ctx| {
            attempts_ref.fetch_add(1, Ordering::SeqCst);
            async {
                Err::<(), _>(LeaseStoreError::transient(io::Error::other(
                    "post-send 500",
                )))
            }
        })
        .await
        .expect_err("must abort immediately on unknown outcome");

        assert!(err.is_transient());
        assert!(!err.is_write_not_applied());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    // U-ERR-03: Source read 6s timeout & Retry-After matrix (429, 5xx, zero, missing, 400).
    #[tokio::test]
    async fn source_read_retries_429_and_5xx_with_positive_retry_after_up_to_six_attempts() {
        for status in [
            StatusCode::TooManyRequests,
            StatusCode::InternalServerError,
            StatusCode::ServiceUnavailable,
        ] {
            let clock = Clock::new_test();
            let attempts = Arc::new(AtomicU32::new(0));
            let attempts_ref = Arc::clone(&attempts);

            // Use a header delay larger than SOURCE_IO_TIMEOUT (8s > 6s) to verify full delay is respected.
            let mut fut = Box::pin(execute_source_read(&clock, None, move || {
                attempts_ref.fetch_add(1, Ordering::SeqCst);
                async move { Err::<(), _>(wire_error_with_retry_after(status, Some(8_000))) }
            }));

            assert!(futures::poll!(fut.as_mut()).is_pending());
            assert_eq!(attempts.load(Ordering::SeqCst), 1);

            for expected_attempt in 2..=6 {
                clock.advance(Duration::from_millis(7_999));
                assert!(futures::poll!(fut.as_mut()).is_pending());
                assert_eq!(attempts.load(Ordering::SeqCst), expected_attempt - 1);

                clock.advance(Duration::from_millis(1));
                if expected_attempt < 6 {
                    assert!(futures::poll!(fut.as_mut()).is_pending());
                    assert_eq!(attempts.load(Ordering::SeqCst), expected_attempt);
                }
            }

            let err = fut.await.expect_err("must fail after 6 attempts");
            assert_eq!(err.status().status_code(), status);
            assert_eq!(attempts.load(Ordering::SeqCst), 6);
        }
    }

    #[tokio::test]
    async fn source_read_does_not_retry_zero_missing_or_400_retry_after() {
        let cases = [
            (StatusCode::TooManyRequests, Some(0)),
            (StatusCode::TooManyRequests, None),
            (StatusCode::ServiceUnavailable, Some(0)),
            (StatusCode::ServiceUnavailable, None),
            (StatusCode::BadRequest, Some(500)),
        ];

        for (status, retry_after_ms) in cases {
            let clock = Clock::new_test();
            let attempts = Arc::new(AtomicU32::new(0));
            let attempts_ref = Arc::clone(&attempts);

            let err = execute_source_read(&clock, None, move || {
                attempts_ref.fetch_add(1, Ordering::SeqCst);
                async move { Err::<(), _>(wire_error_with_retry_after(status, retry_after_ms)) }
            })
            .await
            .expect_err("must not retry");

            assert_eq!(err.status().status_code(), status);
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                1,
                "unexpected retry for status={status:?} retry_after_ms={retry_after_ms:?}"
            );
        }
    }

    #[tokio::test]
    async fn source_read_enforces_six_second_per_attempt_timeout() {
        let clock = Clock::new_test();
        let attempts = Arc::new(AtomicU32::new(0));
        let attempts_ref = Arc::clone(&attempts);

        let mut fut = Box::pin(execute_source_read(&clock, None, move || {
            attempts_ref.fetch_add(1, Ordering::SeqCst);
            async { future::pending::<crate::error::Result<()>>().await }
        }));

        assert!(futures::poll!(fut.as_mut()).is_pending());
        clock.advance(SOURCE_IO_TIMEOUT - Duration::from_millis(1));
        assert!(futures::poll!(fut.as_mut()).is_pending());

        clock.advance(Duration::from_millis(1));
        let err = fut.await.expect_err("must time out at 6s");
        assert_eq!(err.status().status_code(), StatusCode::RequestTimeout);
        assert_eq!(
            err.status().sub_status(),
            Some(status_codes::substatus::CLIENT_OPERATION_TIMEOUT)
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    // U-ERR-04: Panics in every ChangeFeedLeaseStore method are isolated via catch_unwind.
    struct PanickingStore {
        panic_sync: bool,
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for PanickingStore {
        async fn validate(&self, _ctx: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
            panic!("validate boom");
        }

        async fn read(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            _id: &str,
        ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
            if self.panic_sync {
                panic!("read sync boom");
            }
            future::ready(()).await;
            panic!("read async boom");
        }

        async fn list(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            _continuation: Option<&str>,
            _limit: Option<u32>,
        ) -> Result<LeaseStoreListPage, LeaseStoreError> {
            panic!("list boom");
        }

        async fn create(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            _id: &str,
            _payload: &[u8],
        ) -> Result<CreateOutcome, LeaseStoreError> {
            panic!("create boom");
        }

        async fn replace(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            _id: &str,
            _expected_concurrency_token: &str,
            _payload: &[u8],
        ) -> Result<ConditionalOutcome<String>, LeaseStoreError> {
            panic!("replace boom");
        }

        async fn delete(
            &self,
            _ctx: &LeaseStoreContext,
            _workload_key: &str,
            _id: &str,
            _expected_concurrency_token: &str,
        ) -> Result<ConditionalOutcome<()>, LeaseStoreError> {
            panic!("delete boom");
        }
    }

    #[tokio::test]
    async fn panicking_lease_store_methods_map_to_permanent_unknown_error() {
        let clock = Clock::new_test();
        let store: Arc<dyn ChangeFeedLeaseStore> = Arc::new(PanickingStore { panic_sync: false });

        let validate_err = execute_lease_store_read("validate", &clock, None, |ctx| {
            let s = Arc::clone(&store);
            async move { s.validate(&ctx).await }
        })
        .await
        .expect_err("validate panic must be caught");
        assert!(!validate_err.is_transient());
        assert!(!validate_err.is_write_not_applied());

        let read_err = execute_lease_store_read("read", &clock, None, |ctx| {
            let s = Arc::clone(&store);
            async move { s.read(&ctx, "wk", "id").await }
        })
        .await
        .expect_err("read panic must be caught");
        assert!(!read_err.is_transient());
        assert!(!read_err.is_write_not_applied());

        let list_err = execute_lease_store_read("list", &clock, None, |ctx| {
            let s = Arc::clone(&store);
            async move { s.list(&ctx, "wk", None, Some(10)).await }
        })
        .await
        .expect_err("list panic must be caught");
        assert!(!list_err.is_transient());
        assert!(!list_err.is_write_not_applied());

        let create_err = execute_lease_store_mutation("create", &clock, None, None, |ctx| {
            let s = Arc::clone(&store);
            async move { s.create(&ctx, "wk", "id", b"{}").await }
        })
        .await
        .expect_err("create panic must be caught");
        assert!(!create_err.is_transient());
        assert!(!create_err.is_write_not_applied());

        let replace_err = execute_lease_store_mutation("replace", &clock, None, None, |ctx| {
            let s = Arc::clone(&store);
            async move { s.replace(&ctx, "wk", "id", "tok", b"{}").await }
        })
        .await
        .expect_err("replace panic must be caught");
        assert!(!replace_err.is_transient());
        assert!(!replace_err.is_write_not_applied());

        let delete_err = execute_lease_store_mutation("delete", &clock, None, None, |ctx| {
            let s = Arc::clone(&store);
            async move { s.delete(&ctx, "wk", "id", "tok").await }
        })
        .await
        .expect_err("delete panic must be caught");
        assert!(!delete_err.is_transient());
        assert!(!delete_err.is_write_not_applied());

        // Also cover a synchronous panic thrown before the future is even returned.
        let sync_panic_err =
            execute_lease_store_mutation("sync_create", &clock, None, None, |_| {
                panic!("sync closure boom");
                #[allow(unreachable_code)]
                async {
                    Ok::<(), LeaseStoreError>(())
                }
            })
            .await
            .expect_err("sync panic must be caught");
        assert!(!sync_panic_err.is_transient());
        assert!(!sync_panic_err.is_write_not_applied());
    }

    #[tokio::test]
    async fn invoke_store_once_short_circuits_zero_remaining_budget_before_dispatch() {
        let clock = Clock::new_test();
        let expired_deadline = clock.now();
        let dispatched = Arc::new(AtomicU32::new(0));
        let dispatched_cb = Arc::clone(&dispatched);

        let err = invoke_store_once("expired_replace", &clock, expired_deadline, None, |_| {
            dispatched_cb.fetch_add(1, Ordering::SeqCst);
            async { Ok::<(), LeaseStoreError>(()) }
        })
        .await
        .expect_err("zero remaining budget must fail without dispatching");

        assert_eq!(dispatched.load(Ordering::SeqCst), 0);
        assert!(err.is_transient());
        assert!(err.is_write_not_applied());
    }
}
