// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{Batch, Deliveries, Keys, Wave, WAIT};
use azure_core::{http::headers::HeaderName, time::parse_rfc3339};
use azure_data_cosmos_driver::binary_json;
use cosspec::{http_tap::HttpRecord, ExclusiveContainer, HttpTap, SpecResult};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use tokio::time::{interval, timeout};

pub(super) type Positions = BTreeMap<String, String>;
pub(super) type Leases = BTreeMap<String, Lease>;

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub(super) struct Lease {
    pub owner: Option<String>,
    pub continuation_token: Option<String>,
    pub processed_at: Option<String>,
    pub last_heartbeat_at: Option<String>,
    pub feed_range: BTreeMap<String, String>,
}

pub(super) struct Read {
    pub range: String,
    pub start: Instant,
    pub end: Option<Instant>,
    status: Option<u16>,
    pub position: Option<String>,
    pub hint: Option<String>,
    pub ids: Vec<String>,
    pub empty: bool,
}

fn header(record: &HttpRecord, name: &'static str) -> Option<String> {
    record
        .headers
        .as_ref()?
        .get_optional_str(&HeaderName::from_static(name))
        .map(str::to_owned)
}

fn json(body: &[u8]) -> SpecResult<Value> {
    if binary_json::is_binary(body) {
        Ok(binary_json::decode(body)?)
    } else {
        Ok(serde_json::from_slice(body)?)
    }
}

pub(super) fn reads(tap: &HttpTap) -> SpecResult<Vec<Read>> {
    tap.records()
        .into_iter()
        .filter(|record| {
            record
                .operation
                .as_deref()
                .is_some_and(|op| op.starts_with("ChangeFeed"))
        })
        .map(|record| {
            let min = header(&record, "x-ms-thinclient-pkrange-min")
                .ok_or("feed request missing lower bound")?;
            let max = header(&record, "x-ms-thinclient-pkrange-max")
                .ok_or("feed request missing upper bound")?;
            let range = format!(
                "{}-{}",
                min.trim_end_matches("00"),
                max.trim_end_matches("00")
            );
            let mut ids = Vec::new();
            let mut empty = record.status() == Some(304);
            if record.status() == Some(200) {
                let body = json(record.response_body.as_deref().ok_or("missing page body")?)?;
                let docs = body["Documents"]
                    .as_array()
                    .ok_or("missing page documents")?;
                empty = docs.is_empty();
                for doc in docs {
                    if let Some(id) = doc["current"]["id"]
                        .as_str()
                        .or_else(|| doc["metadata"]["id"].as_str())
                    {
                        ids.push(id.to_owned());
                    }
                }
            }
            Ok(Read {
                range,
                start: record.started_at,
                end: record.completed_at,
                status: record.status(),
                position: header(&record, "if-none-match"),
                hint: header(&record, "x-ms-max-item-count"),
                ids,
                empty,
            })
        })
        .collect()
}

pub(super) async fn wait_reads(
    tap: &HttpTap,
    reason: &str,
    condition: impl Fn(&[Read]) -> bool,
) -> SpecResult<Vec<Read>> {
    let mut ticks = interval(Duration::from_millis(60));
    timeout(WAIT, async {
        loop {
            ticks.tick().await;
            let requests = reads(tap)?;
            if condition(&requests) {
                return Ok(requests);
            }
        }
    })
    .await
    .map_err(|_| format!("Timed out waiting for {reason}"))?
}

pub(super) async fn idle(tap: &HttpTap, keys: &Keys, after: Instant, count: usize) -> SpecResult {
    wait_reads(
        tap,
        &format!("{count} empty reads per range {:?}", keys.keys()),
        |requests| {
            keys.keys().all(|range| {
                requests
                    .iter()
                    .filter(|r| &r.range == range && r.start >= after && r.empty)
                    .count()
                    >= count
            })
        },
    )
    .await?;
    Ok(())
}

pub(super) fn matched_page<'a>(requests: &'a [Read], batch: &Batch) -> Option<&'a Read> {
    requests.iter().rev().find(|read| {
        read.range == batch.range
            && read.end.is_some_and(|end| end <= batch.entered)
            && read.ids.iter().map(String::as_str).eq(batch.ids())
    })
}

pub(super) fn following<'a>(requests: &'a [Read], page: &Read) -> Option<&'a Read> {
    requests
        .iter()
        .find(|read| read.range == page.range && read.start > page.start)
}

