// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{
    insert, one_range, partition_keys, stop_after, until, wave, wire, Batch, Deliveries, Order,
    POLL,
};
use azure_core::http::StatusCode;
use azure_data_cosmos::{
    change_feed::{ChangeFeedCheckpointPolicy, ChangeFeedProcessor, LeaseStoreOptions},
    options::{ChangeFeedMode, ChangeFeedStartFrom},
    CosmosError, CosmosStatus,
};
use cosspec::{spec_test, ExclusiveContainer, HttpTap, SpecResult};
use serde_json::json;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tracing::{
    field::{Field, Visit},
    instrument::WithSubscriber,
    Event, Subscriber,
};
use tracing_subscriber::{
    layer::{Context, SubscriberExt},
    Layer,
};

fn reject() -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::InternalServerError))
        .with_message("order rejected")
        .build()
}

async fn wait_for_attempts(
    log: &Deliveries,
    range: &str,
    since: Instant,
    count: usize,
) -> SpecResult<Vec<Batch>> {
    let attempts = || {
        log.batches()
            .into_iter()
            .filter(|batch| batch.entered >= since && batch.range == range)
            .collect::<Vec<_>>()
    };
    until(&format!("{count} attempts on {range}"), || {
        attempts().len() >= count
    })
    .await?;
    Ok(attempts())
}

fn verify_replay_from_checkpoint(
    tap: &HttpTap,
    attempts: &[Batch],
    expected: &[Order],
    checkpoint: &str,
) -> SpecResult {
    let reads = wire::reads(tap)?;
    let mut previous_attempt = None;
    for batch in attempts {
        assert_eq!(batch.items, expected, "wrong orders on {}", batch.range);
        let page = wire::matched_page(&reads, batch).ok_or("no wire page for handler attempt")?;
        if let Some(previous) = previous_attempt {
            assert!(
                page.start >= previous,
                "no fresh feed read for retry on {}",
                batch.range
            );
        }
        previous_attempt = Some(batch.entered);
        assert!(
            page.position.as_deref() == Some(checkpoint),
            "replay advanced prematurely on {}",
            batch.range
        );
    }
    Ok(())
}

/// Three handler rejections preserve the same document until its fourth delivery succeeds.
#[spec_test]
pub async fn accepts_fourth_delivery(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let baseline = wave(&keys, "initial", 1);
    insert(source.client(), &baseline).await?;
    let target = one_range(&keys);
    let range = target.keys().next().unwrap();
    let pending = wave(&target, "replay", 1);
    let later = wave(&target, "later", 1);
    let id = pending[range][0].id.clone();
    let log = Deliveries::default();
    let gate = log.gate.clone();
    let attempts = AtomicUsize::new(0);
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.record(move |_, changes| {
            let targeted = changes
                .iter()
                .filter_map(|c| c.current())
                .any(|order| order.id == id);
            let reject_first_three = targeted && attempts.fetch_add(1, Ordering::SeqCst) < 3;
            let gate = gate.clone();
            async move {
                if reject_first_three {
                    return Err(reject());
                }
                if targeted {
                    gate.wait().await;
                }
                Ok(())
            }
        }),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;

    stop_after(&worker, &log, async {
        worker.start().await?;
        let saved = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &baseline).await?;
        let start = Instant::now();
        insert(source.client(), &pending).await?;
        let attempts = wait_for_attempts(&log, range, start, 4).await?;
        verify_replay_from_checkpoint(&tap, &attempts, &pending[range], &saved[range])?;
        assert!(
            wire::positions(&wire::leases(&leases).await?) == saved,
            "rejections advanced checkpoint on {range}"
        );

        log.gate.release();
        let confirmed = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &pending).await?;
        assert!(
            confirmed[range] != saved[range],
            "fourth delivery did not advance checkpoint on {range}"
        );
        insert(source.client(), &later).await?;
        log.wait_for_orders(&later).await
    })
    .await?;
    log.verify_orders(&[&baseline, &pending, &later]);
    Ok(())
}

