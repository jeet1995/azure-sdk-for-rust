// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! `SupervisorActor` and `DriverProcessorRuntime` lifecycle coordinator.
//!
//! Exclusively owns `active_leases`, monotonic stale-lease observation timers,
//! acquisition scan scheduling, `K` bounded poller workers, and cooperative
//! full-join shutdown.
//!
//! Implements Spec 0034: Change feed processor.
//!
//! # Layout
//!
//! 1. Supervisor constants, commands, & active lease handle
//! 2. `SupervisorActor` event loop, acquisition scan, `LeaseExit`, & shutdown
//! 3. `DriverProcessorRuntime` lifecycle state machine (`Stopped`/`Starting`/`Running`/`Stopping`)

use crate::{
    change_feed::processor::{
        balancer::{
            compute_balance_decision, BalanceAction, BalancerConfig, BalancerRng,
            LeaseBalanceEntry, LeaseClassification, WorkerKey,
        },
        bootstrap::{
            uncovered_sub_ranges, BootstrapConfig, BootstrapFailure, BootstrapTopologySource,
            BootstrappedWorkload, Bootstrapper,
        },
        config::{
            find_cosmos_error_in_chain, log_store_failure, ChangeFeedProcessorConfig,
            NotificationRingBuffer, ProcessorNotification, ProcessorState, ProcessorStatusSnapshot,
            StatusRegistry,
        },
        lease_actor::{LeaseActor, LeaseActorContext, LeaseCommand, LeaseExit, LeaseExitReason},
        lease_store::{
            CancellationSignal, CancellationSource, ChangeFeedLeaseStore, ConditionalOutcome,
            CreateOutcome, LeaseStoreError,
        },
        poll_queue::{run_poller_worker, PollQueue, PollerContext, ReadyBatch, RegisteredLease},
        records::{
            canonical_lease_id, format_rfc3339_utc, parse_coordination_record, CoordinationRecord,
            LeaseDocument, WorkloadIdentity,
        },
        retry::{execute_lease_store_mutation, execute_lease_store_read, sleep_or_cancel},
        source::ChangeFeedSource,
    },
    clock::Clock,
    error::{CosmosError, CosmosStatus},
    models::ContainerReference,
};
use async_lock::Semaphore;
use azure_core::http::StatusCode;
use futures::{
    channel::{mpsc, oneshot},
    future::{self, BoxFuture, Either, Shared},
    pin_mut, FutureExt, StreamExt,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tracing::instrument::WithSubscriber;
use uuid::Uuid;

// =============================================================================
// 1. Supervisor Constants, Commands, & Active Lease Handle
// =============================================================================

/// Minimum monotonic interval between repeated rate-limited operational
/// warnings/errors (`cfp.duplicate_worker_name_detected`,
/// `cfp.leases_unowned_due_to_max_cap`).
const RATE_LIMIT_LOG_INTERVAL: Duration = Duration::from_secs(60);

struct ActiveLeaseHandle {
    cmd_tx: mpsc::UnboundedSender<LeaseCommand>,
    join_rx: oneshot::Receiver<LeaseExit>,
}

struct StealInfo {
    from_owner: String,
    donor_count: usize,
    self_count_before: usize,
    target_count: usize,
}

enum SupervisorCommand {
    Stop {
        reply: oneshot::Sender<crate::error::Result<()>>,
    },
}

#[derive(Clone)]
struct SupervisorContext {
    workload_identity: WorkloadIdentity,
    workload_key: String,
    instance_id: String,
    config: Arc<ChangeFeedProcessorConfig>,
    container: ContainerReference,
    store: Arc<dyn ChangeFeedLeaseStore>,
    source: Arc<dyn ChangeFeedSource>,
    poll_queue: PollQueue,
    status: StatusRegistry,
    notifications: NotificationRingBuffer,
    stop_signal: CancellationSignal,
    clock: Clock,
}

// =============================================================================
// 2. SupervisorActor Event Loop, Balancing, LeaseExit, & Shutdown
// =============================================================================

struct SupervisorActor {
    ctx: SupervisorContext,
    active_leases: HashMap<String, ActiveLeaseHandle>,
    /// Tracks `(concurrency_token, first_seen)` per non-owned lease on the
    /// local monotonic clock for clock-skew-immune takeover (`U-CLK-02`) and
    /// live duplicate `worker_name` detection.
    observed_tokens: HashMap<String, (String, Instant)>,
    /// Next monotonic scan instant (`None` only after stop cancellation).
    next_scan_at: Option<Instant>,
    /// Deterministic/entropy RNG for scan jitter and randomized balancing picks.
    rng: BalancerRng,
    /// Monotonic rate-limiter for `ERROR cfp.duplicate_worker_name_detected`.
    last_duplicate_warn_at: Option<Instant>,
    /// Monotonic rate-limiter for `WARN cfp.leases_unowned_due_to_max_cap`.
    last_max_cap_warn_at: Option<Instant>,
    /// Channel shared with all spawned `LeaseActor`s for unified exit handling.
    exit_tx: mpsc::UnboundedSender<LeaseExit>,
    exit_rx: mpsc::UnboundedReceiver<LeaseExit>,
    /// Joins for the `K` spawned poller workers awaited during `Stop`.
    poller_joins: Vec<oneshot::Receiver<()>>,
    /// Any `Unknown` acquire error encountered while shutting down.
    pending_stop_errors: Vec<String>,
}

impl SupervisorActor {
    fn new(
        ctx: SupervisorContext,
        poller_joins: Vec<oneshot::Receiver<()>>,
        rng: BalancerRng,
    ) -> Self {
        let initial_scan = ctx.clock.now();
        let (exit_tx, exit_rx) = mpsc::unbounded();
        Self {
            ctx,
            active_leases: HashMap::new(),
            observed_tokens: HashMap::new(),
            next_scan_at: Some(initial_scan),
            rng,
            last_duplicate_warn_at: None,
            last_max_cap_warn_at: None,
            exit_tx,
            exit_rx,
            poller_joins,
            pending_stop_errors: Vec::new(),
        }
    }

    fn next_jittered_scan_at(&mut self, now: Instant) -> Instant {
        now + self
            .rng
            .jitter_scan_interval(self.ctx.config.effective_lease_acquire_interval())
    }

    async fn run(mut self, mut cmd_rx: mpsc::UnboundedReceiver<SupervisorCommand>) {
        loop {
            // Drain any immediately queued exits before running another scan.
            while let Ok(exit) = self.exit_rx.try_recv() {
                self.handle_lease_exit(exit);
            }

            // Check if a Stop command is already pending.
            if let Ok(SupervisorCommand::Stop { reply }) = cmd_rx.try_recv() {
                let result = self.handle_stop().await;
                let _ = reply.send(result);
                return;
            }

            if let Some(scan_at) = self.next_scan_at {
                let now = self.ctx.clock.now();
                if now >= scan_at {
                    self.next_scan_at = None;
                    self.acquire_available().await;
                    continue;
                }
                let wait = scan_at.saturating_duration_since(now);
                let event = {
                    let timer = sleep_or_cancel(&self.ctx.clock, wait, Some(&self.ctx.stop_signal));
                    let next_cmd = cmd_rx.next();
                    let next_exit = self.exit_rx.next();
                    pin_mut!(timer);
                    pin_mut!(next_cmd);
                    pin_mut!(next_exit);

                    match future::select(future::select(next_cmd, next_exit), timer).await {
                        Either::Left((Either::Left((cmd, _)), _)) => {
                            Either::Left(Either::Left(cmd))
                        }
                        Either::Left((Either::Right((exit, _)), _)) => {
                            Either::Left(Either::Right(exit))
                        }
                        Either::Right((fired, _)) => Either::Right(fired),
                    }
                };

                match event {
                    Either::Left(Either::Left(Some(SupervisorCommand::Stop { reply }))) => {
                        let result = self.handle_stop().await;
                        let _ = reply.send(result);
                        return;
                    }
                    Either::Left(Either::Left(None)) => {
                        let _ = self.handle_stop().await;
                        return;
                    }
                    Either::Left(Either::Right(Some(exit))) => {
                        self.handle_lease_exit(exit);
                    }
                    Either::Left(Either::Right(None)) => {}
                    Either::Right(false) => {
                        // stop_signal fired; stop periodic scans and wait for Stop command or channel close.
                        self.next_scan_at = None;
                    }
                    Either::Right(true) => {
                        self.next_scan_at = None;
                        self.acquire_available().await;
                    }
                }
            } else {
                // 100% of listed leases are owned; pause periodic scans until
                // a LeaseExit or Stop arrives (zero wasted list RUs).
                let event = {
                    let next_cmd = cmd_rx.next();
                    let next_exit = self.exit_rx.next();
                    pin_mut!(next_cmd);
                    pin_mut!(next_exit);
                    match future::select(next_cmd, next_exit).await {
                        Either::Left((cmd, _)) => Either::Left(cmd),
                        Either::Right((exit, _)) => Either::Right(exit),
                    }
                };

                match event {
                    Either::Left(Some(SupervisorCommand::Stop { reply })) => {
                        let result = self.handle_stop().await;
                        let _ = reply.send(result);
                        return;
                    }
                    Either::Left(None) => {
                        let _ = self.handle_stop().await;
                        return;
                    }
                    Either::Right(Some(exit)) => {
                        self.handle_lease_exit(exit);
                    }
                    Either::Right(None) => {}
                }
            }
        }
    }

    async fn acquire_available(&mut self) {
        if self.ctx.stop_signal.is_cancelled() {
            self.next_scan_at = None;
            return;
        }

        let listed = match self.list_all_leases().await {
            Ok(leases) => leases,
            Err(err) => {
                if !self.ctx.stop_signal.is_cancelled() {
                    log_store_failure(
                        &self.ctx.config.workload_name,
                        &self.ctx.config.worker_name,
                        Some(self.ctx.container.rid()),
                        None,
                        "acquire_list",
                        &err,
                        false,
                    );
                    self.ctx.notifications.push(ProcessorNotification::Error {
                        lease_token: None,
                        phase: "acquire_list",
                        status: find_cosmos_error_in_chain(&err).map(|ce| ce.status()),
                        is_transient: err.is_transient(),
                        message: err.to_string(),
                    });
                    let now = self.ctx.clock.now();
                    self.next_scan_at = Some(self.next_jittered_scan_at(now));
                }
                return;
            }
        };

        let listed_ids: HashSet<String> = listed.iter().map(|(doc, _)| doc.id.clone()).collect();
        self.observed_tokens
            .retain(|id, _| listed_ids.contains(id) && !self.active_leases.contains_key(id));
        self.ctx.status.set_total_leases_seen(listed.len());

        // Identify interrupted split parents that already have strictly narrower
        // child sub-leases in storage (whether partially or fully tiled).
        let all_ranges: Vec<(String, crate::models::FeedRange)> = listed
            .iter()
            .map(|(doc, _)| (doc.id.clone(), doc.feed_range.clone()))
            .collect();
        let mut strict_subleases_by_parent: HashMap<String, Vec<crate::models::FeedRange>> =
            HashMap::new();
        for (id, range) in &all_ranges {
            let strict_subleases: Vec<_> = all_ranges
                .iter()
                .filter(|(other_id, other_range)| other_id != id && other_range.is_subset_of(range))
                .map(|(_, r)| r.clone())
                .collect();
            if !strict_subleases.is_empty() {
                strict_subleases_by_parent.insert(id.clone(), strict_subleases);
            }
        }

        let total_leases = listed.len();
        let mut earliest_takeover: Option<Instant> = None;
        let mut balance_entries: Vec<LeaseBalanceEntry> = Vec::with_capacity(listed.len());
        let mut lease_lookup: HashMap<String, (LeaseDocument, String)> =
            HashMap::with_capacity(listed.len());
        let mut interrupted_to_cleanup: Vec<(
            LeaseDocument,
            String,
            Vec<crate::models::FeedRange>,
        )> = Vec::new();

        for (lease, concurrency_token) in listed {
            if self.ctx.stop_signal.is_cancelled() {
                break;
            }
            let now = self.ctx.clock.now();

            if self.active_leases.contains_key(&lease.id) {
                self.observed_tokens.remove(&lease.id);
                // Detect live duplicate worker_name if a peer sharing our name
                // just overwrote an actively held lease with a different instance_id.
                if lease.owner.as_deref() == Some(self.ctx.config.worker_name.as_str())
                    && lease.owner_instance_id.as_deref() != Some(self.ctx.instance_id.as_str())
                {
                    self.record_duplicate_worker_name(
                        now,
                        &lease.id,
                        lease.owner_instance_id.as_deref(),
                    );
                }
                if strict_subleases_by_parent.contains_key(&lease.id) {
                    balance_entries.push(LeaseBalanceEntry {
                        lease_id: lease.id.clone(),
                        classification: LeaseClassification::InterruptedSplitParent,
                    });
                } else {
                    balance_entries.push(LeaseBalanceEntry {
                        lease_id: lease.id.clone(),
                        classification: LeaseClassification::Mine,
                    });
                }
                continue;
            }

            let is_available = self.observe_and_check_takeover(&lease, &concurrency_token, now);
            let strict_subleases = strict_subleases_by_parent.get(&lease.id);
            let is_interrupted_parent = strict_subleases.is_some() || lease.splitting;

            if is_interrupted_parent {
                if is_available {
                    interrupted_to_cleanup.push((
                        lease,
                        concurrency_token,
                        strict_subleases.cloned().unwrap_or_default(),
                    ));
                } else {
                    self.update_earliest_takeover(&lease.id, &mut earliest_takeover);
                    if strict_subleases.is_some() {
                        // Already has child sub-leases in storage: exclude from L.
                        balance_entries.push(LeaseBalanceEntry {
                            lease_id: lease.id.clone(),
                            classification: LeaseClassification::InterruptedSplitParent,
                        });
                    } else if let Some(owner) = &lease.owner {
                        // Active `splitting == true` parent with no children yet:
                        // counts in donor's active total for fairness, never stolen.
                        balance_entries.push(LeaseBalanceEntry {
                            lease_id: lease.id.clone(),
                            classification: LeaseClassification::ActiveForeign {
                                worker: WorkerKey::new(
                                    owner.clone(),
                                    lease.owner_instance_id.clone(),
                                ),
                                splitting: true,
                            },
                        });
                    }
                }
                continue;
            }

            if is_available {
                balance_entries.push(LeaseBalanceEntry {
                    lease_id: lease.id.clone(),
                    classification: LeaseClassification::Available,
                });
                lease_lookup.insert(lease.id.clone(), (lease, concurrency_token));
            } else {
                self.update_earliest_takeover(&lease.id, &mut earliest_takeover);
                if let Some(owner) = &lease.owner {
                    balance_entries.push(LeaseBalanceEntry {
                        lease_id: lease.id.clone(),
                        classification: LeaseClassification::ActiveForeign {
                            worker: WorkerKey::new(owner.clone(), lease.owner_instance_id.clone()),
                            splitting: false,
                        },
                    });
                    lease_lookup.insert(lease.id.clone(), (lease, concurrency_token));
                }
            }
        }

        // First finish any unowned or expired interrupted split parents so
        // child leases become visible and Coverage Safety holds at every step.
        for (parent_doc, token, strict_subleases) in interrupted_to_cleanup {
            if self.ctx.stop_signal.is_cancelled() {
                break;
            }
            if let AcquireOutcome::Error { unknown: true } = self
                .try_finish_interrupted_parent(&parent_doc, token, &strict_subleases)
                .await
            {
                if self.ctx.stop_signal.is_cancelled() {
                    self.pending_stop_errors.push(
                        "interrupted split parent cleanup ended with uncertain outcome during stop"
                            .to_owned(),
                    );
                }
            }
        }

        if !self.ctx.stop_signal.is_cancelled() {
            let balancer_cfg = BalancerConfig {
                min_scale_count: self.ctx.config.min_scale_count,
                max_scale_count: self.ctx.config.max_scale_count,
                max_leases_to_acquire_per_cycle: self.ctx.config.max_leases_to_acquire_per_cycle,
            };
            let decision = compute_balance_decision(&balance_entries, balancer_cfg, &mut self.rng);
            self.ctx.status.record_scan_fleet_state(
                decision.observed_active_workers,
                decision.unowned_leases_due_to_max_cap,
            );

            if decision.unowned_leases_due_to_max_cap > 0 {
                let now = self.ctx.clock.now();
                if self.last_max_cap_warn_at.is_none_or(|prev| {
                    now.saturating_duration_since(prev) >= RATE_LIMIT_LOG_INTERVAL
                }) {
                    self.last_max_cap_warn_at = Some(now);
                    tracing::warn!(
                        target: "azure_data_cosmos::change_feed",
                        event = "cfp.leases_unowned_due_to_max_cap",
                        workload_name = %self.ctx.config.workload_name,
                        worker_name = %self.ctx.config.worker_name,
                        instance_id = %self.ctx.instance_id,
                        container_rid = %self.ctx.container.rid(),
                        unowned_count = decision.unowned_leases_due_to_max_cap,
                        max_scale_count = self.ctx.config.max_scale_count.map(|m| m.get()).unwrap_or(0),
                        "available leases left unowned because max_scale_count cap is reached"
                    );
                }
            }

            let leases_to_take = match &decision.action {
                BalanceAction::None => 0,
                BalanceAction::AcquireAvailable(candidate_ids) => candidate_ids.len(),
                BalanceAction::StealActive { .. } => 1,
            };
            if leases_to_take > 0 {
                tracing::info!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.rebalance_cycle",
                    workload_name = %self.ctx.config.workload_name,
                    worker_name = %self.ctx.config.worker_name,
                    container_rid = %self.ctx.container.rid(),
                    total_leases,
                    leases_to_take,
                    "acquisition scan selected leases to acquire"
                );
            }

            let my_count_before = self.active_leases.len();
            match decision.action {
                BalanceAction::None => {}
                BalanceAction::AcquireAvailable(candidate_ids) => {
                    for id in candidate_ids {
                        if self.ctx.stop_signal.is_cancelled() {
                            break;
                        }
                        if let Some((lease, token)) = lease_lookup.remove(&id) {
                            match self.try_acquire_lease(lease, token, None).await {
                                AcquireOutcome::Acquired | AcquireOutcome::Contention => {}
                                AcquireOutcome::Error { unknown } => {
                                    if unknown && self.ctx.stop_signal.is_cancelled() {
                                        self.pending_stop_errors.push(
                                            "in-flight lease acquisition ended with uncertain outcome during stop"
                                                .to_owned(),
                                        );
                                    }
                                    // Partial-failure survival: keep attempting remaining candidates.
                                }
                            }
                        }
                    }
                }
                BalanceAction::StealActive {
                    lease_id,
                    from_owner,
                    donor_count,
                } => {
                    if let Some((lease, token)) = lease_lookup.remove(&lease_id) {
                        let steal_info = StealInfo {
                            from_owner,
                            donor_count,
                            self_count_before: my_count_before,
                            target_count: decision.target_count,
                        };
                        if let AcquireOutcome::Error { unknown: true } =
                            self.try_acquire_lease(lease, token, Some(steal_info)).await
                        {
                            if self.ctx.stop_signal.is_cancelled() {
                                self.pending_stop_errors.push(
                                    "in-flight lease steal ended with uncertain outcome during stop"
                                        .to_owned(),
                                );
                            }
                        }
                    }
                }
            }
        }

        // Reconcile any LeaseExits that raced while we were scanning.
        while let Ok(exit) = self.exit_rx.try_recv() {
            self.handle_lease_exit(exit);
        }

        if self.ctx.stop_signal.is_cancelled() {
            self.next_scan_at = None;
            return;
        }

        // Keep periodic scans running at fixed ±15% jittered lease_acquire_interval
        // so newly joined peers, releases, crashes, and splits are always discovered.
        let now = self.ctx.clock.now();
        let default_next = self.next_jittered_scan_at(now);
        let scheduled = match earliest_takeover {
            Some(takeover_at) if takeover_at > now => default_next.min(takeover_at),
            Some(_) => now + Duration::from_nanos(1),
            None => default_next,
        };
        // Preserve an immediate re-scan requested by a SplitDeleted exit during this scan.
        self.next_scan_at = Some(match self.next_scan_at {
            Some(existing) if existing <= now => existing,
            _ => scheduled,
        });
    }

    fn update_earliest_takeover(&self, lease_id: &str, earliest_takeover: &mut Option<Instant>) {
        if let Some((_, first_seen)) = self.observed_tokens.get(lease_id) {
            let takeover_at =
                *first_seen + self.ctx.config.lease_expiration_interval + Duration::from_nanos(1);
            *earliest_takeover = Some(match *earliest_takeover {
                Some(prev) => prev.min(takeover_at),
                None => takeover_at,
            });
        }
    }

    fn record_duplicate_worker_name(
        &mut self,
        now: Instant,
        lease_id: &str,
        peer_instance_id: Option<&str>,
    ) {
        self.ctx.status.set_duplicate_worker_name_detected(true);
        if self
            .last_duplicate_warn_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < RATE_LIMIT_LOG_INTERVAL)
        {
            return;
        }
        self.last_duplicate_warn_at = Some(now);
        let peer_id = peer_instance_id.unwrap_or("<legacy>");
        tracing::error!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.duplicate_worker_name_detected",
            workload_name = %self.ctx.config.workload_name,
            worker_name = %self.ctx.config.worker_name,
            self_instance_id = %self.ctx.instance_id,
            peer_instance_id = %peer_id,
            container_rid = %self.ctx.container.rid(),
            lease_token = %lease_id,
            "detected another live worker sharing the same worker_name; isolating via owner_instance_id"
        );
        self.ctx
            .notifications
            .push(ProcessorNotification::DuplicateWorkerName {
                peer_instance_id: peer_id.to_owned(),
            });
    }

    fn observe_and_check_takeover(
        &mut self,
        lease: &LeaseDocument,
        concurrency_token: &str,
        now: Instant,
    ) -> bool {
        // Unowned leases (`owner == None`) are eligible immediately (0s takeover).
        if lease.owner.is_none() {
            self.observed_tokens.remove(&lease.id);
            return true;
        }

        let same_worker_diff_instance = lease.owner.as_deref()
            == Some(self.ctx.config.worker_name.as_str())
            && lease.owner_instance_id.as_deref() != Some(self.ctx.instance_id.as_str());

        match self.observed_tokens.get(&lease.id) {
            Some((seen_token, first_seen)) if seen_token == concurrency_token => {
                // Strict `>` monotonic comparison (`U-CLK-02`):
                // exact `lease_expiration_interval` is NOT eligible;
                // `lease_expiration_interval + 1ns` IS eligible.
                now.saturating_duration_since(*first_seen)
                    > self.ctx.config.lease_expiration_interval
            }
            Some(_) => {
                // Concurrency token changed: the owner actively renewed!
                // If it shares our worker_name with a different instance_id,
                // two live workers are misconfigured with the same worker_name.
                if same_worker_diff_instance {
                    self.record_duplicate_worker_name(
                        now,
                        &lease.id,
                        lease.owner_instance_id.as_deref(),
                    );
                }
                self.observed_tokens
                    .insert(lease.id.clone(), (concurrency_token.to_owned(), now));
                false
            }
            None => {
                // First observation resets the local monotonic timer.
                self.observed_tokens
                    .insert(lease.id.clone(), (concurrency_token.to_owned(), now));
                false
            }
        }
    }

    async fn try_finish_interrupted_parent(
        &mut self,
        parent: &LeaseDocument,
        expected_token: String,
        strict_subleases: &[crate::models::FeedRange],
    ) -> AcquireOutcome {
        // Determine missing child sub-ranges. When a previous owner crashed
        // after Stage 2 Pre-Split CAS Fence (`splitting == true`) before creating
        // any children, resolve overlapping online ranges to discover them.
        let uncovered_gaps = if strict_subleases.is_empty() {
            match self
                .ctx
                .source
                .resolve_overlapping_online_ranges(&self.ctx.container, &parent.feed_range, true)
                .await
            {
                Ok(resolved) => {
                    if resolved.len() == 1 && resolved[0] == parent.feed_range {
                        // Split merged back into a single range before any child
                        // was created: clear `splitting` so the lease resumes cleanly.
                        return self
                            .try_clear_split_fence_merged(parent, expected_token)
                            .await;
                    }
                    resolved
                }
                Err(_) => return AcquireOutcome::Error { unknown: false },
            }
        } else {
            uncovered_sub_ranges(&parent.feed_range, strict_subleases)
        };

        // Create any uncovered sub-ranges from the parent's frozen persisted
        // continuation before deleting the parent so Coverage Safety holds at
        // every single step.
        for gap_range in &uncovered_gaps {
            if self.ctx.stop_signal.is_cancelled() {
                return AcquireOutcome::Contention;
            }
            let child_id = canonical_lease_id(gap_range);
            let child_continuation = self
                .ctx
                .source
                .scope_continuation_for_child(parent.continuation_token.as_deref(), gap_range);
            let child_doc = LeaseDocument {
                id: child_id.clone(),
                workload_identity: self.ctx.workload_identity.clone(),
                feed_mode: self.ctx.config.feed_mode,
                feed_range: gap_range.clone(),
                owner: None,
                owner_instance_id: None,
                splitting: false,
                continuation_token: child_continuation,
                last_heartbeat_at: None,
                processed_at: parent.processed_at.clone(),
            };
            let Ok(payload) = CoordinationRecord::Lease(child_doc).to_json_bytes() else {
                return AcquireOutcome::Error { unknown: false };
            };
            let store = Arc::clone(&self.ctx.store);
            let workload_key = self.ctx.workload_key.clone();
            let create_id = child_id.clone();

            let create_res = execute_lease_store_mutation(
                "cleanup_create_gap_child",
                &self.ctx.clock,
                None,
                None,
                move |ctx| {
                    let store = Arc::clone(&store);
                    let workload_key = workload_key.clone();
                    let create_id = create_id.clone();
                    let payload = payload.clone();
                    async move {
                        store
                            .create(&ctx, &workload_key, &create_id, &payload)
                            .await
                    }
                },
            )
            .await;

            match create_res {
                Ok(CreateOutcome::Applied(_)) => {}
                Ok(CreateOutcome::AlreadyExists) => {
                    // Read back and validate the existing child record before
                    // deleting the parent (matching `lease_actor::verify_existing_split_child`).
                    if !self.verify_existing_gap_child(&child_id, gap_range).await {
                        return AcquireOutcome::Error { unknown: false };
                    }
                }
                Err(err) => {
                    log_store_failure(
                        &self.ctx.config.workload_name,
                        &self.ctx.config.worker_name,
                        Some(self.ctx.container.rid()),
                        Some(&child_id),
                        "cleanup_create_gap_child",
                        &err,
                        false,
                    );
                    if !err.is_write_not_applied()
                        && self.verify_existing_gap_child(&child_id, gap_range).await
                    {
                        // Uncertain create actually committed and validated cleanly.
                    } else {
                        return AcquireOutcome::Error {
                            unknown: !err.is_write_not_applied(),
                        };
                    }
                }
            }
        }

        let store = Arc::clone(&self.ctx.store);
        let workload_key = self.ctx.workload_key.clone();
        let lease_id = parent.id.clone();

        let result = execute_lease_store_mutation(
            "cleanup_superseded_parent",
            &self.ctx.clock,
            None,
            None,
            move |ctx| {
                let store = Arc::clone(&store);
                let workload_key = workload_key.clone();
                let lease_id = lease_id.clone();
                let expected_token = expected_token.clone();
                async move {
                    store
                        .delete(&ctx, &workload_key, &lease_id, &expected_token)
                        .await
                }
            },
        )
        .await;

        match result {
            Ok(ConditionalOutcome::Applied(()) | ConditionalOutcome::NotFound) => {
                self.observed_tokens.remove(&parent.id);
                tracing::info!(
                    target: "azure_data_cosmos::change_feed",
                    event = "cfp.split_completed",
                    workload_name = %self.ctx.config.workload_name,
                    worker_name = %self.ctx.config.worker_name,
                    container_rid = %self.ctx.container.rid(),
                    lease_token = %parent.id,
                    "cleaned up interrupted split parent lease"
                );
                AcquireOutcome::Acquired
            }
            Ok(ConditionalOutcome::ConcurrencyMismatch) => AcquireOutcome::Contention,
            Err(err) => {
                log_store_failure(
                    &self.ctx.config.workload_name,
                    &self.ctx.config.worker_name,
                    Some(self.ctx.container.rid()),
                    Some(&parent.id),
                    "cleanup_superseded_parent",
                    &err,
                    false,
                );
                AcquireOutcome::Error {
                    unknown: !err.is_write_not_applied(),
                }
            }
        }
    }

    async fn verify_existing_gap_child(
        &self,
        child_id: &str,
        expected_range: &crate::models::FeedRange,
    ) -> bool {
        let store = Arc::clone(&self.ctx.store);
        let workload_key = self.ctx.workload_key.clone();
        let read_id = child_id.to_owned();

        let read_res = execute_lease_store_read(
            "cleanup_verify_gap_child",
            &self.ctx.clock,
            Some(&self.ctx.stop_signal),
            move |ctx| {
                let store = Arc::clone(&store);
                let workload_key = workload_key.clone();
                let read_id = read_id.clone();
                async move { store.read(&ctx, &workload_key, &read_id).await }
            },
        )
        .await;

        let Ok(Some(record)) = read_res else {
            return false;
        };

        matches!(
            parse_coordination_record(
                &record,
                &self.ctx.workload_identity,
                self.ctx.config.feed_mode,
            ),
            Ok(CoordinationRecord::Lease(existing))
                if existing.id == child_id && &existing.feed_range == expected_range
        )
    }

    async fn try_clear_split_fence_merged(
        &mut self,
        parent: &LeaseDocument,
        expected_token: String,
    ) -> AcquireOutcome {
        let mut cleared = parent.clone();
        cleared.owner = None;
        cleared.owner_instance_id = None;
        cleared.last_heartbeat_at = None;
        cleared.splitting = false;
        let Ok(payload) = CoordinationRecord::Lease(cleared).to_json_bytes() else {
            return AcquireOutcome::Error { unknown: false };
        };
        let store = Arc::clone(&self.ctx.store);
        let workload_key = self.ctx.workload_key.clone();
        let lease_id = parent.id.clone();
        let res = execute_lease_store_mutation(
            "cleanup_clear_split_fence_merged",
            &self.ctx.clock,
            None,
            None,
            move |ctx| {
                let store = Arc::clone(&store);
                let workload_key = workload_key.clone();
                let lease_id = lease_id.clone();
                let expected_token = expected_token.clone();
                let payload = payload.clone();
                async move {
                    store
                        .replace(&ctx, &workload_key, &lease_id, &expected_token, &payload)
                        .await
                }
            },
        )
        .await;
        match res {
            Ok(ConditionalOutcome::Applied(_)) => {
                self.observed_tokens.remove(&parent.id);
                AcquireOutcome::Acquired
            }
            Ok(ConditionalOutcome::ConcurrencyMismatch | ConditionalOutcome::NotFound) => {
                AcquireOutcome::Contention
            }
            Err(err) => AcquireOutcome::Error {
                unknown: !err.is_write_not_applied(),
            },
        }
    }

    async fn try_acquire_lease(
        &mut self,
        mut lease: LeaseDocument,
        expected_token: String,
        steal_info: Option<StealInfo>,
    ) -> AcquireOutcome {
        lease.owner = Some(self.ctx.config.worker_name.clone());
        lease.owner_instance_id = Some(self.ctx.instance_id.clone());
        lease.splitting = false;
        lease.last_heartbeat_at = Some(format_rfc3339_utc(self.ctx.clock.utc_now()));

        let payload = match CoordinationRecord::Lease(lease.clone()).to_json_bytes() {
            Ok(bytes) => bytes,
            Err(_) => return AcquireOutcome::Error { unknown: false },
        };

        let store = Arc::clone(&self.ctx.store);
        let workload_key = self.ctx.workload_key.clone();
        let lease_id = lease.id.clone();
        let clock = self.ctx.clock.clone();
        let attempt_started = Arc::new(Mutex::new(clock.now()));
        let attempt_started_capture = Arc::clone(&attempt_started);

        // Do NOT cancel an already-issued acquire replace mid-flight; let it
        // settle so stop() releases any lease whose replace committed.
        let result = execute_lease_store_mutation(
            "acquire_lease",
            &self.ctx.clock,
            None,
            None,
            move |ctx| {
                let store = Arc::clone(&store);
                let workload_key = workload_key.clone();
                let lease_id = lease_id.clone();
                let payload = payload.clone();
                let expected_token = expected_token.clone();
                let clock = clock.clone();
                let attempt_started_capture = Arc::clone(&attempt_started_capture);
                async move {
                    let started = clock.now();
                    *attempt_started_capture
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = started;
                    store
                        .replace(&ctx, &workload_key, &lease_id, &expected_token, &payload)
                        .await
                }
            },
        )
        .await;

        match result {
            Ok(ConditionalOutcome::Applied(new_token)) => {
                let pre_rpc_anchor = *attempt_started.lock().unwrap_or_else(|e| e.into_inner());
                let acquired_id = lease.id.clone();
                self.observed_tokens.remove(&acquired_id);
                self.spawn_lease_actor(lease, new_token, pre_rpc_anchor, steal_info.is_none());
                if let Some(steal) = steal_info {
                    tracing::info!(
                        target: "azure_data_cosmos::change_feed",
                        event = "cfp.lease_stolen",
                        workload_name = %self.ctx.config.workload_name,
                        worker_name = %self.ctx.config.worker_name,
                        instance_id = %self.ctx.instance_id,
                        container_rid = %self.ctx.container.rid(),
                        lease_token = %acquired_id,
                        donor = %steal.from_owner,
                        donor_count = steal.donor_count,
                        self_count = steal.self_count_before + 1,
                        target = steal.target_count,
                        "stole active change feed lease to balance workload"
                    );
                    self.ctx
                        .notifications
                        .push(ProcessorNotification::LeaseStolen {
                            lease_token: acquired_id,
                            from_owner: steal.from_owner,
                        });
                }
                AcquireOutcome::Acquired
            }
            Ok(ConditionalOutcome::ConcurrencyMismatch | ConditionalOutcome::NotFound) => {
                AcquireOutcome::Contention
            }
            Err(err) => {
                log_store_failure(
                    &self.ctx.config.workload_name,
                    &self.ctx.config.worker_name,
                    Some(self.ctx.container.rid()),
                    Some(&lease.id),
                    "acquire_lease",
                    &err,
                    false,
                );
                self.ctx.notifications.push(ProcessorNotification::Error {
                    lease_token: Some(lease.id),
                    phase: "acquire_lease",
                    status: find_cosmos_error_in_chain(&err).map(|ce| ce.status()),
                    is_transient: err.is_transient(),
                    message: err.to_string(),
                });
                AcquireOutcome::Error {
                    unknown: !err.is_write_not_applied(),
                }
            }
        }
    }

    fn spawn_lease_actor(
        &mut self,
        doc: LeaseDocument,
        concurrency_token: String,
        acquire_started_monotonic: Instant,
        emit_acquired_notification: bool,
    ) {
        let lease_id = doc.id.clone();
        let feed_range = doc.feed_range.clone();
        let continuation = doc.continuation_token.clone();
        let lease_cancel = CancellationSource::new();
        let lease_cancel_signal = lease_cancel.signal();

        self.ctx
            .status
            .register_lease(&lease_id, acquire_started_monotonic);

        let actor_ctx = LeaseActorContext {
            workload_identity: self.ctx.workload_identity.clone(),
            workload_key: self.ctx.workload_key.clone(),
            config: Arc::clone(&self.ctx.config),
            container: self.ctx.container.clone(),
            store: Arc::clone(&self.ctx.store),
            source: Arc::clone(&self.ctx.source),
            poll_queue: self.ctx.poll_queue.clone(),
            status: self.ctx.status.clone(),
            notifications: self.ctx.notifications.clone(),
            stop_signal: self.ctx.stop_signal.clone(),
            clock: self.ctx.clock.clone(),
        };

        let actor = LeaseActor::new(
            actor_ctx,
            doc,
            concurrency_token,
            acquire_started_monotonic,
            lease_cancel,
        );
        let (cmd_tx, cmd_rx) = mpsc::unbounded();
        let (join_tx, join_rx) = oneshot::channel();
        let exit_tx = self.exit_tx.clone();
        let dispatch = tracing::dispatcher::get_default(Clone::clone);

        drop(
            azure_core::async_runtime::get_async_runtime().spawn(Box::pin(
                tracing::Instrument::in_current_span(async move {
                    let exit = actor.run(cmd_rx, exit_tx).await;
                    let _ = join_tx.send(exit);
                })
                .with_subscriber(dispatch),
            )),
        );

        self.active_leases.insert(
            lease_id.clone(),
            ActiveLeaseHandle {
                cmd_tx: cmd_tx.clone(),
                join_rx,
            },
        );

        // Only enqueue into PollQueue if we are not already shutting down;
        // if stopping, handle_stop will still flush/release this actor cleanly.
        if !self.ctx.stop_signal.is_cancelled() {
            self.ctx.poll_queue.register(RegisteredLease {
                lease_id: lease_id.clone(),
                feed_range,
                actor_tx: cmd_tx,
                lease_cancel: lease_cancel_signal,
                continuation,
            });
        }

        tracing::info!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.lease_acquired",
            workload_name = %self.ctx.config.workload_name,
            worker_name = %self.ctx.config.worker_name,
            container_rid = %self.ctx.container.rid(),
            lease_token = %lease_id,
            "acquired change feed lease"
        );
        if emit_acquired_notification {
            self.ctx
                .notifications
                .push(ProcessorNotification::LeaseAcquired {
                    lease_token: lease_id,
                });
        }
    }

    fn handle_lease_exit(&mut self, exit: LeaseExit) {
        self.active_leases.remove(&exit.lease_id);
        self.ctx.poll_queue.remove(&exit.lease_id);
        self.ctx.status.remove_lease(&exit.lease_id);

        if self.ctx.stop_signal.is_cancelled() {
            return;
        }

        match exit.reason {
            LeaseExitReason::SplitDeleted => {
                // Immediately scan to acquire the newly created split children.
                self.next_scan_at = Some(self.ctx.clock.now());
            }
            LeaseExitReason::Lost => {
                // Re-arm periodic scan so lost leases are observed & re-acquired.
                let now = self.ctx.clock.now();
                let rearm = self.next_jittered_scan_at(now);
                self.next_scan_at = Some(match self.next_scan_at {
                    Some(existing) => existing.min(rearm),
                    None => rearm,
                });
            }
            LeaseExitReason::Released => {}
        }
    }

    async fn list_all_leases(&self) -> Result<Vec<(LeaseDocument, String)>, LeaseStoreError> {
        let mut leases = Vec::new();
        let mut continuation: Option<String> = None;

        loop {
            let store = Arc::clone(&self.ctx.store);
            let workload_key = self.ctx.workload_key.clone();
            let page_cont = continuation.clone();

            let page = execute_lease_store_read(
                "acquire_list",
                &self.ctx.clock,
                Some(&self.ctx.stop_signal),
                move |ctx| {
                    let store = Arc::clone(&store);
                    let workload_key = workload_key.clone();
                    let page_cont = page_cont.clone();
                    async move {
                        store
                            .list(&ctx, &workload_key, page_cont.as_deref(), None)
                            .await
                    }
                },
            )
            .await?;

            for record in page.records {
                let token = record.concurrency_token.clone();
                if let Ok(CoordinationRecord::Lease(doc)) = parse_coordination_record(
                    &record,
                    &self.ctx.workload_identity,
                    self.ctx.config.feed_mode,
                ) {
                    leases.push((doc, token));
                }
            }

            match page.continuation {
                Some(next) if !next.is_empty() => continuation = Some(next),
                _ => return Ok(leases),
            }
        }
    }

    async fn handle_stop(&mut self) -> crate::error::Result<()> {
        self.next_scan_at = None;
        self.ctx.poll_queue.close();

        // Await all K poller workers first so no new Ack or RecoverTopology
        // commands are issued after stop admission closes.
        for join in self.poller_joins.drain(..) {
            let _ = join.await;
        }

        // Send Stop concurrently to every active LeaseActor and collect their
        // stop results + full task joins.
        let mut stop_futures = Vec::with_capacity(self.active_leases.len());
        for (lease_id, handle) in self.active_leases.drain() {
            let (reply_tx, reply_rx) = oneshot::channel();
            let sent = handle
                .cmd_tx
                .unbounded_send(LeaseCommand::Stop { reply: reply_tx })
                .is_ok();
            let join_rx = handle.join_rx;
            stop_futures.push(async move {
                let stop_res = if sent {
                    match reply_rx.await {
                        Ok(res) => res,
                        Err(_) => Ok(()),
                    }
                } else {
                    Ok(())
                };
                let _ = join_rx.await;
                (lease_id, stop_res)
            });
        }

        let results = future::join_all(stop_futures).await;
        let mut errors = std::mem::take(&mut self.pending_stop_errors);
        for (lease_id, res) in results {
            if let Err(err) = res {
                errors.push(format!("lease '{lease_id}': {err}"));
            }
        }

        self.ctx.notifications.push(ProcessorNotification::Stopped);
        self.ctx.notifications.close();

        tracing::info!(
            target: "azure_data_cosmos::change_feed",
            event = "cfp.run_stopped",
            workload_name = %self.ctx.config.workload_name,
            worker_name = %self.ctx.config.worker_name,
            container_rid = %self.ctx.container.rid(),
            error_count = errors.len(),
            "change feed processor stopped"
        );

        if errors.is_empty() {
            Ok(())
        } else {
            Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                .with_message(format!(
                    "change feed processor stop completed with errors: {}",
                    errors.join("; ")
                ))
                .build())
        }
    }
}

