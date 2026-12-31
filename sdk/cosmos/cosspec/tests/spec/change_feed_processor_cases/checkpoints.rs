// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{
    insert, page_size, partition_keys, stop_after, wave, wire, Deliveries, EXPIRATION, POLL, RENEW,
};
use azure_data_cosmos::{
    change_feed::{
        ChangeFeedCheckpointPolicy, ChangeFeedHandlerContext, ChangeFeedProcessor,
        LeaseStoreOptions,
    },
    options::{ChangeFeedMode, ChangeFeedStartFrom},
};
use cosspec::{spec_test, ExclusiveContainer, HttpTap, SpecResult};
use std::time::Duration;

/// Eager checkpoints each nonempty page as one batch before reading ahead without an idle wait.
#[spec_test]
pub async fn eager_checkpoints_before_every_next_read(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let items = wave(&keys, "eager", 100);
    let idle_delay = Duration::from_secs(20);
    insert(source.client(), &items).await?;
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.record(|ctx, items| {
            log_handler_context(ctx, items.len());
            async { Ok(()) }
        }),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(idle_delay)
    .with_max_item_count(page_size(10))
    .build()?;
    tap.clear();
    stop_after(&worker, &log, async {
        worker.start().await?;
        wire::wait_for_checkpointed_orders(&leases, &tap, &log, &items).await?;
        Ok(())
    })
    .await?;
    log.verify_orders(&[&items]);
    let requests = wire::reads(&tap)?;
    let callbacks = log.batches();
    for range in keys.keys() {
        let pages: Vec<_> = requests.iter().filter(|r| &r.range == range).collect();
        assert!(
            pages.iter().all(|p| p.hint.as_deref() == Some("10")),
            "page hint on {range}"
        );
        let nonempty: Vec<_> = pages.into_iter().filter(|p| !p.ids.is_empty()).collect();
        assert!(nonempty.len() > 1, "only one page on {range}");
        let batches: Vec<_> = callbacks
            .iter()
            .filter(|b| &b.range == range)
            .map(|b| b.ids())
            .collect();
        let ids: Vec<_> = nonempty
            .iter()
            .map(|p| p.ids.iter().map(String::as_str).collect::<Vec<_>>())
            .collect();
        assert_eq!(ids, batches, "page boundaries on {range}");
        for page in &nonempty {
            wire::confirmed_before_next(&tap, &log, &requests, page)?;
        }
        for pair in nonempty.windows(2) {
            let completed = pair[0].end.ok_or("incomplete backlog page")?;
            assert!(
                pair[1].start.duration_since(completed) < idle_delay,
                "idle delay on {range}"
            );
        }
    }
    Ok(())
}

fn log_handler_context(ctx: &ChangeFeedHandlerContext, items: usize) {
    let diagnostics = ctx.diagnostics();
    let status = diagnostics.effective_status();
    let code = status.map(|s| u16::from(s.status_code()));
    let substatus = status.and_then(|s| s.sub_status()).map(|s| s.value());
    let regions = diagnostics.regions_contacted();
    let regions: Vec<_> = regions.iter().map(|r| r.as_str()).collect();
    eprintln!(
        "{ctx:?} lease={} items={items} activity_id={} status={code:?} substatus={substatus:?} duration_ms={:.3} ru={} requests={} regions={regions:?}",
        ctx.lease_token(),
        diagnostics.activity_id(),
        diagnostics.duration().as_secs_f64() * 1000.0,
        diagnostics.total_request_charge().value(),
        diagnostics.request_count(),
    );
}

/// Three accepted waves and lease renewals leave the durable position at the baseline.
#[spec_test]
pub async fn deferred_accumulates_three_waves(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let initial = wave(&keys, "baseline", 10);
    insert(source.client(), &initial).await?;
    let log = Deliveries::default();
    let waves = ["one", "two", "three"].map(|name| (name, wave(&keys, name, 1)));
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(POLL)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
        max_interval: Duration::from_secs(300),
    })
    .with_lease_renew_interval(RENEW)
    .build()?;
    stop_after(&worker, &log, async {
        worker.start().await?;
        let baseline = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &initial).await?;
        let reads = wire::reads(&tap)?;
        for range in keys.keys() {
            let first = reads
                .iter()
                .find(|p| &p.range == range && !p.ids.is_empty())
                .ok_or_else(|| format!("missing first nonempty page on {range}"))?;
            wire::confirmed_before_next(&tap, &log, &reads, first)?;
        }
        let mut previous = baseline.clone();
        for (name, items) in &waves {
            insert(source.client(), items).await?;
            let accepted = wire::wait_for_accepted_orders(&tap, &log, items).await?;
            for id in keys.keys() {
                assert!(previous[id] != accepted[id], "no progress on {id}");
            }
            previous = accepted;
            assert!(
                wire::positions(&wire::leases(&leases).await?) == baseline,
                "premature checkpoint in wave {name}"
            );
        }
        let pending = wire::leases(&leases).await?;
        let renewed = wire::wait_leases(&leases, "renewal with Deferred work pending", |records| {
            keys.keys().all(|id| {
                records
                    .get(id)
                    .is_some_and(|r| r.last_heartbeat_at != pending[id].last_heartbeat_at)
            })
        })
        .await?;
        assert!(
            wire::positions(&renewed) == baseline,
            "renewal flushed pending progress"
        );
        Ok(())
    })
    .await?;
    let [(_, one), (_, two), (_, three)] = &waves;
    log.verify_orders(&[&initial, one, two, three]);
    Ok(())
}