/// A synchronous handler panic abandons the batch without stopping the worker.
#[spec_test]
pub async fn replays_after_invocation_panic(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let baseline = wave(&keys, "initial", 1);
    insert(source.client(), &baseline).await?;
    let target = one_range(&keys);
    let range = target.keys().next().unwrap();
    let pending = wave(&target, "replay", 1);
    let later = wave(&target, "later", 1);
    let id = pending[range][0].id.clone();
    let log = Deliveries::default();
    let gate = log.gate.clone();
    let first = AtomicBool::new(true);
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.record(move |_, changes| {
            let targeted = changes
                .iter()
                .filter_map(|c| c.current())
                .any(|order| order.id == id);
            if targeted && first.swap(false, Ordering::SeqCst) {
                panic!("synchronous order handler panic");
            }
            let gate = gate.clone();
            async move {
                if targeted {
                    gate.wait().await;
                }
                Ok(())
            }
        }),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;

    stop_after(&worker, &log, async {
        worker.start().await?;
        let saved = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &baseline).await?;
        let start = Instant::now();
        insert(source.client(), &pending).await?;
        let attempts = wait_for_attempts(&log, range, start, 2).await?;
        verify_replay_from_checkpoint(&tap, &attempts, &pending[range], &saved[range])?;
        assert!(
            wire::positions(&wire::leases(&leases).await?) == saved,
            "invocation panic advanced checkpoint on {range}"
        );

        log.gate.release();
        let confirmed = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &pending).await?;
        assert!(
            confirmed[range] != saved[range],
            "retry did not advance checkpoint on {range}"
        );
        insert(source.client(), &later).await?;
        log.wait_for_orders(&later).await
    })
    .await?;
    log.verify_orders(&[&baseline, &pending, &later]);
    Ok(())
}

/// An unwinding panic while polling the handler future also causes redelivery.
#[spec_test]
pub async fn replays_after_poll_panic(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let baseline = wave(&keys, "initial", 1);
    insert(source.client(), &baseline).await?;
    let target = one_range(&keys);
    let (range, _) = target.first_key_value().unwrap();
    let pending = wave(&target, "replay", 1);
    let later = wave(&target, "later", 1);
    let id = pending[range][0].id.clone();
    let log = Deliveries::default();
    let gate = log.gate.clone();
    let first = AtomicBool::new(true);
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.record(move |_, changes| {
            let targeted = changes
                .iter()
                .filter_map(|c| c.current())
                .any(|order| order.id == id);
            let panic_once = targeted && first.swap(false, Ordering::SeqCst);
            let gate = gate.clone();
            async move {
                if panic_once {
                    panic!("order handler future panic");
                }
                if targeted {
                    gate.wait().await;
                }
                Ok(())
            }
        }),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;

    stop_after(&worker, &log, async {
        worker.start().await?;
        let saved = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &baseline).await?;
        let start = Instant::now();
        insert(source.client(), &pending).await?;
        let attempts = wait_for_attempts(&log, range, start, 2).await?;
        verify_replay_from_checkpoint(&tap, &attempts, &pending[range], &saved[range])?;
        assert!(
            wire::positions(&wire::leases(&leases).await?) == saved,
            "poll panic advanced checkpoint on {range}"
        );

        log.gate.release();
        let confirmed = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &pending).await?;
        assert!(
            confirmed[range] != saved[range],
            "retry did not advance checkpoint"
        );
        insert(source.client(), &later).await?;
        log.wait_for_orders(&later).await
    })
    .await?;
    log.verify_orders(&[&baseline, &pending, &later]);
    Ok(())
}

struct DecodeFailure {
    expected_lease: String,
    seen: Arc<AtomicBool>,
}

impl<S: Subscriber> Layer<S> for DecodeFailure {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() != "azure_data_cosmos::change_feed" {
            return;
        }
        // Match both fields on the same event without collecting messages or payloads.
        struct Fields<'a> {
            expected: &'a str,
            decode: bool,
            lease: bool,
        }
        impl Visit for Fields<'_> {
            fn record_str(&mut self, field: &Field, value: &str) {
                match field.name() {
                    "phase" => self.decode = value == "decode",
                    "lease_token" => self.lease = value == self.expected,
                    _ => {}
                }
            }
            fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
        }
        let mut fields = Fields {
            expected: &self.expected_lease,
            decode: false,
            lease: false,
        };
        event.record(&mut fields);
        if fields.decode && fields.lease {
            self.seen.store(true, Ordering::Release);
        }
    }
}

/// A valid page with an incompatible value reports a decode error and is retried from the prior position.
#[spec_test]
pub async fn retries_undecodable_application_document(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let initial = wave(&keys, "initial", 1);
    insert(source.client(), &initial).await?;
    let (range, pk) = keys.first_key_value().unwrap();
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::<Order>::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;
    let decoded_failed = Arc::new(AtomicBool::new(false));
    let subscriber = tracing_subscriber::registry().with(DecodeFailure {
        expected_lease: range.clone(),
        seen: decoded_failed.clone(),
    });
    stop_after(&worker, &log, async {
        worker.start().with_subscriber(subscriber).await?;
        let saved = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await?;
        let prior = log.batches().len();
        decoded_failed.store(false, Ordering::Release);
        source
            .client()
            .create_item(
                pk,
                "bad",
                json!({"id":"bad","pk":pk,"value":"incompatible"}),
                None,
            )
            .await?;
        let reads = wire::wait_reads(&tap, "read after incompatible document", |r| {
            r.iter().any(|p| {
                &p.range == range
                    && p.ids.iter().any(|id| id == "bad")
                    && wire::following(r, p).is_some()
            })
        })
        .await?;
        let page = reads
            .iter()
            .find(|p| &p.range == range && p.ids.iter().any(|id| id == "bad"))
            .unwrap();
        assert!(
            wire::following(&reads, page).unwrap().position.as_ref() == Some(&saved[range]),
            "decode failure advanced read on {range}"
        );
        until(&format!("SDK decode diagnostic for lease {range}"), || {
            decoded_failed.load(Ordering::Acquire)
        })
        .await?;
        assert_eq!(log.batches().len(), prior);
        assert!(
            wire::positions(&wire::leases(&leases).await?) == saved,
            "decode failure changed checkpoints"
        );
        Ok(())
    })
    .await?;
    log.verify_orders(&[&initial]);
    Ok(())
}