enum AcquireOutcome {
    Acquired,
    Contention,
    Error { unknown: bool },
}

// =============================================================================
// 3. DriverProcessorRuntime Lifecycle State Machine
// =============================================================================

#[derive(Clone, Debug)]
struct SharedStopError {
    status: CosmosStatus,
    message: String,
}

impl SharedStopError {
    fn from_cosmos_error(err: &CosmosError) -> Self {
        Self {
            status: err.status(),
            message: err.to_string(),
        }
    }

    fn into_cosmos_error(self) -> CosmosError {
        CosmosError::builder()
            .with_status(self.status)
            .with_message(self.message)
            .build()
    }
}

struct RunningHandle {
    stop_source: CancellationSource,
    supervisor_tx: mpsc::UnboundedSender<SupervisorCommand>,
    supervisor_join: Option<oneshot::Receiver<()>>,
    poll_queue: PollQueue,
    batch_rx: Arc<async_lock::Mutex<mpsc::UnboundedReceiver<ReadyBatch>>>,
}

enum RuntimeLifecycle {
    Stopped,
    Starting {
        cancel: CancellationSource,
        done: Shared<BoxFuture<'static, Result<(), SharedStopError>>>,
    },
    Running(RunningHandle),
    Stopping {
        done: Shared<BoxFuture<'static, Result<(), SharedStopError>>>,
    },
}

