// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use azure_data_cosmos::{
    change_feed::{ChangeFeedCheckpointPolicy, ChangeFeedProcessor, LeaseStoreOptions},
    feed::FeedRange,
    models::ChangeFeedItem,
    options::{ChangeFeedMode, ChangeFeedStartFrom},
    ContainerClient,
};
use cosspec::{spec_test, testdata::Dataset, ContainerProfile, ExclusiveContainer, SpecResult};
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    panic::{resume_unwind, AssertUnwindSafe},
    time::Duration,
};
use tokio::{sync::watch, time::timeout};

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Order {
    id: String,
    pk: String,
    amount_cents: u32,
}

struct Original {
    range: FeedRange,
    order: Order,
}

struct Batch {
    lease_token: String,
    range: Option<FeedRange>,
    items: Vec<ChangeFeedItem<Order>>,
}

/// A new billing worker delivers existing orders intact from every source range,
/// without unexpected orders or empty callbacks. Redeliveries must also match.
#[spec_test]
pub async fn delivers_existing_orders_from_every_partition(
    #[profile(self::multi_partition)] source: ExclusiveContainer,
    #[profile(self::leases)] leases: ExclusiveContainer,
) -> SpecResult {
    // Setup
    let ranges = source.client().read_feed_ranges(None).await?;
    assert!(
        ranges.len() >= 2,
        "Expected multiple feed ranges: {ranges:?}"
    );
    let expected = insert_orders_per_range(source.client(), &ranges, 10).await?;
    let ranges_by_lease: HashMap<_, _> = ranges
        .into_iter()
        .map(|range| (lease_id(&range), range))
        .collect();

    // Notifications may coalesce, but the append-only log keeps every callback.
    let (record, mut deliveries) = watch::channel(Vec::<Batch>::new());
    let processor = ChangeFeedProcessor::<Order>::builder(
        source.client().clone(),
        LeaseStoreOptions::cosmos_db(leases.client().clone()),
        "billing",
        "worker-01",
        ChangeFeedMode::LatestVersion,
        move |ctx, items| {
            let lease_token = ctx.lease_token().to_owned();
            let range = ranges_by_lease.get(&lease_token).cloned();
            let batch = Batch {
                lease_token,
                range,
                items,
            };
            record.send_modify(|log| log.push(batch));
            async { Ok(()) }
        },
    )
    .with_start_from(ChangeFeedStartFrom::Beginning)
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .build()?;

    // Action
    let outcome = stop_after(&processor, async {
        timeout(Duration::from_secs(60), processor.start())
            .await
            .map_err(|_| "Timed out starting billing/worker-01")??;
        wait_for_all_orders(&mut deliveries, &expected).await
    })
    .await;

    // Verify the full log, including duplicates received during stop.
    let log = deliveries.borrow();
    for batch in log.iter() {
        let range = batch
            .range
            .as_ref()
            .unwrap_or_else(|| panic!("Unmapped lease token {}", batch.lease_token));
        assert!(!batch.items.is_empty(), "Empty callback for {range:?}");
        for item in &batch.items {
            let order = item.current().expect("Unmapped change: no current order");
            let original = expected
                .get(&order.id)
                .unwrap_or_else(|| panic!("Unexpected order {} in {range:?}", order.id));
            assert_eq!(range, &original.range, "Wrong range for {}", order.id);
            assert_eq!(order, &original.order, "Changed order {}", order.id);
        }
    }
    outcome?;
    let missing = missing_by_range(&expected, &log);
    assert!(missing.is_empty(), "Missing orders by range: {missing:?}");
    Ok(())
}

// Install the cleanup boundary before polling start. Finish it before cosspec
// tears down either container, even if the action fails or unwinds.
async fn stop_after(
    processor: &ChangeFeedProcessor<Order>,
    action: impl Future<Output = SpecResult>,
) -> SpecResult {
    let outcome = AssertUnwindSafe(action).catch_unwind().await;
    let cleanup: SpecResult = match timeout(Duration::from_secs(60), processor.stop()).await {
        Ok(result) => result.map_err(Into::into),
        Err(_) => Err("Timed out stopping billing/worker-01".into()),
    };
    if let Err(error) = &cleanup {
        tracing::error!(%error, "Change feed processor cleanup failed");
    }
    match outcome {
        Ok(result) => result.and(cleanup),
        Err(panic) => resume_unwind(panic),
    }
}

async fn wait_for_all_orders(
    deliveries: &mut watch::Receiver<Vec<Batch>>,
    expected: &HashMap<String, Original>,
) -> SpecResult {
    let ready = deliveries.wait_for(|log| missing_by_range(expected, log).is_empty());
    let reason = match timeout(Duration::from_secs(60), ready).await {
        Ok(Ok(_)) => return Ok(()),
        Ok(Err(_)) => "Recorder closed",
        Err(_) => "Timed out after 60s",
    };
    let missing = missing_by_range(expected, &deliveries.borrow());
    Err(format!("{reason}; missing orders by range: {missing:?}").into())
}

fn missing_by_range<'a>(
    expected: &'a HashMap<String, Original>,
    log: &[Batch],
) -> HashMap<&'a FeedRange, BTreeSet<&'a str>> {
    let mut missing = HashMap::<_, BTreeSet<_>>::new();
    for (id, original) in expected {
        missing
            .entry(&original.range)
            .or_default()
            .insert(id.as_str());
    }
    for batch in log {
        if let Some(ids) = batch
            .range
            .as_ref()
            .and_then(|range| missing.get_mut(range))
        {
            for item in &batch.items {
                if let Some(order) = item.current() {
                    ids.remove(order.id.as_str());
                }
            }
        }
    }
    missing.retain(|_, ids| !ids.is_empty());
    missing
}

async fn insert_orders_per_range(
    source: &ContainerClient,
    ranges: &[FeedRange],
    count: u32,
) -> SpecResult<HashMap<String, Original>> {
    let mut expected = HashMap::new();
    for (index, range) in ranges.iter().enumerate() {
        let pk = key_for_range(source, range).await?;
        for number in 1..=count {
            let order = Order {
                id: format!("order-{index}-{number}"),
                pk: pk.clone(),
                amount_cents: 1000 + number,
            };
            source.create_item(&pk, &order.id, &order, None).await?;
            expected.insert(
                order.id.clone(),
                Original {
                    range: range.clone(),
                    order,
                },
            );
        }
    }
    Ok(expected)
}

async fn key_for_range(source: &ContainerClient, range: &FeedRange) -> SpecResult<String> {
    for candidate in 0..10_000 {
        let key = format!("customer-{candidate}");
        let routed = source.feed_range_from_partition_key(&key, None).await?;
        if routed.as_slice() == std::slice::from_ref(range) {
            return Ok(key);
        }
    }
    Err(format!("No key for range {range:?} after 10,000 candidates").into())
}

// Fresh workload, stable topology: each lease ID is the canonical range ID.
// Strip whole trailing zero bytes from the public bounds, not hex digits.
fn lease_id(range: &FeedRange) -> String {
    let min = range.min_inclusive().to_hex();
    let max = range.max_exclusive().to_hex();
    format!(
        "{}-{}",
        min.trim_end_matches("00"),
        max.trim_end_matches("00")
    )
}

fn multi_partition() -> ContainerProfile {
    ContainerProfile {
        name: "multi_partition",
        partition_key_path: "/pk",
        physical_partitions: 2,
        dataset: Dataset::empty,
    }
}

fn leases() -> ContainerProfile {
    ContainerProfile {
        name: "leases",
        partition_key_path: "/id",
        physical_partitions: 1,
        dataset: Dataset::empty,
    }
}