/// Repeated failures on one lease do not stop healthy ranges from checkpointing both waves.
#[spec_test]
pub async fn healthy_ranges_progress_during_rejections(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let initial = wave(&keys, "initial", 1);
    insert(source.client(), &initial).await?;
    let mut healthy = keys.clone();
    let (failing, _) = healthy.pop_first().unwrap();
    let blocked = Arc::new(AtomicBool::new(false));
    let rejecting = blocked.clone();
    let target = failing.clone();
    let log = Deliveries::default();
    let first = wave(&keys, "first", 1);
    let second = wave(&healthy, "second", 1);
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.record(move |ctx, _| {
            let reject_batch = ctx.lease_token() == target && rejecting.load(Ordering::SeqCst);
            async move {
                if reject_batch {
                    Err(reject())
                } else {
                    Ok(())
                }
            }
        }),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(POLL)
    .build()?;

    stop_after(&worker, &log, async {
        worker.start().await?;
        let saved = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await?;
        blocked.store(true, Ordering::SeqCst);
        insert(source.client(), &first).await?;
        let mut healthy_first = first.clone();
        let failed = healthy_first.remove(&failing).unwrap();
        until(&format!("redelivery on rejected range {failing}"), || {
            log.batches()
                .iter()
                .filter(|b| b.range == failing && b.items == failed)
                .count()
                >= 2
        })
        .await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &healthy_first).await?;
        insert(source.client(), &second).await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &second).await?;
        assert!(
            wire::positions(&wire::leases(&leases).await?)[&failing] == saved[&failing],
            "advanced rejected range {failing}"
        );
        blocked.store(false, Ordering::SeqCst);
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &[(failing, failed)].into())
            .await?;
        Ok(())
    })
    .await?;
    log.verify_orders(&[&initial, &first, &second]);
    Ok(())
}

/// Deferred abandonment resumes at the last accepted position rather than replaying earlier accepted work.
#[spec_test]
pub async fn deferred_abandonment_uses_accepted_position(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let target = one_range(&keys);
    let (range, _) = target.first_key_value().unwrap();
    let initial = wave(&keys, "initial", 1);
    insert(source.client(), &initial).await?;
    let pending = wave(&target, "pending", 1);
    let failed = wave(&target, "reject", 1);
    let log = Deliveries::default();
    let first_attempt = AtomicBool::new(true);
    let gate = log.gate.clone();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.record(move |_, changes| {
            let targeted = changes
                .iter()
                .filter_map(|c| c.current())
                .any(|item| item.id.starts_with("reject-"));
            let reject_once = targeted && first_attempt.swap(false, Ordering::SeqCst);
            let gate = gate.clone();
            async move {
                if reject_once {
                    return Err(reject());
                }
                if targeted {
                    gate.wait().await;
                }
                Ok(())
            }
        }),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
        max_interval: Duration::from_secs(300),
    })
    .with_feed_poll_delay(POLL)
    .build()?;

    stop_after(&worker, &log, async {
        worker.start().await?;
        let saved = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await?;
        insert(source.client(), &pending).await?;
        let accepted = wire::wait_for_accepted_orders(&tap, &log, &pending).await?;
        assert!(
            saved[range] != accepted[range]
                && wire::positions(&wire::leases(&leases).await?) == saved
        );
        let start = Instant::now();
        insert(source.client(), &failed).await?;
        let attempts = wait_for_attempts(&log, range, start, 2).await?;
        let reads = wire::reads(&tap)?;
        let page = wire::matched_page(&reads, &attempts[0]).ok_or("missing failed page")?;
        assert!(
            wire::following(&reads, page).unwrap().position.as_ref() == Some(&accepted[range]),
            "retry ignored accepted position on {range}"
        );
        log.gate.release();
        log.wait_for_orders(&failed).await?;
        assert!(log
            .batches()
            .iter()
            .filter(|b| b.entered >= start && &b.range == range)
            .all(|b| b.items == failed[range]));
        Ok(())
    })
    .await?;
    log.verify_orders(&[&initial, &pending, &failed]);
    Ok(())
}