/// Drop guard that cancels an in-progress `start().await` if its future is
/// dropped before settling (Spec 0034 §3).
struct StartFutureCancelGuard {
    cancel: CancellationSource,
    armed: bool,
}

impl StartFutureCancelGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartFutureCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cancel.cancel();
        }
    }
}

/// Driver-level runtime coordinating bootstrap, lease ownership, bounded
/// polling, batch delivery, non-blocking status snapshots, and notifications.
pub struct DriverProcessorRuntime {
    config: Arc<ChangeFeedProcessorConfig>,
    monitored_container: ContainerReference,
    store: Arc<dyn ChangeFeedLeaseStore>,
    topology: Arc<dyn BootstrapTopologySource>,
    source: Arc<dyn ChangeFeedSource>,
    clock: Clock,
    rng_seed: Option<u64>,
    status: StatusRegistry,
    notifications: NotificationRingBuffer,
    lifecycle: Arc<Mutex<RuntimeLifecycle>>,
}

impl std::fmt::Debug for DriverProcessorRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DriverProcessorRuntime")
            .field("config", &self.config.summary())
            .field("state", &self.status.snapshot().state)
            .finish_non_exhaustive()
    }
}

impl DriverProcessorRuntime {
    /// Constructs a validated driver runtime wired directly to a [`CosmosDriver`](crate::driver::CosmosDriver).
    pub fn for_cosmos_driver(
        config: ChangeFeedProcessorConfig,
        monitored_container: ContainerReference,
        store: Arc<dyn ChangeFeedLeaseStore>,
        driver: Arc<crate::driver::CosmosDriver>,
    ) -> crate::error::Result<Self> {
        let source: Arc<dyn ChangeFeedSource> = Arc::clone(&driver) as _;
        Self::for_cosmos_driver_with_source(config, monitored_container, store, driver, source)
    }

