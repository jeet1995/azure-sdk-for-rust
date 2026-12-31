// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

mod basic;
mod checkpoints;
mod concurrency;
mod custom;
mod isolation;
mod lifecycle;
mod modes;
mod monitoring;
mod positions;
mod recovery;
mod topology;
mod wire;

use azure_data_cosmos::{
    change_feed::{ChangeFeedHandlerContext, ChangeFeedProcessor},
    feed::FeedRange,
    models::{ChangeFeedItem, ChangeFeedOperationType},
    options::MaxItemCountHint,
    ContainerClient,
};
use cosspec::{testdata::Dataset, ContainerProfile, SpecResult};
use futures::{future::BoxFuture, FutureExt};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt,
    future::Future,
    num::NonZeroU32,
    panic::{resume_unwind, AssertUnwindSafe},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::watch,
    time::{interval, timeout},
};

const WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(200);
const RENEW: Duration = Duration::from_secs(1);
const EXPIRATION: Duration = Duration::from_secs(2);

fn orders() -> ContainerProfile {
    ContainerProfile {
        name: "orders",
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

fn sharded_leases() -> ContainerProfile {
    ContainerProfile {
        name: "sharded_leases",
        physical_partitions: 2,
        ..leases()
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
struct Order {
    id: String,
    pk: String,
    value: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    padding: String,
}

impl fmt::Debug for Order {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Order")
            .field("pk", &self.pk)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

// A probe key is useful only after the SDK routes it to the exact target range.
type Keys = BTreeMap<String, String>;
type Wave = BTreeMap<String, Vec<Order>>;

fn lease_id(range: &FeedRange) -> String {
    let min = range.min_inclusive().to_hex();
    let max = range.max_exclusive().to_hex();
    format!(
        "{}-{}",
        min.trim_end_matches("00"),
        max.trim_end_matches("00")
    )
}

async fn keys_for(source: &ContainerClient, ranges: &[FeedRange]) -> SpecResult<Keys> {
    let mut keys = Keys::new();
    for i in 0..10_000 {
        let pk = format!("customer-{i}");
        let routed = source.feed_range_from_partition_key(&pk, None).await?;
        if let [range] = routed.as_slice() {
            if ranges.contains(range) {
                keys.entry(lease_id(range)).or_insert(pk);
            }
        }
        if keys.len() == ranges.len() {
            return Ok(keys);
        }
    }
    let missing: Vec<_> = ranges
        .iter()
        .map(lease_id)
        .filter(|id| !keys.contains_key(id))
        .collect();
    Err(format!("No routing key after 10,000 candidates for {missing:?}").into())
}

async fn partition_keys(source: &ContainerClient) -> SpecResult<Keys> {
    let ranges = source.read_feed_ranges(None).await?;
    assert!(
        ranges.len() >= 2,
        "Expected multiple source ranges: {ranges:?}"
    );
    keys_for(source, &ranges).await
}

fn wave(keys: &Keys, name: &str, count: usize) -> Wave {
    keys.iter()
        .map(|(range, pk)| {
            let documents = (0..count)
                .map(|n| Order {
                    id: format!("{name}-{pk}-{n}"),
                    pk: pk.clone(),
                    value: 1,
                    padding: String::new(),
                })
                .collect();
            (range.clone(), documents)
        })
        .collect()
}

async fn insert(source: &ContainerClient, items: &Wave) -> SpecResult {
    for item in items.values().flatten() {
        source.create_item(&item.pk, &item.id, item, None).await?;
    }
    Ok(())
}

fn page_size(size: u32) -> MaxItemCountHint {
    MaxItemCountHint::Limit(NonZeroU32::new(size).unwrap())
}

fn one_range(keys: &Keys) -> Keys {
    let (id, pk) = keys.first_key_value().unwrap();
    [(id.clone(), pk.clone())].into()
}

#[derive(Clone)]
struct Batch {
    range: String,
    entered: Instant,
    succeeded: Option<Instant>,
    items: Vec<Order>,
    change_count: usize,
    deletes: usize,
}

impl Batch {
    fn ids(&self) -> Vec<&str> {
        self.items.iter().map(|doc| doc.id.as_str()).collect()
    }
}

#[derive(Clone, Default)]
struct Deliveries {
    batches: Arc<Mutex<Vec<Batch>>>,
    gate: Arc<Gate>,
}

#[derive(Default)]
struct Gate {
    open: watch::Sender<bool>,
}

impl Gate {
    fn release(&self) {
        self.open.send_replace(true);
    }
    async fn wait(&self) {
        let mut gate = self.open.subscribe();
        gate.wait_for(|open| *open)
            .await
            .expect("gate sender retained");
    }
}

impl Deliveries {
    fn record<F, Fut>(
        &self,
        action: F,
    ) -> impl Fn(
        ChangeFeedHandlerContext,
        Vec<ChangeFeedItem<Order>>,
    ) -> BoxFuture<'static, azure_data_cosmos::Result<()>>
           + Send
           + Sync
           + 'static
    where
        F: Fn(&ChangeFeedHandlerContext, &[ChangeFeedItem<Order>]) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = azure_data_cosmos::Result<()>> + Send + 'static,
    {
        let batches = self.batches.clone();
        move |ctx, changes| {
            let items: Vec<_> = changes
                .iter()
                .filter_map(|item| item.current().cloned())
                .collect();
            let deletes = changes
                .iter()
                .filter(|item| item.operation_type() == Some(ChangeFeedOperationType::Delete))
                .count();
            let index = {
                let mut log = batches.lock().unwrap();
                let index = log.len();
                log.push(Batch {
                    range: ctx.lease_token().into(),
                    entered: Instant::now(),
                    succeeded: None,
                    items,
                    change_count: changes.len(),
                    deletes,
                });
                index
            };
            // Call outside the lock and before constructing the future: a synchronous
            // panic must be distinguishable from one while polling the future.
            let result = action(&ctx, &changes);
            let batches = batches.clone();
            async move {
                result.await?;
                batches.lock().unwrap()[index].succeeded = Some(Instant::now());
                Ok(())
            }
            .boxed()
        }
    }

    fn block_orders_with_prefix(
        &self,
        prefix: &'static str,
    ) -> impl Fn(
        ChangeFeedHandlerContext,
        Vec<ChangeFeedItem<Order>>,
    ) -> BoxFuture<'static, azure_data_cosmos::Result<()>>
           + Send
           + Sync
           + 'static {
        let gate = self.gate.clone();
        self.record(move |_, changes| {
            let hold = changes
                .iter()
                .filter_map(|c| c.current())
                .any(|order| order.id.starts_with(prefix));
            let gate = gate.clone();
            async move {
                if hold {
                    gate.wait().await;
                }
                Ok(())
            }
        })
    }

    fn accept(
        &self,
    ) -> impl Fn(
        ChangeFeedHandlerContext,
        Vec<ChangeFeedItem<Order>>,
    ) -> BoxFuture<'static, azure_data_cosmos::Result<()>>
           + Send
           + Sync
           + 'static {
        self.record(|_, _| async { Ok(()) })
    }

    fn clear(&self) {
        self.batches.lock().unwrap().clear();
    }

    fn batches(&self) -> Vec<Batch> {
        self.batches.lock().unwrap().clone()
    }

    // Require one successful copy on the intended range, not every redelivery.
    async fn wait_for_orders(&self, expected: &Wave) -> SpecResult {
        let missing = || {
            let log = self.batches.lock().unwrap();
            expected
                .iter()
                .flat_map(|(range, docs)| docs.iter().map(move |doc| (range, doc)))
                .filter(|(range, doc)| {
                    !log.iter().any(|b| {
                        &b.range == *range && b.succeeded.is_some() && b.items.contains(doc)
                    })
                })
                .map(|(range, doc)| (doc.pk.clone(), doc.id.clone(), range.clone()))
                .collect::<Vec<_>>()
        };
        if until("successful deliveries", || missing().is_empty())
            .await
            .is_err()
        {
            return Err(format!(
                "Missing successful (pk, id, range): {:?}; handler invocations: {}",
                missing(),
                self.batches.lock().unwrap().len()
            )
            .into());
        }
        Ok(())
    }

    fn verify_orders(&self, waves: &[&Wave]) {
        self.verify_orders_allowing_replays(waves, &[]);
    }

    // Compare every copy by customer identity, independently of lease changes.
    // Only current writes must succeed again; older orders may be redelivered.
    fn verify_orders_allowing_replays(&self, required: &[&Wave], prior: &[&Wave]) {
        let mut originals = BTreeMap::new();
        for order in required
            .iter()
            .chain(prior)
            .flat_map(|wave| wave.values().flatten())
        {
            originals
                .entry((&order.pk, &order.id))
                .or_insert_with(Vec::new)
                .push(order);
        }
        let mut successful = BTreeMap::new();
        let log = self.batches();
        for batch in log.iter() {
            assert!(batch.change_count > 0, "empty callback on {}", batch.range);
            assert_eq!(
                batch.items.len(),
                batch.change_count,
                "missing order on {}",
                batch.range
            );
            for item in &batch.items {
                let key = (&item.pk, &item.id);
                let versions = originals
                    .get(&key)
                    .unwrap_or_else(|| panic!("unexpected order {key:?}"));
                assert!(versions.contains(&item), "altered order {key:?}");
                if batch.succeeded.is_some() {
                    successful.entry(key).or_insert_with(Vec::new).push(item);
                }
            }
        }
        for order in required.iter().flat_map(|wave| wave.values().flatten()) {
            let key = (&order.pk, &order.id);
            assert!(
                successful
                    .get(&key)
                    .is_some_and(|versions| versions.contains(&order)),
                "no successful delivery of expected version of {key:?}"
            );
        }
    }
}

async fn until(event: &str, mut ready: impl FnMut() -> bool) -> SpecResult {
    timeout(WAIT, async {
        let mut ticks = interval(Duration::from_millis(40));
        loop {
            ticks.tick().await;
            if ready() {
                return;
            }
        }
    })
    .await
    .map_err(|_| format!("Timed out waiting for {event}").into())
}

// Install cleanup before polling the action. A cancelled handler cannot hold
// teardown hostage, and a cleanup error never replaces an earlier failure.
async fn stop_after<D: serde::de::DeserializeOwned + Send + 'static, T>(
    worker: &ChangeFeedProcessor<D>,
    log: &Deliveries,
    action: impl Future<Output = SpecResult<T>>,
) -> SpecResult<T> {
    let result = AssertUnwindSafe(timeout(Duration::from_secs(120), Box::pin(action)))
        .catch_unwind()
        .await;
    log.gate.release();
    let cleanup: SpecResult = match timeout(WAIT, worker.stop()).await {
        Ok(result) => result.map_err(Into::into),
        Err(_) => Err("Timed out stopping processor".into()),
    };
    if let Err(error) = &cleanup {
        tracing::error!(%error, "processor teardown failed");
    }
    let value = result
        .unwrap_or_else(|panic| resume_unwind(panic))
        .map_err(|_| "processor action timed out")??;
    cleanup?;
    Ok(value)
}