// HttpTap has no response headers. The next request exposes the opaque position
// accepted for this page; compare it with the checkpoint, never parse or order it.
pub(super) async fn wait_for_accepted_orders(
    tap: &HttpTap,
    log: &Deliveries,
    expected: &Wave,
) -> SpecResult<Positions> {
    log.wait_for_orders(expected).await?;
    let batches = log.batches();
    let mut positions = Positions::new();
    for (range, orders) in expected {
        let batch = batches
            .iter()
            .rev()
            .find(|b| {
                &b.range == range
                    && b.succeeded.is_some()
                    && b.items.iter().any(|item| orders.contains(item))
            })
            .ok_or_else(|| format!("No successful callback for {range}"))?;
        let requests = wait_reads(
            tap,
            &format!("read after accepted page on {range}"),
            |requests| {
                matched_page(requests, batch)
                    .and_then(|page| following(requests, page))
                    .is_some()
            },
        )
        .await?;
        let page = matched_page(&requests, batch).unwrap();
        let next = following(&requests, page).unwrap();
        let token = next
            .position
            .clone()
            .ok_or_else(|| format!("No accepted continuation on {range}"))?;
        assert!(
            next.start >= batch.succeeded.unwrap() && Some(&token) != page.position.as_ref(),
            "did not advance from accepted batch on {range}"
        );
        positions.insert(range.clone(), token);
    }
    Ok(positions)
}

pub(super) async fn stored(container: &ExclusiveContainer) -> SpecResult<BTreeMap<String, Leases>> {
    let mut workloads: BTreeMap<String, Leases> = BTreeMap::new();
    for doc in container.query_all::<Value>("SELECT * FROM c").await? {
        let id = doc["recordId"].as_str().ok_or("missing recordId")?;
        if !id.starts_with('.') {
            let key = doc["workloadKey"].as_str().ok_or("missing workloadKey")?;
            workloads
                .entry(key.into())
                .or_default()
                .insert(id.into(), serde_json::from_value(doc["payload"].clone())?);
        }
    }
    Ok(workloads)
}

pub(super) async fn leases(container: &ExclusiveContainer) -> SpecResult<Leases> {
    let mut groups = stored(container).await?;
    if groups.len() > 1 {
        return Err("expected a single workload".into());
    }
    Ok(groups
        .pop_first()
        .map(|(_, records)| records)
        .unwrap_or_default())
}

pub(super) fn positions(leases: &Leases) -> Positions {
    leases
        .iter()
        .filter_map(|(id, lease)| Some((id.clone(), lease.continuation_token.clone()?)))
        .collect()
}

pub(super) async fn initial_positions(
    container: &ExclusiveContainer,
    keys: &Keys,
) -> SpecResult<Positions> {
    let records = wait_leases(
        container,
        &format!("initial continuation on {:?}", keys.keys()),
        |r| {
            keys.keys()
                .all(|id| r.get(id).is_some_and(|l| l.continuation_token.is_some()))
        },
    )
    .await?;
    Ok(positions(&records))
}

pub(super) async fn wait_leases(
    container: &ExclusiveContainer,
    reason: &str,
    condition: impl Fn(&Leases) -> bool,
) -> SpecResult<Leases> {
    let mut ticks = interval(Duration::from_millis(150));
    timeout(WAIT, async {
        loop {
            ticks.tick().await;
            let records = leases(container).await?;
            if condition(&records) {
                return Ok(records);
            }
        }
    })
    .await
    .map_err(|_| format!("Timed out waiting for {reason}"))?
}

pub(super) async fn wait_for_checkpointed_orders(
    container: &ExclusiveContainer,
    tap: &HttpTap,
    log: &Deliveries,
    expected: &Wave,
) -> SpecResult<Positions> {
    let target = wait_for_accepted_orders(tap, log, expected).await?;
    wait_leases(
        container,
        &format!("durable positions on {:?}", target.keys()),
        |records| {
            target.iter().all(|(id, token)| {
                records.get(id).and_then(|r| r.continuation_token.as_ref()) == Some(token)
            })
        },
    )
    .await?;
    Ok(target)
}