    /// Constructs a validated driver runtime wired to a [`CosmosDriver`](crate::driver::CosmosDriver)
    /// for bootstrap topology discovery and a custom [`ChangeFeedSource`] wrapper
    /// (for example to observe source-read diagnostics in the SDK layer).
    pub fn for_cosmos_driver_with_source(
        config: ChangeFeedProcessorConfig,
        monitored_container: ContainerReference,
        store: Arc<dyn ChangeFeedLeaseStore>,
        driver: Arc<crate::driver::CosmosDriver>,
        source: Arc<dyn ChangeFeedSource>,
    ) -> crate::error::Result<Self> {
        let topology: Arc<dyn BootstrapTopologySource> = driver as _;
        Self::new(
            config,
            monitored_container,
            store,
            topology,
            source,
            Clock::default(),
        )
    }

    /// Constructs a validated driver runtime in [`ProcessorState::Stopped`]
    /// with injectable topology, source, and clock seams.
    pub(crate) fn new(
        config: ChangeFeedProcessorConfig,
        monitored_container: ContainerReference,
        store: Arc<dyn ChangeFeedLeaseStore>,
        topology: Arc<dyn BootstrapTopologySource>,
        source: Arc<dyn ChangeFeedSource>,
        clock: Clock,
    ) -> crate::error::Result<Self> {
        Self::new_inner(
            config,
            monitored_container,
            store,
            topology,
            source,
            clock,
            None,
        )
    }

    /// Constructs a validated driver runtime with an explicit deterministic
    /// RNG seed for reproducible balancing and scan-jitter tests.
    #[cfg(test)]
    pub(crate) fn new_with_seed(
        config: ChangeFeedProcessorConfig,
        monitored_container: ContainerReference,
        store: Arc<dyn ChangeFeedLeaseStore>,
        topology: Arc<dyn BootstrapTopologySource>,
        source: Arc<dyn ChangeFeedSource>,
        clock: Clock,
        rng_seed: u64,
    ) -> crate::error::Result<Self> {
        Self::new_inner(
            config,
            monitored_container,
            store,
            topology,
            source,
            clock,
            Some(rng_seed),
        )
    }

    fn new_inner(
        config: ChangeFeedProcessorConfig,
        monitored_container: ContainerReference,
        store: Arc<dyn ChangeFeedLeaseStore>,
        topology: Arc<dyn BootstrapTopologySource>,
        source: Arc<dyn ChangeFeedSource>,
        clock: Clock,
        rng_seed: Option<u64>,
    ) -> crate::error::Result<Self> {
        config.validate()?;
        let status = StatusRegistry::new(&config, clock.clone());
        let notifications =
            NotificationRingBuffer::new(config.notification_capacity, status.clone());
        Ok(Self {
            config: Arc::new(config),
            monitored_container,
            store,
            topology,
            source,
            clock,
            rng_seed,
            status,
            notifications,
            lifecycle: Arc::new(Mutex::new(RuntimeLifecycle::Stopped)),
        })
    }

    /// Returns `true` when the runtime is currently [`ProcessorState::Running`].
    pub fn is_started(&self) -> bool {
        let guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        matches!(*guard, RuntimeLifecycle::Running(_))
    }

    /// Captures a non-blocking, zero-I/O worker health snapshot.
    pub fn status(&self) -> ProcessorStatusSnapshot {
        self.status.snapshot()
    }

    /// Drains all buffered notifications in FIFO order.
    pub fn drain_notifications(&self) -> Vec<ProcessorNotification> {
        self.notifications.drain()
    }

    /// Awaits the next operational notification from the runtime's bounded
    /// notification ring buffer.
    ///
    /// Returns `None` once the processor has stopped and all buffered
    /// notifications have been drained.
    pub async fn next_notification(&self) -> Option<ProcessorNotification> {
        self.notifications.next().await
    }

    /// Starts the processor by validating the lease store, bootstrapping
    /// workload leases if needed, and launching background polling tasks.
    ///
    /// Calling `start()` while already running is a no-op returning `Ok(())`.
    /// On failure, the runtime settles back to [`ProcessorState::Stopped`]
    /// before returning `Err` so an immediate retry can succeed.
    ///
    /// # Errors
    ///
    /// Returns `500 InternalServerError` if a `start()` or `stop()` transition
    /// is already in progress, `408 RequestTimeout` if cancelled by `stop()`,
    /// or the underlying lease store or service error if bootstrap fails.
    pub async fn start(&self) -> crate::error::Result<()> {
        let (start_cancel, result_rx) = {
            let mut guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                RuntimeLifecycle::Running(_) => return Ok(()),
                RuntimeLifecycle::Starting { .. } | RuntimeLifecycle::Stopping { .. } => {
                    return Err(CosmosError::builder()
                        .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                        .with_message(
                            "cannot start change feed processor while a start or stop transition is in progress",
                        )
                        .build());
                }
                RuntimeLifecycle::Stopped => {}
            }

            let start_cancel = CancellationSource::new();
            let (done_tx, done_rx) = oneshot::channel::<Result<(), SharedStopError>>();
            let (result_tx, result_rx) = oneshot::channel::<crate::error::Result<()>>();

            let done_shared: Shared<BoxFuture<'static, Result<(), SharedStopError>>> =
                async move { done_rx.await.unwrap_or(Ok(())) }
                    .boxed()
                    .shared();

            *guard = RuntimeLifecycle::Starting {
                cancel: start_cancel.clone(),
                done: done_shared,
            };
            self.status.set_state(ProcessorState::Starting);

            // Spawn startup on the async runtime so dropping the caller's
            // `start().await` future cancels cleanly while keeping cleanup tracked.
            let lifecycle = Arc::clone(&self.lifecycle);
            let config = Arc::clone(&self.config);
            let monitored_container = self.monitored_container.clone();
            let store = Arc::clone(&self.store);
            let topology = Arc::clone(&self.topology);
            let source = Arc::clone(&self.source);
            let clock = self.clock.clone();
            let rng_seed = self.rng_seed;
            let status = self.status.clone();
            let notifications = self.notifications.clone();
            let cancel_sig = start_cancel.signal();
            let dispatch = tracing::dispatcher::get_default(Clone::clone);

            drop(
                azure_core::async_runtime::get_async_runtime().spawn(Box::pin(
                    tracing::Instrument::in_current_span(async move {
                        let bootstrapper = Bootstrapper::new(
                            Arc::clone(&store),
                            Arc::clone(&topology),
                            clock.clone(),
                        );
                        let boot_cfg = BootstrapConfig {
                            workload_name: config.workload_name.clone(),
                            worker_name: config.worker_name.clone(),
                            feed_mode: config.feed_mode,
                            container: monitored_container,
                            lease_verification_enabled_on_restart: config
                                .lease_verification_enabled_on_restart,
                        };

                        let boot_res = bootstrapper
                            .bootstrap_with_outcome(&boot_cfg, Some(&cancel_sig))
                            .await;

                        match boot_res {
                            Ok(bootstrapped) if !cancel_sig.is_cancelled() => {
                                let running = spawn_running_runtime(
                                    Arc::clone(&config),
                                    bootstrapped,
                                    store,
                                    source,
                                    status.clone(),
                                    notifications,
                                    clock,
                                    rng_seed,
                                );

                                let mut stop_raced = None;
                                let mut dropped_start_raced = false;
                                {
                                    let mut lc =
                                        lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                                    if matches!(*lc, RuntimeLifecycle::Starting { .. })
                                        && !cancel_sig.is_cancelled()
                                    {
                                        *lc = RuntimeLifecycle::Running(running);
                                        status.set_state(ProcessorState::Running);
                                    } else {
                                        // Either `stop()` transitioned us to `Stopping`, or
                                        // `start().await` was dropped and fired `cancel_sig`
                                        // after bootstrap returned `Ok` — shut down `running`
                                        // before settling back to `Stopped`.
                                        dropped_start_raced =
                                            matches!(*lc, RuntimeLifecycle::Starting { .. });
                                        stop_raced = Some(running);
                                    }
                                }

                                if let Some(running) = stop_raced {
                                    let stop_res = execute_running_shutdown(running).await;
                                    if dropped_start_raced {
                                        let mut lc =
                                            lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                                        if matches!(*lc, RuntimeLifecycle::Starting { .. }) {
                                            *lc = RuntimeLifecycle::Stopped;
                                            status.set_state(ProcessorState::Stopped);
                                        }
                                    }
                                    let _ = done_tx.send(
                                        stop_res
                                            .map_err(|e| SharedStopError::from_cosmos_error(&e)),
                                    );
                                    let _ = result_tx.send(Err(CosmosError::builder()
                                        .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
                                        .with_message(
                                            "change feed processor startup cancelled by stop",
                                        )
                                        .build()));
                                } else {
                                    let _ = done_tx.send(Ok(()));
                                    let _ = result_tx.send(Ok(()));
                                }
                            }
                            Ok(_) => {
                                // Cancelled just after bootstrap returned Ok.
                                {
                                    let mut lc =
                                        lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                                    if matches!(*lc, RuntimeLifecycle::Starting { .. }) {
                                        *lc = RuntimeLifecycle::Stopped;
                                        status.set_state(ProcessorState::Stopped);
                                    }
                                }
                                let _ = done_tx.send(Ok(()));
                                let _ = result_tx.send(Err(CosmosError::builder()
                                    .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
                                    .with_message("change feed processor startup cancelled")
                                    .build()));
                            }
                            Err(BootstrapFailure::CancelledCleanly(err)) => {
                                // Clean cooperative cancellation (`.lock` released or never
                                // acquired): `stop().await` succeeds cleanly (`done_tx: Ok(())`)
                                // while `start().await` receives `Err(408 RequestTimeout)`.
                                {
                                    let mut lc =
                                        lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                                    if matches!(*lc, RuntimeLifecycle::Starting { .. }) {
                                        *lc = RuntimeLifecycle::Stopped;
                                        status.set_state(ProcessorState::Stopped);
                                    }
                                }
                                let _ = done_tx.send(Ok(()));
                                let _ = result_tx.send(Err(err));
                            }
                            Err(BootstrapFailure::Failed(err)) => {
                                let shared_err = SharedStopError::from_cosmos_error(&err);
                                // Settle to `Stopped` BEFORE sending Err to `start().await`.
                                {
                                    let mut lc =
                                        lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                                    if matches!(*lc, RuntimeLifecycle::Starting { .. }) {
                                        *lc = RuntimeLifecycle::Stopped;
                                        status.set_state(ProcessorState::Stopped);
                                    }
                                }
                                let _ = done_tx.send(Err(shared_err));
                                let _ = result_tx.send(Err(err));
                            }
                        }
                    })
                    .with_subscriber(dispatch),
                )),
            );

            (start_cancel, result_rx)
        };