/// The scheduled Deferred checkpoint persists pending progress even on an idle source.
#[spec_test]
pub async fn deferred_checkpoints_when_idle(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let first = wave(&keys, "initial", 1);
    insert(source.client(), &first).await?;
    let log = Deliveries::default();
    let interval = Duration::from_secs(8);
    let pending = wave(&keys, "pending", 1);
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(POLL)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
        max_interval: interval,
    })
    .build()?;
    stop_after(&worker, &log, async {
        worker.start().await?;
        let baseline = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &first).await?;
        let reads = wire::reads(&tap)?;
        let mut confirmed = Vec::new();
        for range in keys.keys() {
            let page = reads
                .iter()
                .find(|r| &r.range == range && !r.ids.is_empty())
                .ok_or_else(|| format!("missing initial page on {range}"))?;
            confirmed.push((
                range,
                wire::confirmed_before_next(&tap, &log, &reads, page)?,
            ));
        }
        insert(source.client(), &pending).await?;
        let target = wire::wait_for_accepted_orders(&tap, &log, &pending).await?;
        assert!(
            wire::positions(&wire::leases(&leases).await?) == baseline,
            "flushed before idle interval"
        );
        wire::wait_leases(&leases, "scheduled checkpoint while idle", |r| {
            wire::positions(r) == target
        })
        .await?;
        let writes = wire::lease_writes(&tap, "ReplaceItem")?;
        for (id, at) in confirmed {
            assert!(
                writes.iter().any(|(w, d)| d["recordId"] == *id
                    && d["payload"]["continuation_token"] == target[id]
                    && w.status().is_some_and(|s| (200..300).contains(&s))
                    && w.started_at >= at + interval),
                "no scheduled write on {id}"
            );
        }
        Ok(())
    })
    .await?;
    log.verify_orders(&[&first, &pending]);
    Ok(())
}

/// After stop, the same worker must steal its expired leases before replaying Deferred work.
#[spec_test]
pub async fn stop_redelivers_deferred_progress(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let keys = partition_keys(source.client()).await?;
    let first = wave(&keys, "initial", 1);
    insert(source.client(), &first).await?;
    let pending = wave(&keys, "pending", 10);
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-a",
        ChangeFeedMode::LatestVersion,
        log.accept(),
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_feed_poll_delay(POLL)
    .with_lease_acquire_interval(RENEW)
    .with_lease_renew_interval(RENEW)
    .with_lease_expiration_interval(EXPIRATION)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
        max_interval: Duration::from_secs(300),
    })
    .build()?;
    let saved = stop_after(&worker, &log, async {
        worker.start().await?;
        let saved = wire::wait_for_checkpointed_orders(&leases, &tap, &log, &first).await?;
        insert(source.client(), &pending).await?;
        wire::wait_for_accepted_orders(&tap, &log, &pending).await?;
        assert!(
            wire::positions(&wire::leases(&leases).await?) == saved,
            "pending orders already checkpointed"
        );
        assert!(wire::lease_writes(&tap, "ReplaceItem")?
            .iter()
            .all(|(w, _)| w.completed_at.is_some()));
        Ok(saved)
    })
    .await?;
    log.verify_orders(&[&first, &pending]);
    let retained = wire::retained_leases(&leases, &saved).await?;
    tap.clear();
    log.clear();
    stop_after(&worker, &log, async {
        worker.start().await?;
        wire::resumed_after_expiration(&tap, &saved, &retained, EXPIRATION, "worker-a").await?;
        log.wait_for_orders(&pending).await
    })
    .await?;
    log.verify_orders_allowing_replays(&[&pending], &[&first]);
    Ok(())
}

/// A second start reads the existing marker without acquiring the lock or creating leases.
#[spec_test]
pub async fn restart_skips_initialization(
    #[profile(super::orders)] source: ExclusiveContainer,
    #[profile(super::leases)] leases: ExclusiveContainer,
    tap: HttpTap,
) -> SpecResult {
    let mut keys = partition_keys(source.client()).await?;
    let log = Deliveries::default();
    let worker = ChangeFeedProcessor::builder(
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
    .with_lease_acquire_interval(RENEW)
    .with_lease_renew_interval(RENEW)
    .with_lease_expiration_interval(EXPIRATION)
    .build()?;
    stop_after(&worker, &log, async {
        worker.start().await?;
        Ok(())
    })
    .await?;
    assert!(log.batches().is_empty(), "callback before the first order");
    tap.clear();
    log.clear();
    let (target, pk) = keys.pop_first().unwrap();
    let item = wave(&[(target.clone(), pk)].into(), "new", 1);
    stop_after(&worker, &log, async {
        worker.start().await?;
        wire::wait_reads(&tap, "first target response", |r| {
            r.iter().any(|p| p.range == target && p.end.is_some())
        })
        .await?;
        insert(source.client(), &item).await?;
        log.wait_for_orders(&item).await
    })
    .await?;
    log.verify_orders(&[&item]);
    let records = tap.records();
    assert_eq!(
        records
            .iter()
            .filter(|r| r.is("ReadItem") && r.url.ends_with(".info") && r.status() == Some(200))
            .count(),
        1
    );
    assert!(!records.iter().any(|r| r.url.ends_with(".lock")));
    assert!(wire::lease_writes(&tap, "CreateItem")?.is_empty());
    Ok(())
}