pub(super) async fn resumed(tap: &HttpTap, saved: &Positions) -> SpecResult {
    let requests = wait_reads(
        tap,
        &format!("restart feed responses on {:?}", saved.keys()),
        |requests| {
            saved.keys().all(|id| {
                requests
                    .iter()
                    .any(|r| &r.range == id && matches!(r.status, Some(200 | 304)))
            })
        },
    )
    .await?;
    for (id, position) in saved {
        let first = requests.iter().find(|r| &r.range == id).unwrap();
        assert!(
            first.position.as_ref() == Some(position),
            "wrong restart position on {id}"
        );
    }
    Ok(())
}

pub(super) async fn retained_leases(
    container: &ExclusiveContainer,
    saved: &Positions,
) -> SpecResult<BTreeMap<String, Value>> {
    let mut retained = BTreeMap::new();
    for doc in container.query_all::<Value>("SELECT * FROM c").await? {
        let id = doc["recordId"].as_str().ok_or("missing recordId")?;
        if id.starts_with('.') {
            continue;
        }
        assert_eq!(doc["payload"]["owner"], "worker-a");
        assert!(
            doc["payload"]["continuation_token"] == saved[id],
            "checkpoint changed on {id}"
        );
        assert!(retained.insert(id.to_owned(), doc).is_none());
    }
    assert!(retained.keys().eq(saved.keys()));
    Ok(retained)
}

pub(super) async fn resumed_after_expiration(
    tap: &HttpTap,
    saved: &Positions,
    retained: &BTreeMap<String, Value>,
    expiration: Duration,
    worker: &str,
) -> SpecResult {
    resumed(tap, saved).await?;
    let reads = reads(tap)?;
    let writes = lease_writes(tap, "ReplaceItem")?;
    for (range, position) in saved {
        let prior = &retained[range];
        let heartbeat = parse_rfc3339(
            prior["payload"]["last_heartbeat_at"]
                .as_str()
                .ok_or("missing prior heartbeat")?,
        )?;
        let etag = prior["_etag"]
            .as_str()
            .ok_or("missing prior lease version")?;
        let (claim, doc) = writes
            .iter()
            .find(|(_, doc)| doc["recordId"] == *range)
            .ok_or_else(|| format!("missing claim for {range}"))?;
        let claimed = parse_rfc3339(
            doc["payload"]["last_heartbeat_at"]
                .as_str()
                .ok_or("missing claim heartbeat")?,
        )?;
        assert!(
            claimed > heartbeat + expiration,
            "premature steal for {range}"
        );
        assert_eq!(doc["payload"]["owner"], worker);
        assert!(doc["payload"]["continuation_token"] == *position);
        assert!(
            header(claim, "if-match").as_deref() == Some(etag),
            "wrong claim version for {range}"
        );
        assert!(claim.status().is_some_and(|s| (200..300).contains(&s)));
        let first = reads
            .iter()
            .find(|read| &read.range == range)
            .ok_or("missing first read")?;
        assert!(
            claim.completed_at.is_some_and(|end| end <= first.start),
            "read before confirmed claim for {range}"
        );
    }
    Ok(())
}

pub(super) fn lease_writes(tap: &HttpTap, operation: &str) -> SpecResult<Vec<(HttpRecord, Value)>> {
    let mut writes = Vec::new();
    for record in tap.operation(operation) {
        if let Some(body) = record.request_body.as_deref() {
            let doc = json(body)?;
            if doc.get("recordId").is_some() {
                writes.push((record, doc));
            }
        }
    }
    Ok(writes)
}

pub(super) fn confirmed_before_next(
    tap: &HttpTap,
    log: &Deliveries,
    requests: &[Read],
    page: &Read,
) -> SpecResult<Instant> {
    let next = following(requests, page).ok_or("missing next read")?;
    let token = next
        .position
        .as_deref()
        .ok_or("missing continuation on next read")?;
    let success = log
        .batches()
        .iter()
        .find(|b| {
            matched_page(requests, b)
                .is_some_and(|p| p.start == page.start && p.range == page.range)
        })
        .and_then(|b| b.succeeded)
        .ok_or_else(|| format!("no successful callback for page on {}", page.range))?;
    lease_writes(tap, "ReplaceItem")?
        .into_iter()
        .find_map(|(write, doc)| {
            let end = write.completed_at?;
            (doc["recordId"] == page.range
                && doc["payload"]["continuation_token"] == token
                && write.status().is_some_and(|s| (200..300).contains(&s))
                && write.started_at >= success
                && end <= next.start)
                .then_some(end)
        })
        .ok_or_else(|| {
            format!(
                "no matching confirmed checkpoint between callback and next read on {}",
                page.range
            )
            .into()
        })
}