        let mut cancel_guard = StartFutureCancelGuard {
            cancel: start_cancel,
            armed: true,
        };
        let res = result_rx.await.unwrap_or_else(|_| {
            Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                .with_message("change feed processor startup task terminated unexpectedly")
                .build())
        });
        cancel_guard.disarm();
        res
    }

    /// Gracefully stops the processor, sharing one completion future across
    /// concurrent or repeated `stop()` calls.
    ///
    /// # Errors
    ///
    /// Returns an error if dirty Deferred progress could not be flushed or
    /// bootstrap lock cleanup failed during shutdown.
    pub async fn stop(&self) -> crate::error::Result<()> {
        let shared_done = {
            let mut guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            let prev = std::mem::replace(&mut *guard, RuntimeLifecycle::Stopped);
            match prev {
                RuntimeLifecycle::Stopped => return Ok(()),
                RuntimeLifecycle::Stopping { done } => {
                    *guard = RuntimeLifecycle::Stopping { done: done.clone() };
                    done
                }
                RuntimeLifecycle::Starting { cancel, done } => {
                    tracing::info!(
                        target: "azure_data_cosmos::change_feed",
                        event = "cfp.stop_requested",
                        workload_name = %self.config.workload_name,
                        worker_name = %self.config.worker_name,
                        "stop requested during startup; cancelling bootstrap"
                    );
                    cancel.cancel();
                    let lifecycle = Arc::clone(&self.lifecycle);
                    let status = self.status.clone();
                    let notifications = self.notifications.clone();
                    let (stop_tx, stop_rx) = oneshot::channel::<Result<(), SharedStopError>>();
                    let dispatch = tracing::dispatcher::get_default(Clone::clone);

                    drop(
                        azure_core::async_runtime::get_async_runtime().spawn(Box::pin(
                            tracing::Instrument::in_current_span(async move {
                                let res = done.await;
                                {
                                    let mut lc =
                                        lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                                    *lc = RuntimeLifecycle::Stopped;
                                    status.set_state(ProcessorState::Stopped);
                                }
                                notifications.close();
                                let _ = stop_tx.send(res);
                            })
                            .with_subscriber(dispatch),
                        )),
                    );

                    let shared: Shared<BoxFuture<'static, Result<(), SharedStopError>>> =
                        async move { stop_rx.await.unwrap_or(Ok(())) }
                            .boxed()
                            .shared();
                    *guard = RuntimeLifecycle::Stopping {
                        done: shared.clone(),
                    };
                    self.status.set_state(ProcessorState::Stopping);
                    shared
                }
                RuntimeLifecycle::Running(running) => {
                    tracing::info!(
                        target: "azure_data_cosmos::change_feed",
                        event = "cfp.stop_requested",
                        workload_name = %self.config.workload_name,
                        worker_name = %self.config.worker_name,
                        "stop requested; shutting down supervisor, pollers, and lease actors"
                    );
                    let lifecycle = Arc::clone(&self.lifecycle);
                    let status = self.status.clone();
                    let notifications = self.notifications.clone();
                    let (stop_tx, stop_rx) = oneshot::channel::<Result<(), SharedStopError>>();
                    let dispatch = tracing::dispatcher::get_default(Clone::clone);

                    drop(
                        azure_core::async_runtime::get_async_runtime().spawn(Box::pin(
                            tracing::Instrument::in_current_span(async move {
                                let res = execute_running_shutdown(running)
                                    .await
                                    .map_err(|e| SharedStopError::from_cosmos_error(&e));
                                {
                                    let mut lc =
                                        lifecycle.lock().unwrap_or_else(|e| e.into_inner());
                                    *lc = RuntimeLifecycle::Stopped;
                                    status.set_state(ProcessorState::Stopped);
                                }
                                notifications.close();
                                let _ = stop_tx.send(res);
                            })
                            .with_subscriber(dispatch),
                        )),
                    );

                    let shared: Shared<BoxFuture<'static, Result<(), SharedStopError>>> =
                        async move { stop_rx.await.unwrap_or(Ok(())) }
                            .boxed()
                            .shared();
                    *guard = RuntimeLifecycle::Stopping {
                        done: shared.clone(),
                    };
                    self.status.set_state(ProcessorState::Stopping);
                    shared
                }
            }
        };

        shared_done
            .await
            .map_err(SharedStopError::into_cosmos_error)
    }

    /// Receives the next buffered [`ReadyBatch`] from the driver's `K` pollers.
    ///
    /// Returns `None` once the processor stops or is not running.
    pub async fn next_batch(&self) -> Option<ReadyBatch> {
        let batch_rx = {
            let guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                RuntimeLifecycle::Running(handle) => Arc::clone(&handle.batch_rx),
                _ => return None,
            }
        };
        let mut rx = batch_rx.lock().await;
        let mut batch = rx.next().await?;
        batch.mark_picked_up_by_host();
        Some(batch)
    }
    /// Requests best-effort non-blocking cancellation of startup or active
    /// polling without performing blocking I/O or panicking.
    pub fn request_cancel(&self) {
        if let Ok(guard) = self.lifecycle.lock() {
            match &*guard {
                RuntimeLifecycle::Starting { cancel, .. } => cancel.cancel(),
                RuntimeLifecycle::Running(handle) => {
                    handle.stop_source.cancel();
                    handle.poll_queue.close();
                }
                RuntimeLifecycle::Stopped | RuntimeLifecycle::Stopping { .. } => {}
            }
        }
        self.notifications.close();
    }
}

