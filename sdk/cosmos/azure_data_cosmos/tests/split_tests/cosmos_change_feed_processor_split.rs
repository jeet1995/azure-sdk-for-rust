// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Live CFP split journeys. Require both live and split test categories,
//! `ACCOUNT_HOST` and the Entra/ARM settings in `ExistingDatabase::from_env`.

use super::{
    cosmos_query_split::force_split_and_wait,
    framework::{
        probe_data_plane_ready, resource_manager::ExistingDatabase, CosmosResourceManager,
        ResourceThroughput, TestRunContext,
    },
};
use azure_data_cosmos::{
    change_feed::{
        ChangeFeedCheckpointPolicy, ChangeFeedProcessor, ChangeFeedProcessorMonitor,
        LeaseStoreOptions,
    },
    feed::FeedRange,
    options::{ChangeFeedMode, ChangeFeedStartFrom, ReadFeedRangesOptions, Region},
    AccountEndpoint, AccountReference, ContainerClient, CosmosClient, CosmosClientBuilder,
    CosmosRuntime, FeedScope, RoutingStrategy,
};
use futures::{FutureExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    panic::{resume_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{interval, timeout},
};
use uuid::Uuid;

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;
const WAIT: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_secs(15);
const MARKER: &str = "split-marker";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Order {
    id: String,
    pk: String,
    amount: u32,
}

#[derive(Default)]
struct Callbacks {
    entered: Vec<Vec<Order>>,
    succeeded: Vec<Order>,
}

impl Callbacks {
    fn completed(&self, originals: &[Order]) -> bool {
        originals.iter().all(|order| self.succeeded.contains(order))
    }
    fn verify(&self, originals: &[Order]) {
        for order in self.entered.iter().flatten() {
            assert!(
                originals.contains(order),
                "unexpected or altered order {}",
                order.id
            );
        }
        let identities = |orders: &[Order]| {
            orders
                .iter()
                .map(|item| (item.pk.clone(), item.id.clone()))
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(identities(&self.succeeded), identities(originals));
    }
}

#[derive(Clone, Copy)]
enum Split {
    DuringCallback,
    Stopped { verify: bool },
    Monitor,
}

#[tokio::test]
async fn split_during_marker_callback() -> Result {
    run(Split::DuringCallback).await
}

#[tokio::test]
async fn split_while_stopped() -> Result {
    run(Split::Stopped { verify: false }).await
}

#[tokio::test]
async fn split_while_stopped_with_verification() -> Result {
    run(Split::Stopped { verify: true }).await
}

#[tokio::test]
async fn monitor_split_without_restart() -> Result {
    run(Split::Monitor).await
}

async fn independent_client(endpoint: &str, db: &ExistingDatabase) -> Result<CosmosClient> {
    let runtime = CosmosRuntime::builder().build().await?;
    let account =
        AccountReference::with_credential(endpoint.parse::<AccountEndpoint>()?, db.credential());
    let region = Region::new(std::env::var("COSMOS_LOCATION")?);
    Ok(CosmosClientBuilder::new()
        .with_runtime(runtime)
        .build(account, RoutingStrategy::ProximityTo(region))
        .await?)
}

async fn run(scenario: Split) -> Result {
    let endpoint = std::env::var("ACCOUNT_HOST")?;
    let db = Arc::new(ExistingDatabase::from_env(&endpoint)?);
    let setup = async {
        let name = format!("spec-{}", Uuid::new_v4());
        let leases = format!("spec-{}", Uuid::new_v4());
        for (id, path, ru) in [(&name, "/pk", 1000), (&leases, "/id", 400)] {
            let resource =
                json!({"id":id,"partitionKey":{"paths":[path],"kind":"Hash","version":2}});
            db.create_or_update_container(
                db.name(),
                id,
                &resource,
                Some(ResourceThroughput::Manual(ru)),
            )
            .await?;
        }
        let observer = independent_client(&endpoint, &db).await?;
        let context = TestRunContext::new(observer, None, Some(db.clone()), Vec::new(), false);
        let worker_client = independent_client(&endpoint, &db).await?;
        let database = worker_client.database_client(db.name());
        let source = database.container_client(&name, None).await?;
        let lease_container = database.container_client(&leases, None).await?;
        let observed = context.client().database_client(db.name());
        let observed_source = observed.container_client(&name, None).await?;
        let observed_leases = observed.container_client(&leases, None).await?;
        timeout(
            WAIT,
            probe_data_plane_ready("split source", &observed_source, 1),
        )
        .await??;
        timeout(
            WAIT,
            probe_data_plane_ready("split leases", &observed_leases, 1),
        )
        .await??;
        let (events, mut log) = watch::channel(Callbacks::default());
        let events = Arc::new(events);
        let (open, gate) = watch::channel(false);
        let hold_once = AtomicBool::new(matches!(scenario, Split::DuringCallback));
        let worker = ChangeFeedProcessor::<Order>::builder(
            source,
            LeaseStoreOptions::cosmos_db(lease_container),
            "billing",
            "worker-a",
            ChangeFeedMode::LatestVersion,
            move |_, items| {
                let orders: Vec<_> = items
                    .iter()
                    .filter_map(|item| item.current().cloned())
                    .collect();
                let hold = orders.iter().any(|order| order.id == MARKER)
                    && hold_once.swap(false, Ordering::SeqCst);
                events.send_modify(|log| log.entered.push(orders.clone()));
                let events = events.clone();
                let mut gate = gate.clone();
                async move {
                    if hold {
                        gate.wait_for(|released| *released)
                            .await
                            .expect("marker gate retained");
                    }
                    events.send_modify(|log| log.succeeded.extend(orders));
                    Ok(())
                }
            },
        )
        .with_start_from(ChangeFeedStartFrom::Beginning)
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_lease_verification_enabled_on_restart(matches!(
            scenario,
            Split::Stopped { verify: true }
        ))
        .build()?;
        let exercise = async {
            let parent = ranges(&observed_source).await?;
            if parent.len() != 1 {
                return Err(format!(
                    "inconclusive: expected one initial range, got {}",
                    parent.len()
                )
                .into());
            }
            let mut originals = Vec::new();
            write_orders(&observed_source, &parent, "initial", &mut originals).await?;
            worker.start().await?;
            timeout(WAIT, log.wait_for(|seen| seen.completed(&originals))).await??;
            if matches!(scenario, Split::DuringCallback) {
                let marker = Order {
                    id: MARKER.into(),
                    pk: originals[0].pk.clone(),
                    amount: 42,
                };
                observed_source
                    .create_item(&marker.pk, &marker.id, &marker, None)
                    .await?;
                originals.push(marker);
                timeout(
                    WAIT,
                    log.wait_for(|seen| {
                        seen.entered
                            .iter()
                            .flatten()
                            .any(|order| order.id == MARKER)
                    }),
                )
                .await??;
                assert_eq!(ranges(&observed_source).await?, parent);
                eprintln!("Marker entered before the split and is held");
            } else {
                wait_for_parent_checkpoint(&observed_leases).await?;
                worker.stop().await?;
            }
            let before = stored(&observed_leases).await?;
            let count =
                force_split_and_wait(&context, &observed, &observed_source, &name, parent.len())
                    .await?;
            let children = ranges(&observed_source).await?;
            assert_eq!(count, 2);
            assert_eq!(children.len(), 2);
            assert_eq!(children[0].min_inclusive(), parent[0].min_inclusive());
            assert_eq!(children[0].max_exclusive(), children[1].min_inclusive());
            assert_eq!(children[1].max_exclusive(), parent[0].max_exclusive());
            eprintln!("Independent observer confirmed two contiguous children covering the parent");
            if matches!(scenario, Split::DuringCallback) {
                assert!(!log
                    .borrow()
                    .succeeded
                    .iter()
                    .any(|order| order.id == MARKER));
                open.send_replace(true);
                timeout(
                    WAIT,
                    log.wait_for(|seen| seen.succeeded.iter().any(|order| order.id == MARKER)),
                )
                .await??;
                eprintln!("Marker completed after the split");
            }
            write_orders(&observed_source, &children, "children", &mut originals).await?;
            match scenario {
                Split::Monitor => {
                    let monitor = ChangeFeedProcessorMonitor::new(
                        observed_source.clone(),
                        LeaseStoreOptions::cosmos_db(observed_leases.clone()),
                        "billing",
                        ChangeFeedMode::LatestVersion,
                    )?;
                    let lag = monitor.estimate_lag().await?;
                    assert!(lag.total_estimated_lag() > 0);
                    assert!(
                        before == stored(&observed_leases).await?,
                        "monitor mutated the stored leases"
                    );
                    return Ok(originals);
                }
                Split::Stopped { .. } => worker.start().await?,
                Split::DuringCallback => assert_eq!(
                    originals
                        .iter()
                        .map(|o| (&o.pk, &o.id))
                        .collect::<BTreeSet<_>>()
                        .len(),
                    31
                ),
            }
            let expected: BTreeSet<_> = children.iter().map(lease_id).collect();
            let mut ticks = interval(POLL);
            timeout(WAIT, async {
                loop {
                    ticks.tick().await;
                    let records = stored(&observed_leases).await?;
                    let actual: BTreeSet<_> = records.keys()
                        .filter(|id| !id.starts_with('.'))
                        .cloned()
                        .collect();
                    let delivered = log.borrow().completed(&originals);
                    eprintln!(
                        "Recovery: {}/{} successful identities, parent present={}, child set complete={}",
                        originals.iter().filter(|item| log.borrow().succeeded.contains(item)).count(),
                        originals.len(),
                        actual.contains(&lease_id(&parent[0])),
                        actual == expected
                    );
                    if delivered && actual == expected {
                        return Ok::<_, Box<dyn Error>>(());
                    }
                }
            })
            .await
            .map_err(|_| "confirmed physical split but child delivery or lease recovery timed out")??;
            Ok::<_, Box<dyn Error>>(originals)
        };
        let outcome = AssertUnwindSafe(timeout(Duration::from_secs(40 * 60), Box::pin(exercise)))
            .catch_unwind()
            .await;
        open.send_replace(true);
        let stopped = timeout(WAIT, worker.stop()).await;
        if !matches!(stopped, Ok(Ok(()))) {
            eprintln!("Processor shutdown failed or timed out");
        }
        let originals = outcome.unwrap_or_else(|panic| resume_unwind(panic))??;
        stopped??;
        if !matches!(scenario, Split::Monitor) {
            log.borrow().verify(&originals);
        }
        Ok::<_, Box<dyn Error>>(())
    };
    let outcome = AssertUnwindSafe(Box::pin(setup)).catch_unwind().await;
    let cleanup = db.cleanup().await;
    outcome.unwrap_or_else(|panic| resume_unwind(panic))?;
    Ok(cleanup?)
}

fn lease_id(range: &FeedRange) -> String {
    let min = range.min_inclusive().to_hex();
    let max = range.max_exclusive().to_hex();
    format!(
        "{}-{}",
        min.trim_end_matches("00"),
        max.trim_end_matches("00")
    )
}

async fn ranges(source: &ContainerClient) -> Result<Vec<FeedRange>> {
    let mut ranges = source
        .read_feed_ranges(Some(
            ReadFeedRangesOptions::default().with_force_refresh(true),
        ))
        .await?;
    ranges.sort_by(|a, b| a.min_inclusive().cmp(b.min_inclusive()));
    Ok(ranges)
}

async fn write_orders(
    source: &ContainerClient,
    ranges: &[FeedRange],
    phase: &str,
    originals: &mut Vec<Order>,
) -> Result {
    for (index, range) in ranges.iter().enumerate() {
        let mut target = None;
        for i in 0..10_000 {
            let pk = format!("customer-{i}");
            if source
                .feed_range_from_partition_key(&pk, None)
                .await?
                .as_slice()
                == std::slice::from_ref(range)
            {
                target = Some(pk);
                break;
            }
        }
        let pk = target.ok_or_else(|| format!("no logical key for {range}"))?;
        for n in 0..10 {
            let order = Order {
                id: format!("{phase}-{index}-{n}"),
                pk: pk.clone(),
                amount: 100 + n,
            };
            source.create_item(&pk, &order.id, &order, None).await?;
            originals.push(order);
        }
    }
    Ok(())
}

async fn stored(container: &ContainerClient) -> Result<BTreeMap<String, Value>> {
    let rows: Vec<Value> = container
        .query_items("SELECT * FROM c", FeedScope::full_container(), None)
        .await?
        .try_collect()
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            (
                row["recordId"]
                    .as_str()
                    .expect("missing record id")
                    .to_owned(),
                row,
            )
        })
        .collect())
}

async fn wait_for_parent_checkpoint(container: &ContainerClient) -> Result {
    let mut ticks = interval(POLL);
    timeout(WAIT, async {
        loop {
            ticks.tick().await;
            let records = stored(container).await?;
            if records
                .get("-FF")
                .is_some_and(|row| row["payload"]["continuation_token"].is_string())
            {
                return Ok(());
            }
        }
    })
    .await?
}