impl Drop for DriverProcessorRuntime {
    fn drop(&mut self) {
        self.request_cancel();
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_running_runtime(
    config: Arc<ChangeFeedProcessorConfig>,
    bootstrapped: BootstrappedWorkload,
    store: Arc<dyn ChangeFeedLeaseStore>,
    source: Arc<dyn ChangeFeedSource>,
    status: StatusRegistry,
    notifications: NotificationRingBuffer,
    clock: Clock,
    rng_seed: Option<u64>,
) -> RunningHandle {
    notifications.reopen();
    let container = bootstrapped.container;
    let workload_identity = bootstrapped.workload_identity;
    let workload_key = bootstrapped.workload_key;
    let instance_id = Uuid::new_v4().to_string();
    let rng = match rng_seed {
        Some(seed) => BalancerRng::from_seed(seed),
        None => BalancerRng::from_entropy(),
    };
    status.set_container_rid(Some(container.rid().to_owned()));

    tracing::info!(
        target: "azure_data_cosmos::change_feed",
        event = "cfp.run_started",
        workload_name = %config.workload_name,
        worker_name = %config.worker_name,
        instance_id = %instance_id,
        container_rid = %container.rid(),
        feed_mode = %config.feed_mode.as_str(),
        lease_store_kind = %config.lease_store_kind.as_str(),
        lease_renew_interval_ms = config.lease_renew_interval.as_millis() as u64,
        lease_expiration_interval_ms = config.lease_expiration_interval.as_millis() as u64,
        lease_acquire_interval_ms = config.effective_lease_acquire_interval().as_millis() as u64,
        feed_poll_delay_ms = config.feed_poll_delay.as_millis() as u64,
        poller_count = config.poller_count,
        "change feed processor started"
    );

    let stop_source = CancellationSource::new();
    let stop_signal = stop_source.signal();
    let poll_queue = PollQueue::new(clock.clone());
    let batch_slots = Arc::new(Semaphore::new(config.poller_count));
    let (batch_tx, batch_rx) = mpsc::unbounded();

    // Spawn K bounded reserve-before-poll driver pollers.
    let poller_ctx = PollerContext {
        config: Arc::clone(&config),
        container: container.clone(),
        source: Arc::clone(&source),
        poll_queue: poll_queue.clone(),
        batch_slots,
        batch_tx,
        stop_signal: stop_signal.clone(),
        status: status.clone(),
        notifications: notifications.clone(),
        clock: clock.clone(),
    };

    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let mut poller_joins = Vec::with_capacity(config.poller_count);
    for _ in 0..config.poller_count {
        let ctx = poller_ctx.clone();
        let (tx, rx) = oneshot::channel();
        let poller_dispatch = dispatch.clone();
        drop(
            azure_core::async_runtime::get_async_runtime().spawn(Box::pin(
                tracing::Instrument::in_current_span(async move {
                    run_poller_worker(ctx).await;
                    let _ = tx.send(());
                })
                .with_subscriber(poller_dispatch),
            )),
        );
        poller_joins.push(rx);
    }

    // Spawn SupervisorActor.
    let supervisor_ctx = SupervisorContext {
        workload_identity,
        workload_key,
        instance_id,
        config,
        container,
        store,
        source,
        poll_queue: poll_queue.clone(),
        status,
        notifications,
        stop_signal,
        clock,
    };
    let supervisor = SupervisorActor::new(supervisor_ctx, poller_joins, rng);
    let (supervisor_tx, supervisor_rx) = mpsc::unbounded();
    let (supervisor_join_tx, supervisor_join_rx) = oneshot::channel();

    drop(
        azure_core::async_runtime::get_async_runtime().spawn(Box::pin(
            tracing::Instrument::in_current_span(async move {
                supervisor.run(supervisor_rx).await;
                let _ = supervisor_join_tx.send(());
            })
            .with_subscriber(dispatch),
        )),
    );

    RunningHandle {
        stop_source,
        supervisor_tx,
        supervisor_join: Some(supervisor_join_rx),
        poll_queue,
        batch_rx: Arc::new(async_lock::Mutex::new(batch_rx)),
    }
}

async fn execute_running_shutdown(mut running: RunningHandle) -> crate::error::Result<()> {
    // 1. Close admission immediately & cancel K pollers.
    running.stop_source.cancel();
    running.poll_queue.close();

    // 2. Ask SupervisorActor to join pollers and concurrently Flush+Release all leases.
    let (reply_tx, reply_rx) = oneshot::channel();
    let sent = running
        .supervisor_tx
        .unbounded_send(SupervisorCommand::Stop { reply: reply_tx })
        .is_ok();

    // Drain any untouched buffered batches without Ack so they release permits
    // and decrement `buffered_batches` cleanly.
    {
        let mut rx = running.batch_rx.lock().await;
        while let Ok(batch) = rx.try_recv() {
            drop(batch);
        }
    }

    let stop_result = if sent {
        reply_rx.await.unwrap_or(Ok(()))
    } else {
        Ok(())
    };

    if let Some(join) = running.supervisor_join.take() {
        let _ = join.await;
    }

    // Drain any final batches queued right before pollers exited.
    {
        let mut rx = running.batch_rx.lock().await;
        while let Ok(batch) = rx.try_recv() {
            drop(batch);
        }
    }

    stop_result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        change_feed::processor::{
            bootstrap::BootstrapTopologySource,
            lease_store::{CreateOutcome, LeaseStoreContext, LeaseStoreListPage, LeaseStoreRecord},
            records::{ChangeFeedProcessorMode, InfoRecord, WorkloadIdentity, INFO_RECORD_ID},
            source::ChangeFeedPage,
        },
        diagnostics::DiagnosticsContext,
        models::{
            partition_key_range::PartitionKeyRange, AccountReference, ContainerProperties,
            EffectivePartitionKey, FeedRange, PartitionKeyDefinition, SystemProperties,
        },
    };
    use async_trait::async_trait;
    use std::{
        io,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    fn test_container() -> ContainerReference {
        let account =
            AccountReference::with_account_key("https://localhost:8081".parse().unwrap(), "key");
        let props = ContainerProperties {
            id: "items".into(),
            partition_key: PartitionKeyDefinition::from("/id"),
            vector_embedding_policy: None,
            system_properties: SystemProperties::default(),
        };
        ContainerReference::new(account, "db", "db-rid", "items", "coll-rid", &props)
    }

    fn test_identity() -> WorkloadIdentity {
        WorkloadIdentity {
            workload_name: "orders".to_owned(),
            account_id: "acc1".to_owned(),
            feed_database_rid: "db-rid".to_owned(),
            feed_container_rid: "coll-rid".to_owned(),
        }
    }

    fn range(min: &str, max: &str) -> FeedRange {
        FeedRange::new(
            EffectivePartitionKey::try_from(min).unwrap(),
            EffectivePartitionKey::try_from(max).unwrap(),
        )
        .unwrap()
    }

    type RecordMap = HashMap<(String, String), (Vec<u8>, String)>;

    struct InMemStore {
        records: Mutex<RecordMap>,
        next_etag: AtomicUsize,
        fail_validate: AtomicBool,
        validate_gate: Arc<async_lock::RwLock<()>>,
        list_gate: Arc<async_lock::RwLock<()>>,
        list_entered: AtomicBool,
        fail_replace_id: Mutex<Option<String>>,
        fail_delete_id: Mutex<Option<String>>,
    }

    impl InMemStore {
        fn new() -> Self {
            Self {
                records: Mutex::new(HashMap::new()),
                next_etag: AtomicUsize::new(1),
                fail_validate: AtomicBool::new(false),
                validate_gate: Arc::new(async_lock::RwLock::new(())),
                list_gate: Arc::new(async_lock::RwLock::new(())),
                list_entered: AtomicBool::new(false),
                fail_replace_id: Mutex::new(None),
                fail_delete_id: Mutex::new(None),
            }
        }

        fn put(&self, workload_key: &str, record_id: &str, rec: &CoordinationRecord) -> String {
            let etag = format!("etag-{}", self.next_etag.fetch_add(1, Ordering::SeqCst));
            let payload = rec.to_json_bytes().unwrap();
            self.records.lock().unwrap().insert(
                (workload_key.to_owned(), record_id.to_owned()),
                (payload, etag.clone()),
            );
            etag
        }

        fn bump_etag(&self, workload_key: &str, record_id: &str) -> String {
            let etag = format!("etag-{}", self.next_etag.fetch_add(1, Ordering::SeqCst));
            let mut guard = self.records.lock().unwrap();
            if let Some((_, stored)) =
                guard.get_mut(&(workload_key.to_owned(), record_id.to_owned()))
            {
                *stored = etag.clone();
            }
            etag
        }

        fn read_lease(&self, workload_key: &str, id: &str) -> Option<LeaseDocument> {
            let guard = self.records.lock().unwrap();
            let (payload, etag) = guard.get(&(workload_key.to_owned(), id.to_owned()))?;
            let record = LeaseStoreRecord {
                id: id.to_owned(),
                payload: payload.clone(),
                concurrency_token: etag.clone(),
            };
            match parse_coordination_record(
                &record,
                &test_identity(),
                ChangeFeedProcessorMode::LatestVersion,
            )
            .ok()?
            {
                CoordinationRecord::Lease(doc) => Some(doc),
                _ => None,
            }
        }
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for InMemStore {
        async fn validate(&self, _ctx: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
            let _gate = self.validate_gate.read().await;
            if self.fail_validate.load(Ordering::SeqCst) {
                return Err(LeaseStoreError::permanent(io::Error::other(
                    "scripted validate failure",
                ))
                .with_write_not_applied());
            }
            Ok(())
        }

        async fn read(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            record_id: &str,
        ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
            let guard = self.records.lock().unwrap();
            Ok(guard
                .get(&(workload_key.to_owned(), record_id.to_owned()))
                .map(|(payload, etag)| LeaseStoreRecord {
                    id: record_id.to_owned(),
                    payload: payload.clone(),
                    concurrency_token: etag.clone(),
                }))
        }

        async fn list(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            _continuation: Option<&str>,
            _limit: Option<u32>,
        ) -> Result<LeaseStoreListPage, LeaseStoreError> {
            self.list_entered.store(true, Ordering::SeqCst);
            let _gate = self.list_gate.read().await;
            let guard = self.records.lock().unwrap();
            let mut records: Vec<_> = guard
                .iter()
                .filter(|((wk, _), _)| wk == workload_key)
                .map(|((_, id), (payload, etag))| LeaseStoreRecord {
                    id: id.clone(),
                    payload: payload.clone(),
                    concurrency_token: etag.clone(),
                })
                .collect();
            records.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(LeaseStoreListPage {
                records,
                continuation: None,
            })
        }

        async fn create(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            record_id: &str,
            payload: &[u8],
        ) -> Result<CreateOutcome, LeaseStoreError> {
            let mut guard = self.records.lock().unwrap();
            let key = (workload_key.to_owned(), record_id.to_owned());
            if guard.contains_key(&key) {
                return Ok(CreateOutcome::AlreadyExists);
            }
            let etag = format!("etag-{}", self.next_etag.fetch_add(1, Ordering::SeqCst));
            guard.insert(key, (payload.to_vec(), etag.clone()));
            Ok(CreateOutcome::Applied(etag))
        }

        async fn replace(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            record_id: &str,
            expected_concurrency_token: &str,
            payload: &[u8],
        ) -> Result<ConditionalOutcome<String>, LeaseStoreError> {
            if self.fail_replace_id.lock().unwrap().as_deref() == Some(record_id) {
                return Err(LeaseStoreError::permanent(io::Error::other(
                    "scripted replace failure",
                ))
                .with_write_not_applied());
            }
            let mut guard = self.records.lock().unwrap();
            let key = (workload_key.to_owned(), record_id.to_owned());
            let Some((stored_payload, stored_etag)) = guard.get_mut(&key) else {
                return Ok(ConditionalOutcome::NotFound);
            };
            if stored_etag != expected_concurrency_token {
                return Ok(ConditionalOutcome::ConcurrencyMismatch);
            }
            let new_etag = format!("etag-{}", self.next_etag.fetch_add(1, Ordering::SeqCst));
            *stored_payload = payload.to_vec();
            *stored_etag = new_etag.clone();
            Ok(ConditionalOutcome::Applied(new_etag))
        }

        async fn delete(
            &self,
            _ctx: &LeaseStoreContext,
            workload_key: &str,
            record_id: &str,
            expected_concurrency_token: &str,
        ) -> Result<ConditionalOutcome<()>, LeaseStoreError> {
            if self.fail_delete_id.lock().unwrap().as_deref() == Some(record_id) {
                return Err(LeaseStoreError::permanent(io::Error::other(
                    "scripted delete failure",
                ))
                .with_write_not_applied());
            }
            let mut guard = self.records.lock().unwrap();
            let key = (workload_key.to_owned(), record_id.to_owned());
            let Some((_, stored_etag)) = guard.get(&key) else {
                return Ok(ConditionalOutcome::NotFound);
            };
            if stored_etag != expected_concurrency_token {
                return Ok(ConditionalOutcome::ConcurrencyMismatch);
            }
            guard.remove(&key);
            Ok(ConditionalOutcome::Applied(()))
        }
    }

    struct StaticTopology {
        ranges: Vec<FeedRange>,
    }

    #[async_trait]
    impl BootstrapTopologySource for StaticTopology {
        async fn refresh_container(
            &self,
            container: &ContainerReference,
        ) -> crate::error::Result<ContainerReference> {
            Ok(container.clone())
        }

        async fn resolve_account_id(&self) -> crate::error::Result<String> {
            Ok("acc1".to_owned())
        }

        async fn resolve_partition_key_ranges(
            &self,
            _container: &ContainerReference,
            _force_refresh: bool,
        ) -> crate::error::Result<Vec<PartitionKeyRange>> {
            Ok(self
                .ranges
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    PartitionKeyRange::new(
                        i.to_string(),
                        r.min_inclusive().clone(),
                        r.max_exclusive().clone(),
                    )
                })
                .collect())
        }
    }

    struct EmptySource;

    #[async_trait]
    impl ChangeFeedSource for EmptySource {
        async fn poll_range(
            &self,
            _container: &ContainerReference,
            _feed_range: &FeedRange,
            _mode: ChangeFeedProcessorMode,
            _start_from: &crate::models::ChangeFeedStartFrom,
            continuation: Option<&str>,
            _max_item_count: crate::models::MaxItemCountHint,
        ) -> crate::error::Result<ChangeFeedPage> {
            Ok(ChangeFeedPage {
                status: StatusCode::NotModified,
                items: Vec::new(),
                continuation_token: continuation.map(str::to_owned),
                diagnostics: Arc::new(DiagnosticsContext::for_testing(
                    crate::models::ActivityId::new_uuid(),
                )),
                session_token: None,
            })
        }

        async fn resolve_overlapping_online_ranges(
            &self,
            _container: &ContainerReference,
            feed_range: &FeedRange,
            _force_refresh: bool,
        ) -> crate::error::Result<Vec<FeedRange>> {
            Ok(vec![feed_range.clone()])
        }
    }

    /// U-CLK-02: Foreign-owned lease with unchanged concurrency_token is NOT
    /// eligible at exact `lease_expiration_interval`, IS eligible at `+ 1ns`,
    /// and a concurrency_token change resets the monotonic observation timer.
    #[tokio::test]
    async fn u_clk_02_stale_lease_takeover_exact_boundary_and_token_reset() {
        let clock = Clock::new_test();
        let mut cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-b",
            ChangeFeedProcessorMode::LatestVersion,
        );
        cfg.lease_renew_interval = Duration::from_secs(10);
        cfg.lease_expiration_interval = Duration::from_secs(90);

        let container = test_container();
        let identity = test_identity();
        let wk = identity.workload_key();
        let store = Arc::new(InMemStore::new());
        store.put(
            &wk,
            INFO_RECORD_ID,
            &CoordinationRecord::Info(InfoRecord {
                id: INFO_RECORD_ID.to_owned(),
                workload_identity: identity.clone(),
                feed_mode: ChangeFeedProcessorMode::LatestVersion,
            }),
        );
        store.put(
            &wk,
            "-FF",
            &CoordinationRecord::Lease(LeaseDocument {
                id: "-FF".to_owned(),
                workload_identity: identity,
                feed_mode: ChangeFeedProcessorMode::LatestVersion,
                feed_range: range("", "FF"),
                owner: Some("worker-a".to_owned()),
                owner_instance_id: None,
                splitting: false,
                continuation_token: None,
                last_heartbeat_at: Some(format_rfc3339_utc(clock.utc_now())),
                processed_at: None,
            }),
        );

        let runtime = DriverProcessorRuntime::new(
            cfg,
            container,
            store.clone(),
            Arc::new(StaticTopology {
                ranges: vec![range("", "FF")],
            }),
            Arc::new(EmptySource),
            clock.clone(),
        )
        .unwrap();

        runtime.start().await.expect("start succeeds");
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(runtime.status().owned_lease_count, 0);

        // Advance 50s -> peer renews (concurrency_token changes) -> timer MUST reset!
        clock.advance(Duration::from_secs(50));
        store.bump_etag(&wk, "-FF");
        for _ in 0..30 {
            tokio::task::yield_now().await;
        }
        assert_eq!(runtime.status().owned_lease_count, 0);

        // Advance 45s (t=95s, only 45s since token change at t=50s): still owned by worker-a!
        clock.advance(Duration::from_secs(45));
        for _ in 0..30 {
            tokio::task::yield_now().await;
        }
        assert_eq!(runtime.status().owned_lease_count, 0);

        // Advance 45s to exact boundary (t=140s = 50s + 90s): NOT eligible yet!
        clock.advance(Duration::from_secs(45));
        for _ in 0..30 {
            tokio::task::yield_now().await;
        }
        assert_eq!(runtime.status().owned_lease_count, 0);
        assert_eq!(
            store.read_lease(&wk, "-FF").unwrap().owner.as_deref(),
            Some("worker-a")
        );

        // Advance +1ns (t=140s + 1ns > 90s unchanged): immediately eligible and taken over!
        clock.advance(Duration::from_nanos(1));
        for _ in 0..50 {
            if runtime.status().owned_lease_count == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(runtime.status().owned_lease_count, 1);
        assert_eq!(
            store.read_lease(&wk, "-FF").unwrap().owner.as_deref(),
            Some("worker-b")
        );

        runtime.stop().await.expect("clean stop");
        assert_eq!(store.read_lease(&wk, "-FF").unwrap().owner, None);
    }

    /// U-ERR-05: Overlapping start() while Starting returns 500 InternalServerError;
    /// failed start() settles to Stopped BEFORE returning Err so immediate retry succeeds;
    /// repeated start() while Running is a no-op; concurrent stop() shares one outcome.
    #[tokio::test]
    async fn u_err_05_lifecycle_overlap_failed_start_retry_and_concurrent_stop() {
        let clock = Clock::new_test();
        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let store = Arc::new(InMemStore::new());
        let runtime = Arc::new(
            DriverProcessorRuntime::new(
                cfg,
                test_container(),
                store.clone(),
                Arc::new(StaticTopology {
                    ranges: vec![range("", "FF")],
                }),
                Arc::new(EmptySource),
                clock,
            )
            .unwrap(),
        );

        // Block validate() so start #1 stays in Starting, then overlap start #2 -> 500.
        let gate_guard = store.validate_gate.write().await;
        store.fail_validate.store(true, Ordering::SeqCst);

        let rt1 = Arc::clone(&runtime);
        let start1 = tokio::spawn(async move { rt1.start().await });
        for _ in 0..50 {
            if runtime.status().state == ProcessorState::Starting {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(runtime.status().state, ProcessorState::Starting);

        let overlap_err = runtime
            .start()
            .await
            .expect_err("overlapping start must return 500");
        assert_eq!(
            overlap_err.status().status_code(),
            StatusCode::InternalServerError
        );

        // Let start #1 fail validate -> must settle back to Stopped BEFORE returning Err!
        drop(gate_guard);
        assert!(start1.await.unwrap().is_err());
        assert_eq!(runtime.status().state, ProcessorState::Stopped);

        // Immediate retry after clearing fault succeeds without racing into "already starting"!
        store.fail_validate.store(false, Ordering::SeqCst);
        runtime
            .start()
            .await
            .expect("immediate retry after failed start must succeed");
        assert!(runtime.is_started());
        assert_eq!(runtime.status().state, ProcessorState::Running);

        // Repeated start() while Running is a no-op.
        runtime.start().await.expect("repeated start is no-op");

        // Concurrent stop() calls share one completion future cleanly.
        let (r1, r2) = future::join(runtime.stop(), runtime.stop()).await;
        r1.expect("stop #1 ok");
        r2.expect("stop #2 ok");
        assert_eq!(runtime.status().state, ProcessorState::Stopped);
        assert!(!runtime.is_started());

        // Repeated stop() when Stopped is a no-op.
        runtime.stop().await.expect("stop when stopped is no-op");
    }

    /// E-REC-06: Partial failure during multi-lease acquisition keeps earlier
    /// acquired leases running and acquires remaining leases once fault clears.
    #[tokio::test]
    async fn partial_acquisition_failure_keeps_acquired_leases_and_retries_remaining() {
        let clock = Clock::new_test();
        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let store = Arc::new(InMemStore::new());
        *store.fail_replace_id.lock().unwrap() = Some("80-FF".to_owned());

        let runtime = DriverProcessorRuntime::new(
            cfg,
            test_container(),
            store.clone(),
            Arc::new(StaticTopology {
                ranges: vec![range("", "80"), range("80", "FF")],
            }),
            Arc::new(EmptySource),
            clock.clone(),
        )
        .unwrap();

        runtime.start().await.expect("start succeeds");
        for _ in 0..50 {
            if runtime.status().owned_lease_count == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(runtime.status().owned_lease_count, 1);
        assert_eq!(runtime.status().total_leases_seen, 2);

        // Clear fault and advance past max jittered lease_acquire_interval (11.5s) -> remaining lease is acquired!
        *store.fail_replace_id.lock().unwrap() = None;
        clock.advance(Duration::from_secs(12));
        for _ in 0..80 {
            if runtime.status().owned_lease_count == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(runtime.status().owned_lease_count, 2);

        runtime.stop().await.expect("clean stop");
    }

    /// Dropping a `start().await` future mid-bootstrap requests cancellation
    /// while keeping cleanup tracked until the lifecycle settles back to `Stopped`.
    #[tokio::test]
    async fn dropping_start_future_cancels_bootstrap_and_settles_stopped() {
        let clock = Clock::new_test();
        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let store = Arc::new(InMemStore::new());
        let gate_guard = store.validate_gate.write().await;

        let runtime = DriverProcessorRuntime::new(
            cfg,
            test_container(),
            store.clone(),
            Arc::new(StaticTopology {
                ranges: vec![range("", "FF")],
            }),
            Arc::new(EmptySource),
            clock,
        )
        .unwrap();

        {
            let start_fut = runtime.start();
            pin_mut!(start_fut);
            // Poll once to enter Starting, then drop the start() future.
            let tick = tokio::task::yield_now();
            pin_mut!(tick);
            let _ = future::select(start_fut, tick).await;
            assert_eq!(runtime.status().state, ProcessorState::Starting);
        }

        // Release validate gate so background startup sees cancellation and settles to Stopped.
        drop(gate_guard);
        for _ in 0..80 {
            if runtime.status().state == ProcessorState::Stopped {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(runtime.status().state, ProcessorState::Stopped);

        // Subsequent start() succeeds cleanly; Drop while Running never panics.
        runtime
            .start()
            .await
            .expect("start after dropped start succeeds");
        assert!(runtime.is_started());
        drop(runtime);
    }

    /// Invoking `stop()` mid-bootstrap cancels startup cleanly: `.lock` is
    /// deleted, `stop().await` returns `Ok(())`, `start().await` returns
    /// `Err(408 RequestTimeout)`, and a real `.lock` cleanup failure still
    /// propagates to `stop().await`.
    #[tokio::test]
    async fn stop_during_starting_returns_ok_on_clean_cancel_and_propagates_cleanup_error() {
        use crate::change_feed::processor::records::LOCK_RECORD_ID;

        // 1. Clean cancel while holding `.lock` in Step 4c `list()`.
        let clock = Clock::new_test();
        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let store = Arc::new(InMemStore::new());
        let list_guard = store.list_gate.write().await;

        let runtime = Arc::new(
            DriverProcessorRuntime::new(
                cfg.clone(),
                test_container(),
                store.clone(),
                Arc::new(StaticTopology {
                    ranges: vec![range("", "FF")],
                }),
                Arc::new(EmptySource),
                clock.clone(),
            )
            .unwrap(),
        );

        let rt_start = Arc::clone(&runtime);
        let start_handle = tokio::spawn(async move { rt_start.start().await });
        for _ in 0..80 {
            if store.list_entered.load(Ordering::SeqCst) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(store.list_entered.load(Ordering::SeqCst));
        assert_eq!(runtime.status().state, ProcessorState::Starting);

        let workload_key = test_identity().workload_key();
        assert!(
            store
                .records
                .lock()
                .unwrap()
                .contains_key(&(workload_key.clone(), LOCK_RECORD_ID.to_owned())),
            "bootstrap must hold .lock before Step 4c list"
        );

        // Call stop() mid-bootstrap and release the list gate.
        let rt_stop = Arc::clone(&runtime);
        let stop_handle = tokio::spawn(async move { rt_stop.stop().await });
        for _ in 0..30 {
            if runtime.status().state == ProcessorState::Stopping {
                break;
            }
            tokio::task::yield_now().await;
        }
        drop(list_guard);

        let stop_res = stop_handle.await.unwrap();
        assert!(
            stop_res.is_ok(),
            "clean cancel during Starting must return Ok(()) from stop(), got {stop_res:?}"
        );
        let start_err = start_handle
            .await
            .unwrap()
            .expect_err("cancelled start() must return Err(408)");
        assert_eq!(start_err.status().status_code(), StatusCode::RequestTimeout);
        assert_eq!(runtime.status().state, ProcessorState::Stopped);
        assert!(
            !store
                .records
                .lock()
                .unwrap()
                .contains_key(&(workload_key.clone(), LOCK_RECORD_ID.to_owned())),
            "bootstrap .lock must be cleanly released on stop()"
        );

        // 2. Real `.lock` cleanup failure during mid-bootstrap stop() MUST propagate Err.
        store.list_entered.store(false, Ordering::SeqCst);
        *store.fail_delete_id.lock().unwrap() = Some(LOCK_RECORD_ID.to_owned());
        let list_guard = store.list_gate.write().await;

        let rt_start2 = Arc::clone(&runtime);
        let start_handle2 = tokio::spawn(async move { rt_start2.start().await });
        for _ in 0..80 {
            if store.list_entered.load(Ordering::SeqCst) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(store.list_entered.load(Ordering::SeqCst));

        let rt_stop2 = Arc::clone(&runtime);
        let stop_handle2 = tokio::spawn(async move { rt_stop2.stop().await });
        for _ in 0..30 {
            if runtime.status().state == ProcessorState::Stopping {
                break;
            }
            tokio::task::yield_now().await;
        }
        drop(list_guard);

        assert!(
            stop_handle2.await.unwrap().is_err(),
            "real .lock cleanup failure must propagate Err from stop()"
        );
        assert!(start_handle2.await.unwrap().is_err());
        assert_eq!(runtime.status().state, ProcessorState::Stopped);
    }

    async fn tick_clock(clock: &Clock, step: Duration, steps: usize) {
        for _ in 0..steps {
            clock.advance(step);
            for _ in 0..30 {
                tokio::task::yield_now().await;
            }
        }
    }

    fn five_ranges() -> Vec<FeedRange> {
        vec![
            range("", "33"),
            range("33", "66"),
            range("66", "99"),
            range("99", "CC"),
            range("CC", "FF"),
        ]
    }

    fn four_ranges() -> Vec<FeedRange> {
        vec![
            range("", "40"),
            range("40", "80"),
            range("80", "C0"),
            range("C0", "FF"),
        ]
    }

    fn six_ranges() -> Vec<FeedRange> {
        vec![
            range("", "2A"),
            range("2A", "55"),
            range("55", "80"),
            range("80", "AA"),
            range("AA", "D5"),
            range("D5", "FF"),
        ]
    }

    /// MW-ACT-01: 1 -> 2 -> 3 workers scale out and converge within +/-1 via
    /// active stealing, then 3 -> 2 -> 1 graceful stop releases leases (0s wait).
    #[tokio::test]
    async fn scale_out_and_graceful_scale_in_rebalance_with_zero_replay() {
        let clock = Clock::new_test();
        let store = Arc::new(InMemStore::new());
        let topology = Arc::new(StaticTopology {
            ranges: five_ranges(),
        });

        let make_worker = |name: &str, seed: u64| {
            let cfg = ChangeFeedProcessorConfig::new(
                "orders",
                name,
                ChangeFeedProcessorMode::LatestVersion,
            )
            .with_lease_renew_interval(Duration::from_secs(10))
            .with_lease_expiration_interval(Duration::from_secs(90))
            .with_lease_acquire_interval(Duration::from_secs(10));
            DriverProcessorRuntime::new_with_seed(
                cfg,
                test_container(),
                store.clone(),
                topology.clone(),
                Arc::new(EmptySource),
                clock.clone(),
                seed,
            )
            .unwrap()
        };

        // Scale 0 -> 1: lone worker acquires all 5 leases immediately.
        let w1 = make_worker("worker-1", 101);
        w1.start().await.unwrap();
        tick_clock(&clock, Duration::from_millis(100), 5).await;
        assert_eq!(w1.status().owned_lease_count, 5);

        // Scale 1 -> 2: w2 joins and rebalances to {3, 2}.
        let w2 = make_worker("worker-2", 202);
        w2.start().await.unwrap();
        tick_clock(&clock, Duration::from_secs(2), 30).await;
        let mut counts_2 = [w1.status().owned_lease_count, w2.status().owned_lease_count];
        counts_2.sort();
        assert_eq!(counts_2, [2, 3]);
        assert!(
            w2.drain_notifications()
                .iter()
                .any(|n| matches!(n, ProcessorNotification::LeaseStolen { .. })),
            "w2 must emit LeaseStolen notifications during scale-out"
        );

        // Scale 2 -> 3: w3 joins and rebalances to {2, 2, 1}.
        let w3 = make_worker("worker-3", 303);
        w3.start().await.unwrap();
        tick_clock(&clock, Duration::from_secs(2), 30).await;
        let mut counts_3 = [
            w1.status().owned_lease_count,
            w2.status().owned_lease_count,
            w3.status().owned_lease_count,
        ];
        counts_3.sort();
        assert_eq!(counts_3, [1, 2, 2]);

        // Graceful scale-in 3 -> 2: w3 releases immediately, survivors acquire within 1 scan (<= 12s << 90s expiry!).
        w3.stop().await.unwrap();
        tick_clock(&clock, Duration::from_secs(2), 15).await;
        let mut after_drop_w3 = [w1.status().owned_lease_count, w2.status().owned_lease_count];
        after_drop_w3.sort();
        assert_eq!(after_drop_w3, [2, 3]);

        // Graceful scale-in 2 -> 1: w2 stops, w1 takes all 5 well before 90s expiry.
        w2.stop().await.unwrap();
        tick_clock(&clock, Duration::from_secs(2), 20).await;
        assert_eq!(w1.status().owned_lease_count, 5);

        w1.stop().await.unwrap();
    }

    /// Wrapper simulating an abrupt SIGKILL crash for one worker by dropping all
    /// further store mutations from that worker once `crashed` is armed.
    struct CrashSimStoreView {
        inner: Arc<InMemStore>,
        crashed: Arc<AtomicBool>,
    }

    #[async_trait]
    impl ChangeFeedLeaseStore for CrashSimStoreView {
        async fn validate(&self, ctx: &LeaseStoreContext) -> Result<(), LeaseStoreError> {
            self.inner.validate(ctx).await
        }

        async fn read(
            &self,
            ctx: &LeaseStoreContext,
            workload_key: &str,
            record_id: &str,
        ) -> Result<Option<LeaseStoreRecord>, LeaseStoreError> {
            self.inner.read(ctx, workload_key, record_id).await
        }

        async fn list(
            &self,
            ctx: &LeaseStoreContext,
            workload_key: &str,
            continuation: Option<&str>,
            limit: Option<u32>,
        ) -> Result<LeaseStoreListPage, LeaseStoreError> {
            self.inner
                .list(ctx, workload_key, continuation, limit)
                .await
        }

        async fn create(
            &self,
            ctx: &LeaseStoreContext,
            workload_key: &str,
            record_id: &str,
            payload: &[u8],
        ) -> Result<CreateOutcome, LeaseStoreError> {
            if self.crashed.load(Ordering::SeqCst) {
                return Err(LeaseStoreError::permanent(io::Error::other(
                    "worker SIGKILL",
                )));
            }
            self.inner
                .create(ctx, workload_key, record_id, payload)
                .await
        }

        async fn replace(
            &self,
            ctx: &LeaseStoreContext,
            workload_key: &str,
            record_id: &str,
            expected_concurrency_token: &str,
            payload: &[u8],
        ) -> Result<ConditionalOutcome<String>, LeaseStoreError> {
            if self.crashed.load(Ordering::SeqCst) {
                return Err(LeaseStoreError::permanent(io::Error::other(
                    "worker SIGKILL",
                )));
            }
            self.inner
                .replace(
                    ctx,
                    workload_key,
                    record_id,
                    expected_concurrency_token,
                    payload,
                )
                .await
        }

        async fn delete(
            &self,
            ctx: &LeaseStoreContext,
            workload_key: &str,
            record_id: &str,
            expected_concurrency_token: &str,
        ) -> Result<ConditionalOutcome<()>, LeaseStoreError> {
            if self.crashed.load(Ordering::SeqCst) {
                return Err(LeaseStoreError::permanent(io::Error::other(
                    "worker SIGKILL",
                )));
            }
            self.inner
                .delete(ctx, workload_key, record_id, expected_concurrency_token)
                .await
        }
    }

    /// MW-ACT-02: Ungraceful SIGKILL crash of 1 of 3 workers leaves its leases
    /// unclaimed at exact `lease_expiration_interval` and taken over at `+ 1ns`.
    #[tokio::test]
    async fn crashed_worker_leases_expire_strictly_after_monotonic_interval() {
        let clock = Clock::new_test();
        let store = Arc::new(InMemStore::new());
        let w3_crashed = Arc::new(AtomicBool::new(false));
        let topology = Arc::new(StaticTopology {
            ranges: six_ranges(),
        });

        let make_worker = |name: &str, seed: u64, w_store: Arc<dyn ChangeFeedLeaseStore>| {
            let cfg = ChangeFeedProcessorConfig::new(
                "orders",
                name,
                ChangeFeedProcessorMode::LatestVersion,
            )
            .with_lease_renew_interval(Duration::from_secs(10))
            .with_lease_expiration_interval(Duration::from_secs(90))
            .with_lease_acquire_interval(Duration::from_secs(10));
            DriverProcessorRuntime::new_with_seed(
                cfg,
                test_container(),
                w_store,
                topology.clone(),
                Arc::new(EmptySource),
                clock.clone(),
                seed,
            )
            .unwrap()
        };

        let w1 = make_worker("worker-1", 11, store.clone());
        let w2 = make_worker("worker-2", 22, store.clone());
        let w3 = make_worker(
            "worker-3",
            33,
            Arc::new(CrashSimStoreView {
                inner: store.clone(),
                crashed: Arc::clone(&w3_crashed),
            }),
        );
        w1.start().await.unwrap();
        w2.start().await.unwrap();
        w3.start().await.unwrap();
        tick_clock(&clock, Duration::from_secs(2), 45).await;
        assert_eq!(w1.status().owned_lease_count, 2);
        assert_eq!(w2.status().owned_lease_count, 2);
        assert_eq!(w3.status().owned_lease_count, 2);

        // Simulate SIGKILL on w3: cut off store writes so w3 cannot release on drop.
        w3_crashed.store(true, Ordering::SeqCst);
        w3.request_cancel();
        drop(w3);
        for _ in 0..30 {
            tokio::task::yield_now().await;
        }

        // Advance 80s (< 90s expiration): survivors still hold {2, 2} (w3's 2 leases not expired yet).
        tick_clock(&clock, Duration::from_secs(5), 16).await;
        assert_eq!(
            w1.status().owned_lease_count + w2.status().owned_lease_count,
            4,
            "crashed worker leases must NOT be taken over before expiration interval"
        );

        // Advance past expiration + 1 scan: survivors recover both orphaned leases and balance to {3, 3}.
        tick_clock(&clock, Duration::from_secs(5), 12).await;
        assert_eq!(w1.status().owned_lease_count, 3);
        assert_eq!(w2.status().owned_lease_count, 3);

        w1.stop().await.unwrap();
        w2.stop().await.unwrap();
    }

    /// MW-ACT-03: Multi-acquire continues attempting remaining candidates after
    /// the first candidate fails with a transient error.
    #[tokio::test]
    async fn multi_acquire_continues_attempting_remaining_leases_after_first_failure() {
        let clock = Clock::new_test();
        let store = Arc::new(InMemStore::new());
        let identity = test_identity();
        let wk = identity.workload_key();
        store.put(
            &wk,
            INFO_RECORD_ID,
            &CoordinationRecord::Info(InfoRecord {
                id: INFO_RECORD_ID.to_owned(),
                workload_identity: identity.clone(),
                feed_mode: ChangeFeedProcessorMode::LatestVersion,
            }),
        );
        // 1 peer-owned lease + 3 unowned leases; fail replace on one of the 3 unowned leases.
        let ranges = four_ranges();
        store.put(
            &wk,
            "-40",
            &CoordinationRecord::Lease(LeaseDocument {
                id: "-40".to_owned(),
                workload_identity: identity.clone(),
                feed_mode: ChangeFeedProcessorMode::LatestVersion,
                feed_range: ranges[0].clone(),
                owner: Some("peer".to_owned()),
                owner_instance_id: Some("peer-inst".to_owned()),
                splitting: false,
                continuation_token: None,
                last_heartbeat_at: Some(format_rfc3339_utc(clock.utc_now())),
                processed_at: None,
            }),
        );
        for r in &ranges[1..] {
            let id = canonical_lease_id(r);
            store.put(
                &wk,
                &id,
                &CoordinationRecord::Lease(LeaseDocument {
                    id: id.clone(),
                    workload_identity: identity.clone(),
                    feed_mode: ChangeFeedProcessorMode::LatestVersion,
                    feed_range: r.clone(),
                    owner: None,
                    owner_instance_id: None,
                    splitting: false,
                    continuation_token: None,
                    last_heartbeat_at: None,
                    processed_at: None,
                }),
            );
        }

        // Fail replace on "40-80"; with max_leases_to_acquire_per_cycle=3, worker must
        // still acquire the other 2 available leases in the very first scan cycle.
        *store.fail_replace_id.lock().unwrap() = Some("40-80".to_owned());

        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-1",
            ChangeFeedProcessorMode::LatestVersion,
        )
        .with_max_leases_to_acquire_per_cycle(std::num::NonZeroUsize::new(3).unwrap());
        let runtime = DriverProcessorRuntime::new_with_seed(
            cfg,
            test_container(),
            store.clone(),
            Arc::new(StaticTopology { ranges }),
            Arc::new(EmptySource),
            clock.clone(),
            77,
        )
        .unwrap();

        runtime.start().await.unwrap();
        for _ in 0..80 {
            if runtime.status().owned_lease_count == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            runtime.status().owned_lease_count,
            2,
            "worker must acquire remaining 2 leases in the same scan despite failure on 40-80"
        );
        runtime.stop().await.unwrap();
    }

    /// MW-ACT-04: 5 simultaneous startups spread their scheduled scan timestamps
    /// across `[0.85 * interval, 1.15 * interval]` deterministically under seeded RNG.
    #[test]
    fn scan_jitter_spreads_simultaneous_worker_startups() {
        let base = Duration::from_secs(10);
        let min_allowed = Duration::from_millis(8_500);
        let max_allowed = Duration::from_millis(11_500);

        let mut samples = std::collections::BTreeSet::new();
        for seed in 1..=5u64 {
            let mut rng = BalancerRng::from_seed(seed * 997);
            let jittered = rng.jitter_scan_interval(base);
            assert!(
                jittered >= min_allowed && jittered <= max_allowed,
                "jittered interval {jittered:?} out of [8.5s, 11.5s]"
            );
            samples.insert(jittered);
        }
        assert!(
            samples.len() >= 4,
            "5 workers must spread scan intervals across the jitter window, got {samples:?}"
        );
    }

    /// MW-ACT-05: Two live workers with identical `worker_name` are fenced by
    /// distinct `owner_instance_id`s (W = 2, no collapse), flag status, and emit
    /// `ProcessorNotification::DuplicateWorkerName`.
    #[tokio::test]
    async fn duplicate_worker_name_is_fenced_by_instance_id_and_logged() {
        let clock = Clock::new_test();
        let store = Arc::new(InMemStore::new());
        let topology = Arc::new(StaticTopology {
            ranges: four_ranges(),
        });

        let make_twin = |seed: u64| {
            let cfg = ChangeFeedProcessorConfig::new(
                "orders",
                "static-pod-name",
                ChangeFeedProcessorMode::LatestVersion,
            )
            .with_lease_renew_interval(Duration::from_secs(10))
            .with_lease_expiration_interval(Duration::from_secs(90))
            .with_lease_acquire_interval(Duration::from_secs(10));
            DriverProcessorRuntime::new_with_seed(
                cfg,
                test_container(),
                store.clone(),
                topology.clone(),
                Arc::new(EmptySource),
                clock.clone(),
                seed,
            )
            .unwrap()
        };

        let twin_a = make_twin(1001);
        let twin_b = make_twin(2002);
        twin_a.start().await.unwrap();
        tick_clock(&clock, Duration::from_secs(1), 2).await;
        twin_b.start().await.unwrap();

        // Advance through multiple renew + scan cycles so both twins observe each other renewing.
        tick_clock(&clock, Duration::from_secs(2), 30).await;

        assert_eq!(twin_a.status().owned_lease_count, 2);
        assert_eq!(twin_b.status().owned_lease_count, 2);
        assert_eq!(twin_a.status().observed_active_workers, 2);
        assert_eq!(twin_b.status().observed_active_workers, 2);
        assert!(
            twin_a.status().duplicate_worker_name_detected,
            "twin A must detect duplicate worker_name"
        );
        assert!(
            twin_b.status().duplicate_worker_name_detected,
            "twin B must detect duplicate worker_name"
        );
        assert!(twin_a
            .drain_notifications()
            .iter()
            .any(|n| matches!(n, ProcessorNotification::DuplicateWorkerName { .. })));
        assert!(twin_b
            .drain_notifications()
            .iter()
            .any(|n| matches!(n, ProcessorNotification::DuplicateWorkerName { .. })));

        twin_a.stop().await.unwrap();
        twin_b.stop().await.unwrap();
    }

    /// MW-ACT-06: Lease JSON missing `owner_instance_id` and `splitting` fields
    /// deserializes cleanly and is acquired/renewed without error.
    #[tokio::test]
    async fn v1_lease_document_without_instance_id_or_splitting_upgrades_cleanly() {
        let clock = Clock::new_test();
        let store = Arc::new(InMemStore::new());
        let identity = test_identity();
        let wk = identity.workload_key();
        store.put(
            &wk,
            INFO_RECORD_ID,
            &CoordinationRecord::Info(InfoRecord {
                id: INFO_RECORD_ID.to_owned(),
                workload_identity: identity.clone(),
                feed_mode: ChangeFeedProcessorMode::LatestVersion,
            }),
        );
        // Serialize a real LeaseDocument and strip `owner_instance_id` and `splitting`
        // to match the exact pre-multi-worker wire payload.
        let mut legacy_val = serde_json::to_value(CoordinationRecord::Lease(LeaseDocument {
            id: "-FF".to_owned(),
            workload_identity: identity.clone(),
            feed_mode: ChangeFeedProcessorMode::LatestVersion,
            feed_range: range("", "FF"),
            owner: None,
            owner_instance_id: None,
            splitting: false,
            continuation_token: Some("\"42\"".to_owned()),
            last_heartbeat_at: None,
            processed_at: None,
        }))
        .unwrap();
        let obj = legacy_val.as_object_mut().unwrap();
        obj.remove("owner_instance_id");
        obj.remove("splitting");
        assert!(!obj.contains_key("owner_instance_id"));
        assert!(!obj.contains_key("splitting"));
        store.records.lock().unwrap().insert(
            (wk.clone(), "-FF".to_owned()),
            (
                legacy_val.to_string().into_bytes(),
                "legacy-etag-1".to_owned(),
            ),
        );

        let cfg = ChangeFeedProcessorConfig::new(
            "orders",
            "worker-new",
            ChangeFeedProcessorMode::LatestVersion,
        );
        let runtime = DriverProcessorRuntime::new_with_seed(
            cfg,
            test_container(),
            store.clone(),
            Arc::new(StaticTopology {
                ranges: vec![range("", "FF")],
            }),
            Arc::new(EmptySource),
            clock.clone(),
            55,
        )
        .unwrap();

        runtime.start().await.unwrap();
        tick_clock(&clock, Duration::from_secs(1), 2).await;
        assert_eq!(runtime.status().owned_lease_count, 1);

        let persisted = store.read_lease(&wk, "-FF").unwrap();
        assert_eq!(persisted.owner.as_deref(), Some("worker-new"));
        assert!(persisted.owner_instance_id.is_some());
        assert!(!persisted.splitting);
        assert_eq!(persisted.continuation_token.as_deref(), Some("\"42\""));

        runtime.stop().await.unwrap();
    }

    struct SplitChildrenSource {
        children: Vec<FeedRange>,
    }

    #[async_trait]
    impl ChangeFeedSource for SplitChildrenSource {
        async fn poll_range(
            &self,
            _container: &ContainerReference,
            _feed_range: &FeedRange,
            _mode: ChangeFeedProcessorMode,
            _start_from: &crate::models::ChangeFeedStartFrom,
            continuation: Option<&str>,
            _max_item_count: crate::models::MaxItemCountHint,
        ) -> crate::error::Result<ChangeFeedPage> {
            Ok(ChangeFeedPage {
                status: StatusCode::NotModified,
                items: Vec::new(),
                continuation_token: continuation.map(str::to_owned),
                diagnostics: Arc::new(DiagnosticsContext::for_testing(
                    crate::models::ActivityId::new_uuid(),
                )),
                session_token: None,
            })
        }

        async fn resolve_overlapping_online_ranges(
            &self,
            _container: &ContainerReference,
            _feed_range: &FeedRange,
            _force_refresh: bool,
        ) -> crate::error::Result<Vec<FeedRange>> {
            Ok(self.children.clone())
        }
    }

    /// MW-ACT-08: Crashed owner after Stage 2 (`splitting: true`, 0 children) or
    /// partial Stage 3 (1 of 2 children) is never stolen while active; after
    /// `lease_expiration_interval + 1ns`, peer finishes split from frozen parent
    /// continuation and deletes parent.
    #[tokio::test]
    async fn crashed_fenced_split_recovers_from_frozen_parent_continuation() {
        for partial_child_exists in [false, true] {
            let clock = Clock::new_test();
            let store = Arc::new(InMemStore::new());
            let identity = test_identity();
            let wk = identity.workload_key();
            store.put(
                &wk,
                INFO_RECORD_ID,
                &CoordinationRecord::Info(InfoRecord {
                    id: INFO_RECORD_ID.to_owned(),
                    workload_identity: identity.clone(),
                    feed_mode: ChangeFeedProcessorMode::LatestVersion,
                }),
            );
            store.put(
                &wk,
                "-FF",
                &CoordinationRecord::Lease(LeaseDocument {
                    id: "-FF".to_owned(),
                    workload_identity: identity.clone(),
                    feed_mode: ChangeFeedProcessorMode::LatestVersion,
                    feed_range: range("", "FF"),
                    owner: Some("crashed-owner".to_owned()),
                    owner_instance_id: Some("crashed-inst".to_owned()),
                    splitting: true,
                    continuation_token: Some("\"frozen-7\"".to_owned()),
                    last_heartbeat_at: Some(format_rfc3339_utc(clock.utc_now())),
                    processed_at: Some(format_rfc3339_utc(clock.utc_now())),
                }),
            );
            if partial_child_exists {
                store.put(
                    &wk,
                    "-80",
                    &CoordinationRecord::Lease(LeaseDocument {
                        id: "-80".to_owned(),
                        workload_identity: identity.clone(),
                        feed_mode: ChangeFeedProcessorMode::LatestVersion,
                        feed_range: range("", "80"),
                        owner: None,
                        owner_instance_id: None,
                        splitting: false,
                        continuation_token: Some("\"frozen-7\"".to_owned()),
                        last_heartbeat_at: None,
                        processed_at: None,
                    }),
                );
            }

            let cfg = ChangeFeedProcessorConfig::new(
                "orders",
                "worker-peer",
                ChangeFeedProcessorMode::LatestVersion,
            )
            .with_lease_renew_interval(Duration::from_secs(10))
            .with_lease_expiration_interval(Duration::from_secs(90))
            .with_lease_acquire_interval(Duration::from_secs(10));

            let runtime = DriverProcessorRuntime::new_with_seed(
                cfg,
                test_container(),
                store.clone(),
                Arc::new(StaticTopology {
                    ranges: vec![range("", "80"), range("80", "FF")],
                }),
                Arc::new(SplitChildrenSource {
                    children: vec![range("", "80"), range("80", "FF")],
                }),
                clock.clone(),
                88,
            )
            .unwrap();

            runtime.start().await.unwrap();
            // Advance up to exact 90s expiration: peer must NOT steal or delete splitting parent!
            tick_clock(&clock, Duration::from_secs(10), 9).await;
            assert!(
                store.read_lease(&wk, "-FF").is_some(),
                "active splitting parent must NOT be stolen or deleted at exact expiration"
            );

            // Advance +1ns past expiration: peer finishes split and deletes parent, then acquires children!
            clock.advance(Duration::from_nanos(1));
            for _ in 0..80 {
                if store.read_lease(&wk, "-FF").is_none() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(
                store.read_lease(&wk, "-FF").is_none(),
                "expired splitting parent must be cleaned up"
            );
            assert_eq!(
                store
                    .read_lease(&wk, "-80")
                    .unwrap()
                    .continuation_token
                    .as_deref(),
                Some("\"frozen-7\"")
            );
            assert_eq!(
                store
                    .read_lease(&wk, "80-FF")
                    .unwrap()
                    .continuation_token
                    .as_deref(),
                Some("\"frozen-7\"")
            );

            tick_clock(&clock, Duration::from_secs(12), 2).await;
            assert_eq!(runtime.status().owned_lease_count, 2);
            runtime.stop().await.unwrap();
        }
    }

    /// MW-ACT-10: When `W * max_scale_count < L`, excess leases remain unowned
    /// and status reports the exact `unowned_leases_due_to_max_cap`.
    #[tokio::test]
    async fn max_scale_count_shortfall_leaves_excess_unowned_and_warns() {
        let clock = Clock::new_test();
        let store = Arc::new(InMemStore::new());
        let topology = Arc::new(StaticTopology {
            ranges: five_ranges(),
        });

        let make_capped = |name: &str, seed: u64| {
            let cfg = ChangeFeedProcessorConfig::new(
                "orders",
                name,
                ChangeFeedProcessorMode::LatestVersion,
            )
            .with_max_scale_count(std::num::NonZeroUsize::new(1).unwrap())
            .with_lease_acquire_interval(Duration::from_secs(10));
            DriverProcessorRuntime::new_with_seed(
                cfg,
                test_container(),
                store.clone(),
                topology.clone(),
                Arc::new(EmptySource),
                clock.clone(),
                seed,
            )
            .unwrap()
        };

        let w1 = make_capped("w1", 1);
        let w2 = make_capped("w2", 2);
        w1.start().await.unwrap();
        w2.start().await.unwrap();
        tick_clock(&clock, Duration::from_secs(3), 10).await;

        assert_eq!(w1.status().owned_lease_count, 1);
        assert_eq!(w2.status().owned_lease_count, 1);
        assert_eq!(w1.status().unowned_leases_due_to_max_cap, 3);
        assert_eq!(w2.status().unowned_leases_due_to_max_cap, 3);

        w1.stop().await.unwrap();
        w2.stop().await.unwrap();
    }
}
