/// Council-side report aggregator.
///
/// Runs on each council member as a spawned task. Receives `StateReport`
/// messages from assigned workers, stores the latest per-node, and
/// publishes the aggregated view via a `tokio::sync::watch` channel.
///
/// Honesty rules (Phase 12b.2, CP5): freshness is judged on aggregator-side
/// receive time, never on the sender's wall clock — a future-dated report
/// must not stay "fresh" forever, and clock skew must not mark a live node
/// stale. Every entry is also tagged with the leadership epoch (the Raft
/// term) it arrived under; on failover the new epoch starts empty, so
/// pre-failover reports can't satisfy reconstruction coverage or feed the
/// scheduler. Entries are evicted when gossip declares their node gone or
/// when they age past `EVICTION_MULTIPLIER` stale windows.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{RwLock, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::config::node::ReportingTreeSection;
use crate::mayo::rollup_store::RollupStore;
use crate::meat::NodeId;
use crate::mustard::membership::MembershipSnapshot;

use super::transport::ReportingTransport;
use super::types::{
    NodeCapabilityReport, NodeReadinessReport, ReportHealthStatus, ReportingMessage, RunningApp,
    StateReport,
};

/// How many stale windows an entry may age before it is evicted outright
/// (as opposed to merely listed in `stale_nodes`).
const EVICTION_MULTIPLIER: u32 = 3;

/// The most reports the aggregator stores before it publishes the view,
/// even while more are queued, so consumers never wait on a long burst.
const MAX_UNPUBLISHED: usize = 256;

/// Rollups waiting for the rollup store's write lock (#2443). One rollup
/// arrives per node per minute, so this covers a long stall of a large
/// fleet; past it a rollup is dropped and counted, and the worker's
/// five-minute backfill after a failed send covers most such gaps.
const ROLLUP_INGEST_QUEUE: usize = 1024;

/// Ingest rollups into `store` from a queue, off the report loop, so a
/// query or flush holding the store's lock never stalls state reports
/// (#2443). The task ends when the queue's sender is dropped, once it has
/// ingested everything already queued.
fn spawn_rollup_ingest(
    store: Arc<RwLock<RollupStore>>,
) -> tokio::sync::mpsc::Sender<crate::mayo::rollup::NodeRollup> {
    let (tx, mut rx) =
        tokio::sync::mpsc::channel::<crate::mayo::rollup::NodeRollup>(ROLLUP_INGEST_QUEUE);
    tokio::spawn(async move {
        while let Some(rollup) = rx.recv().await {
            store.write().await.ingest(&rollup);
        }
    });
    tx
}

/// The aggregated view of all worker reports.
///
/// Published via a `watch` channel so any number of consumers
/// (leader, API handlers, etc.) can read the latest state without
/// buffering intermediate values. Contains only reports received under
/// the current leadership epoch.
#[derive(Debug, Clone, Default)]
pub struct AggregatedState {
    /// Raft term under which this exact watch snapshot was published.
    /// None denotes a standalone aggregator without a leadership channel.
    pub leadership_epoch: Option<u64>,
    /// Local monotonic receive deadlines; never serialized or sender-provided.
    pub receive_deadlines: HashMap<NodeId, Instant>,
    /// When this aggregator received each report in `reports`, by its own
    /// monotonic clock (#3373).
    pub received_at: HashMap<NodeId, Instant>,
    /// Latest report from each worker node.
    pub reports: HashMap<NodeId, StateReport>,
    /// Nodes whose last report was *received* longer ago than
    /// `stale_report_timeout` (receive time, not sender wall clock). A set,
    /// because every placement poll asks it about one node (#1412).
    pub stale_nodes: HashSet<NodeId>,
    /// When each node in `stale_nodes` went stale: the last time this
    /// leadership epoch heard from it, or for a node it never heard from,
    /// when it started listening, plus `stale_report_timeout`. The leader
    /// holds a stale node's placements for a grace period counted from here
    /// (#702).
    pub stale_since: HashMap<NodeId, Instant>,
    /// Latest capability evidence from each node. Absence means no
    /// schedulable security capabilities, never an optimistic guess.
    pub capabilities: HashMap<NodeId, NodeCapabilityReport>,
    /// When each member's capability report became overdue: its last one
    /// this epoch, or for a member this epoch never heard a capability
    /// report from, when it started listening for it (the epoch began or
    /// the node joined), plus `stale_report_timeout`. Only members past
    /// that are listed. Kept apart from [`Self::stale_since`], so a node
    /// whose state reports arrive but whose capability reports don't is
    /// still seen as silent about its capabilities (review of #3363).
    pub capability_overdue_since: HashMap<NodeId, Instant>,
    /// Fresh critical-subsystem evidence. Absence means unready.
    pub readiness: HashMap<NodeId, NodeReadinessReport>,
    /// How many reports so far brought news the leader acts on
    /// ([`brings_news`]). The leader's loop runs early when it grows
    /// (#3374); the number itself means nothing.
    pub news: u64,
}

/// Whether `report` says something the leader acts on that `previous`, the
/// same node's last report, didn't: an instance that serves or has stopped
/// being healthy, or a version the node has finished deploying. It's what a
/// node reports early for (`bun::agent::report_news`), read from the other
/// end, so a report that came on the timer counts just the same.
fn brings_news(previous: &StateReport, report: &StateReport) -> bool {
    let known: HashSet<_> = previous.running_apps.iter().filter_map(standing).collect();
    report
        .running_apps
        .iter()
        .filter_map(standing)
        .any(|instance| !known.contains(&instance))
        || report
            .rollouts
            .iter()
            .any(|version| !previous.rollouts.contains(version))
}

/// Which instance `app` is and whether it serves, or `None` while it's
/// neither serving nor in trouble. The execution tells a replacement from
/// the instance whose index it took.
fn standing(
    app: &RunningApp,
) -> Option<(
    &str,
    &str,
    u32,
    Option<&crate::grill::RuntimeExecution>,
    bool,
)> {
    let serves = match app.health_status {
        ReportHealthStatus::Healthy => true,
        ReportHealthStatus::Unhealthy { .. } => false,
        ReportHealthStatus::Starting | ReportHealthStatus::Unknown => return None,
    };
    Some((
        &app.namespace,
        &app.app_name,
        app.instance_id,
        app.execution.as_ref(),
        serves,
    ))
}

impl AggregatedState {
    /// Whether this exact published report still has receive-time provenance.
    pub fn report_is_fresh(&self, node: &NodeId) -> bool {
        self.report_is_fresh_at(node, Instant::now())
    }

    /// [`Self::report_is_fresh`] as of `now`, so a caller that asks about
    /// many nodes reads the clock once.
    pub fn report_is_fresh_at(&self, node: &NodeId, now: Instant) -> bool {
        self.reports.contains_key(node)
            && !self.stale_nodes.contains(node)
            && self
                .receive_deadlines
                .get(node)
                .is_some_and(|deadline| *deadline > now)
    }
}

/// A stored report plus the aggregator-side metadata that decides its fate.
struct ReportEntry {
    report: StateReport,
    /// When the aggregator received it (monotonic, aggregator-side).
    received_at: Instant,
    /// The leadership epoch (Raft term) it was received under.
    epoch: u64,
}

/// Capability evidence uses the same receive-time and leadership-epoch rules
/// as state reports, with its own lease so a state report cannot keep stale
/// capabilities alive during a partial reporting failure.
struct CapabilityEntry {
    report: NodeCapabilityReport,
    received_at: Instant,
    epoch: u64,
}

/// Readiness uses an independent lease so another report type cannot keep a
/// dead subsystem looking schedulable.
struct ReadinessEntry {
    report: NodeReadinessReport,
    received_at: Instant,
    epoch: u64,
}

/// Aggregates state reports from assigned worker nodes.
pub struct ReportAggregator<T: ReportingTransport> {
    transport: T,
    entries: HashMap<NodeId, ReportEntry>,
    // Receive deadlines outlive payload eviction. Unknown members get one
    // stale window to report to a new leader, rather than unlimited grace.
    report_freshness: HashMap<NodeId, Instant>,
    /// As `report_freshness`, for capability reports.
    capability_freshness: HashMap<NodeId, Instant>,
    freshness_epoch: u64,
    capability_entries: HashMap<NodeId, CapabilityEntry>,
    readiness_entries: HashMap<NodeId, ReadinessEntry>,
    watch_tx: watch::Sender<AggregatedState>,
    /// See [`AggregatedState::news`].
    news: u64,
    rollup_store: Option<Arc<RwLock<RollupStore>>>,
    /// The queue into the rollup ingest task, while [`run`](Self::run) runs.
    rollup_tx: Option<tokio::sync::mpsc::Sender<crate::mayo::rollup::NodeRollup>>,
    /// Rollups dropped because the ingest queue was full.
    rollups_dropped: u64,
    config: ReportingTreeSection,
    shutdown: CancellationToken,
    /// Current leadership epoch (the Raft term the leader-target
    /// maintainer resolved). `None` keeps everything in epoch 0 —
    /// standalone and unit-test mode.
    epoch_rx: Option<watch::Receiver<u64>>,
    /// Gossip membership, for evicting reports of departed nodes.
    /// `None` disables eviction-by-membership.
    membership_rx: Option<watch::Receiver<Vec<MembershipSnapshot>>>,
    /// How often the aggregator did work that grows with the fleet, so a
    /// test can pin it per message without timing anything (#2440).
    #[cfg(test)]
    work: WorkCounts,
}

/// Counts of the aggregator's fleet-sized steps, for tests.
#[cfg(test)]
#[derive(Debug, Default)]
struct WorkCounts {
    /// Views built and published.
    publishes: usize,
    /// Freshness table reconciled against the whole membership list.
    reconciliations: usize,
}

impl<T: ReportingTransport> ReportAggregator<T> {
    /// Create a new aggregator.
    ///
    /// Returns the aggregator and a watch receiver for consumers.
    pub fn new(
        transport: T,
        config: ReportingTreeSection,
        shutdown: CancellationToken,
        rollup_store: Option<Arc<RwLock<RollupStore>>>,
        epoch_rx: Option<watch::Receiver<u64>>,
        membership_rx: Option<watch::Receiver<Vec<MembershipSnapshot>>>,
    ) -> (Self, watch::Receiver<AggregatedState>) {
        let (watch_tx, watch_rx) = watch::channel(AggregatedState::default());
        let mut aggregator = Self {
            transport,
            entries: HashMap::new(),
            report_freshness: HashMap::new(),
            capability_freshness: HashMap::new(),
            freshness_epoch: epoch_rx.as_ref().map(|rx| *rx.borrow()).unwrap_or(0),
            capability_entries: HashMap::new(),
            readiness_entries: HashMap::new(),
            watch_tx,
            news: 0,
            rollup_store,
            rollup_tx: None,
            rollups_dropped: 0,
            config,
            shutdown,
            epoch_rx,
            membership_rx,
            #[cfg(test)]
            work: WorkCounts::default(),
        };
        aggregator.refresh_report_deadlines(true);
        (aggregator, watch_rx)
    }

    /// Run the aggregator event loop until shutdown.
    pub async fn run(&mut self) {
        self.rollup_tx = self.rollup_store.clone().map(spawn_rollup_ingest);
        self.run_loop().await;
        // Dropping the sender lets the ingest task finish what's queued.
        self.rollup_tx = None;
    }

    async fn run_loop(&mut self) {
        let stale_timeout = Duration::from_secs(self.config.stale_report_timeout_secs);
        let mut stale_check = tokio::time::interval(stale_timeout);
        // The first tick fires immediately — skip it so we don't
        // mark everything stale at startup.
        stale_check.tick().await;

        // Reports that changed the view since it was last published. One
        // publish copies every node's report, so publishing per message made
        // the leader's work grow with the square of the fleet and its queue
        // overflow from 500 nodes up (#1411). The view is published once the
        // queue is empty, or after `MAX_UNPUBLISHED` reports in a busy spell.
        let mut unpublished = 0usize;
        loop {
            // `biased` polls the arms in order. The timers and watches come
            // before the reports so a busy queue can't starve them, and the
            // publish arm comes last so it only runs once the queue is empty.
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => break,
                _ = stale_check.tick() => {
                    self.evict_expired(stale_timeout);
                    self.publish();
                    unpublished = 0;
                }
                changed = Self::watch_changed(&mut self.epoch_rx) => {
                    if changed.is_err() {
                        self.epoch_rx = None;
                        continue;
                    }
                    // New leadership epoch: prior-epoch entries no longer
                    // count. Republish so consumers see coverage drop now,
                    // not at the next report.
                    self.publish();
                    unpublished = 0;
                }
                changed = Self::watch_changed(&mut self.membership_rx) => {
                    if changed.is_err() {
                        self.membership_rx = None;
                        continue;
                    }
                    let forgot = self.refresh_report_deadlines(true);
                    if self.evict_departed() || forgot {
                        self.publish();
                        unpublished = 0;
                    }
                }
                msg = self.transport.recv() => {
                    let Some((_, peer, message)) = msg else {
                        // The transport only closes at shutdown; anything
                        // else is a bug worth a loud log, not a silent
                        // stop (CP10).
                        if !self.shutdown.is_cancelled() {
                            crate::diag!("report aggregator: transport closed unexpectedly");
                        }
                        break;
                    };
                    if self.handle_message(peer, message).await {
                        unpublished += 1;
                    }
                    if unpublished >= MAX_UNPUBLISHED {
                        self.publish();
                        unpublished = 0;
                    }
                }
                _ = std::future::ready(()), if unpublished > 0 => {
                    self.publish();
                    unpublished = 0;
                }
            }
        }
    }

    /// Store one inbound message. Returns whether the published view needs
    /// to change.
    async fn handle_message(&mut self, peer: Option<NodeId>, message: ReportingMessage) -> bool {
        match message {
            ReportingMessage::Report(report) => {
                // C6: a self-report may only claim the node id the peer's
                // cert authenticates. Under mTLS a worker that sends
                // Report{node_id: victim} is dropped, so it can't overwrite
                // another node's entry. When mTLS is off (`peer` is None) no
                // binding is applied.
                if !Self::report_identity_ok(&peer, &report.node_id) {
                    return false;
                }
                self.store_report(report);
                true
            }
            // Workers don't send Acks to the aggregator.
            ReportingMessage::Ack { .. } => false,
            ReportingMessage::MetricsRollup(rollup) => {
                // C6: a rollup may only claim the node id the peer's cert
                // authenticates. Otherwise, under mTLS, node X could submit a
                // NodeRollup{node_id: Y}, poisoning Y's cluster metrics and
                // pre-claiming Y's (node, window) dedup keys so Y's genuine
                // rollups drop as duplicates. Rollups don't change the view.
                // The store's lock may be held by a query or a flush, so the
                // rollup is queued for the ingest task rather than ingested
                // here (#2443).
                if Self::report_identity_ok(&peer, &rollup.node_id)
                    && let Some(tx) = &self.rollup_tx
                    && tx.try_send(rollup).is_err()
                {
                    self.rollups_dropped += 1;
                    if self.rollups_dropped.is_power_of_two() {
                        crate::diag!(
                            "report aggregator: rollup ingest queue full; {} rollup(s) dropped so far",
                            self.rollups_dropped
                        );
                    }
                }
                false
            }
            ReportingMessage::CapabilityReport(report) => {
                if !Self::report_identity_ok(&peer, &report.node_id) {
                    return false;
                }
                self.store_capability(report);
                true
            }
            ReportingMessage::NodeReadinessReport(report) => {
                if !Self::report_identity_ok(&peer, &report.node_id) {
                    return false;
                }
                self.store_readiness(report);
                true
            }
        }
    }

    /// Await a change on an optional watch channel; pend forever when it
    /// is `None` so the `select!` arm simply never fires.
    async fn watch_changed<U: Clone>(
        rx: &mut Option<watch::Receiver<U>>,
    ) -> Result<(), watch::error::RecvError> {
        match rx {
            Some(rx) => rx.changed().await,
            None => std::future::pending().await,
        }
    }

    /// The leadership epoch entries are currently tagged with.
    fn current_epoch(&self) -> u64 {
        self.epoch_rx.as_ref().map(|rx| *rx.borrow()).unwrap_or(0)
    }

    /// Whether a self-report claiming `claimed` node id is admissible given
    /// the sender's authenticated identity `peer` (C6).
    ///
    /// Under mTLS the reporting acceptor requires a client cert, so `peer` is
    /// always `Some` for a real connection; a report may then only claim the
    /// id the cert authenticates. On a plaintext cluster `peer` is `None` and
    /// no binding is applied (behaviour unchanged).
    fn report_identity_ok(peer: &Option<NodeId>, claimed: &NodeId) -> bool {
        match peer {
            Some(authenticated) => {
                if authenticated == claimed {
                    true
                } else {
                    crate::diag!(
                        "report aggregator: dropping report for {claimed:?} from a peer \
                         authenticated as {authenticated:?} (identity mismatch)"
                    );
                    false
                }
            }
            None => true,
        }
    }

    fn store_report(&mut self, report: StateReport) {
        self.refresh_report_deadlines(false);
        self.report_freshness
            .insert(report.node_id.clone(), Instant::now());
        // The first report of an epoch isn't news: a new leader hears from
        // every node at once, and has its learning period for that.
        let epoch = self.current_epoch();
        if self
            .entries
            .get(&report.node_id)
            .is_some_and(|last| last.epoch == epoch && brings_news(&last.report, &report))
        {
            self.news += 1;
        }
        self.entries.insert(
            report.node_id.clone(),
            ReportEntry {
                report,
                received_at: Instant::now(),
                epoch: self.current_epoch(),
            },
        );
    }

    fn store_capability(&mut self, report: NodeCapabilityReport) {
        self.refresh_report_deadlines(false);
        self.capability_freshness
            .insert(report.node_id.clone(), Instant::now());
        self.capability_entries.insert(
            report.node_id.clone(),
            CapabilityEntry {
                report,
                received_at: Instant::now(),
                epoch: self.current_epoch(),
            },
        );
    }

    fn store_readiness(&mut self, report: NodeReadinessReport) {
        self.readiness_entries.insert(
            report.node_id.clone(),
            ReadinessEntry {
                report,
                received_at: Instant::now(),
                epoch: self.current_epoch(),
            },
        );
    }

    /// Remove entries whose receive age exceeds the eviction bound.
    fn evict_expired(&mut self, stale_timeout: Duration) {
        let bound = stale_timeout * EVICTION_MULTIPLIER;
        let now = Instant::now();
        self.entries
            .retain(|_, entry| now.duration_since(entry.received_at) <= bound);
        self.capability_entries
            .retain(|_, entry| now.duration_since(entry.received_at) <= bound);
        self.readiness_entries
            .retain(|_, entry| now.duration_since(entry.received_at) <= bound);
    }

    /// Remove entries for nodes gossip no longer reports as active
    /// (Dead/Left members drop out of the snapshot). Returns `true` if
    /// anything was evicted. An empty snapshot is ignored: gossip hasn't
    /// published yet, and evicting everything on startup would be wrong.
    fn evict_departed(&mut self) -> bool {
        let Some(rx) = &self.membership_rx else {
            return false;
        };
        let members = rx.borrow();
        if members.is_empty() {
            return false;
        }
        let active: std::collections::HashSet<&NodeId> =
            members.iter().map(|m| &m.node_id).collect();
        let before = self.entries.len();
        self.entries.retain(|node_id, _| active.contains(node_id));
        let capability_before = self.capability_entries.len();
        self.capability_entries
            .retain(|node_id, _| active.contains(node_id));
        let readiness_before = self.readiness_entries.len();
        self.readiness_entries
            .retain(|node_id, _| active.contains(node_id));
        self.entries.len() != before
            || self.capability_entries.len() != capability_before
            || self.readiness_entries.len() != readiness_before
    }

    /// Bring the freshness table in line with the leadership epoch and,
    /// when `membership_changed` or the epoch moved, with gossip's member
    /// list. Returns whether it forgot any node.
    ///
    /// Reconciling walks the whole member list, so it runs only when
    /// something it depends on changed: at construction, when the
    /// membership watch fires and on a new epoch. Every report used to pay
    /// for it, which made the leader's work per reporting interval grow
    /// with the square of the fleet (#2440).
    fn refresh_report_deadlines(&mut self, membership_changed: bool) -> bool {
        let epoch = self.current_epoch();
        let epoch_changed = epoch != self.freshness_epoch;
        let before = self.report_freshness.len();
        if epoch_changed {
            self.report_freshness.clear();
            self.capability_freshness.clear();
            self.freshness_epoch = epoch;
        }
        if !(membership_changed || epoch_changed) {
            return false;
        }
        if let Some(rx) = &self.membership_rx {
            let members = rx.borrow();
            if !members.is_empty() {
                #[cfg(test)]
                {
                    self.work.reconciliations += 1;
                }
                let active: std::collections::HashSet<&NodeId> =
                    members.iter().map(|m| &m.node_id).collect();
                self.report_freshness
                    .retain(|node, _| active.contains(node));
                self.capability_freshness
                    .retain(|node, _| active.contains(node));
                let now = Instant::now();
                for member in members.iter() {
                    self.report_freshness
                        .entry(member.node_id.clone())
                        .or_insert(now);
                    self.capability_freshness
                        .entry(member.node_id.clone())
                        .or_insert(now);
                }
            }
        }
        self.report_freshness.len() < before
    }

    fn publish(&mut self) {
        self.refresh_report_deadlines(false);
        #[cfg(test)]
        {
            self.work.publishes += 1;
        }
        let _ = self.watch_tx.send(self.build_aggregated_state());
    }

    /// Snapshot the current state for the watch channel: current-epoch
    /// entries only, staleness judged on receive time.
    fn build_aggregated_state(&self) -> AggregatedState {
        let stale_timeout = Duration::from_secs(self.config.stale_report_timeout_secs);
        let now = Instant::now();
        let epoch = self.current_epoch();

        let mut reports = HashMap::new();
        let mut stale_nodes: HashSet<NodeId> = self
            .report_freshness
            .iter()
            .filter(|(_, received)| {
                self.freshness_epoch == epoch && now.duration_since(**received) > stale_timeout
            })
            .map(|(node, _)| node.clone())
            .collect();
        for (node_id, entry) in &self.entries {
            if entry.epoch != epoch {
                continue; // a previous leadership epoch — not current truth
            }
            reports.insert(node_id.clone(), entry.report.clone());
            if now.duration_since(entry.received_at) > stale_timeout {
                stale_nodes.insert(node_id.clone());
            }
        }

        let stale_since = stale_nodes
            .iter()
            .filter_map(|node| {
                let heard = self
                    .report_freshness
                    .get(node)
                    .or_else(|| self.entries.get(node).map(|entry| &entry.received_at))?;
                heard
                    .checked_add(stale_timeout)
                    .map(|since| (node.clone(), since))
            })
            .collect();

        let capabilities: HashMap<NodeId, NodeCapabilityReport> = self
            .capability_entries
            .iter()
            .filter(|(_, entry)| {
                entry.epoch == epoch && now.duration_since(entry.received_at) <= stale_timeout
            })
            .map(|(node_id, entry)| (node_id.clone(), entry.report.clone()))
            .collect();
        let capability_overdue_since = self
            .capability_freshness
            .iter()
            .filter(|(node, _)| self.freshness_epoch == epoch && !capabilities.contains_key(*node))
            .filter_map(|(node, heard)| {
                let deadline = heard.checked_add(stale_timeout)?;
                (now > deadline).then(|| (node.clone(), deadline))
            })
            .collect();
        let readiness = self
            .readiness_entries
            .iter()
            .filter(|(_, entry)| {
                entry.epoch == epoch && now.duration_since(entry.received_at) <= stale_timeout
            })
            .map(|(node_id, entry)| (node_id.clone(), entry.report.clone()))
            .collect();

        AggregatedState {
            received_at: self
                .entries
                .iter()
                .filter(|(_, entry)| entry.epoch == epoch)
                .map(|(node, entry)| (node.clone(), entry.received_at))
                .collect(),
            leadership_epoch: self.epoch_rx.as_ref().map(|_| epoch),
            receive_deadlines: self
                .entries
                .iter()
                .filter(|(_, entry)| entry.epoch == epoch)
                .filter_map(|(node, entry)| {
                    entry
                        .received_at
                        .checked_add(stale_timeout)
                        .map(|deadline| (node.clone(), deadline))
                })
                .collect(),
            reports,
            stale_nodes,
            stale_since,
            capabilities,
            capability_overdue_since,
            readiness,
            news: self.news,
        }
    }

    /// Directly insert a report (for the council member's own state).
    pub fn insert_local_report(&mut self, report: StateReport) {
        self.store_report(report);
        self.publish();
    }

    /// Number of reports currently held (all epochs).
    pub fn report_count(&self) -> usize {
        self.entries.len()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reporting::transport::InMemoryReportingNetwork;
    use crate::reporting::types::{ResourceUsage, RolloutReport};
    use std::time::SystemTime;

    fn addr(port: u16) -> std::net::SocketAddr {
        std::net::SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn report(name: &str) -> StateReport {
        StateReport {
            has_buildah: false,
            node_id: NodeId::new(name),
            timestamp: SystemTime::now(),
            running_apps: vec![],
            cached_specs: vec![],
            rollouts: Vec::new(),
            resource_usage: ResourceUsage::default(),
            event_log: vec![],
            job_reservations: Default::default(),
            capacity_refusals: Vec::new(),
        }
    }

    fn capability(name: &str) -> NodeCapabilityReport {
        NodeCapabilityReport {
            node_id: NodeId::new(name),
            capabilities: crate::meat::cluster_state::NodeCapabilities {
                egress: crate::sesame::egress::EgressEnforcementCapability {
                    connect_ipv4: true,
                    connect_ipv6: true,
                    udp_ipv4: true,
                    udp_ipv6: true,
                    pre_start: true,
                },
                dns: Default::default(),
                process: Default::default(),
                containers: true,
                secret_providers: Default::default(),
                runtime_knobs: Default::default(),
                shared_network: false,
                volume_snapshots: false,
                writer_lease: false,
            },
            egress_enforcement: Vec::new(),
            egress_degraded: false,
            egress_affected_workloads: Vec::new(),
        }
    }

    fn readiness(name: &str) -> NodeReadinessReport {
        NodeReadinessReport {
            node_id: NodeId::new(name),
            evidence: crate::bun::readiness::NodeReadinessEvidence {
                ready: true,
                observed_at_unix_ms: 1,
                subsystems: Vec::new(),
            },
        }
    }

    fn test_config() -> ReportingTreeSection {
        ReportingTreeSection {
            report_interval_secs: 1,
            max_events_per_report: 100,
            stale_report_timeout_secs: 30,
            stale_node_grace_secs: 300,
        }
    }

    fn member(name: &str) -> MembershipSnapshot {
        MembershipSnapshot {
            node_id: NodeId::new(name),
            address: addr(9000),
            state: crate::mustard::state::NodeState::Alive,
            incarnation: 1,
            is_council: false,
            is_leader: false,
            labels: std::collections::BTreeMap::new().into(),
            first_seen: std::time::Instant::now(),
            resources: None,
        }
    }

    #[tokio::test]
    async fn under_mtls_a_peer_cannot_report_as_another_node() {
        // C6: an authenticated peer may only claim its own cert identity.
        let net = InMemoryReportingNetwork::new();
        // The attacker's connection authenticates as "attacker".
        let attacker = net
            .register_as(addr(1), Some(NodeId::new("attacker")))
            .await;
        // An honest node authenticates as itself.
        let honest = net.register_as(addr(3), Some(NodeId::new("honest"))).await;
        let council_transport = net.register(addr(2)).await;
        let shutdown = CancellationToken::new();
        let rollup_dir = tempfile::tempdir().unwrap();
        let rollups = Arc::new(RwLock::new(crate::mayo::rollup_store::RollupStore::new(
            rollup_dir.path().to_path_buf(),
        )));

        let (mut aggregator, mut watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            Some(Arc::clone(&rollups)),
            None,
            None,
        );

        // #696: every message type that carries node state is bound to the
        // peer's identity. (`AggregatedReport`, which bundled many nodes'
        // reports with no binding at all, is gone.) Rollups and capability
        // reports go first, so they're processed by the time the reports
        // below are visible.
        let rollup = |name: &str| crate::mayo::rollup::NodeRollup {
            node_id: NodeId::new(name),
            timestamp: 60,
            part: 0,
            entries: vec![crate::mayo::rollup::RollupEntry {
                metric_name: "node_cpu_usage_percent".to_string(),
                labels: std::collections::BTreeMap::new(),
                aggregate: crate::mayo::rollup::RollupAggregate {
                    min: 1.0,
                    max: 1.0,
                    sum: 1.0,
                    count: 1,
                },
            }],
        };
        attacker
            .send(addr(2), &ReportingMessage::MetricsRollup(rollup("victim")))
            .await
            .unwrap();
        attacker
            .send(
                addr(2),
                &ReportingMessage::CapabilityReport(capability("victim")),
            )
            .await
            .unwrap();
        honest
            .send(addr(2), &ReportingMessage::MetricsRollup(rollup("honest")))
            .await
            .unwrap();
        honest
            .send(
                addr(2),
                &ReportingMessage::CapabilityReport(capability("honest")),
            )
            .await
            .unwrap();

        // The attacker tries to overwrite "victim"'s entry, and to report as
        // itself; the honest node reports as itself.
        attacker
            .send(addr(2), &ReportingMessage::Report(report("victim")))
            .await
            .unwrap();
        attacker
            .send(addr(2), &ReportingMessage::Report(report("attacker")))
            .await
            .unwrap();
        honest
            .send(addr(2), &ReportingMessage::Report(report("honest")))
            .await
            .unwrap();
        attacker
            .send(
                addr(2),
                &ReportingMessage::NodeReadinessReport(readiness("victim")),
            )
            .await
            .unwrap();
        honest
            .send(
                addr(2),
                &ReportingMessage::NodeReadinessReport(readiness("honest")),
            )
            .await
            .unwrap();

        let handle = tokio::spawn(async move { aggregator.run().await });

        // Wait until both legitimate reports are visible.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let _ = tokio::time::timeout(Duration::from_millis(50), watch_rx.changed()).await;
            let state = watch_rx.borrow();
            if (state.reports.len() >= 2 && state.readiness.contains_key(&NodeId::new("honest")))
                || std::time::Instant::now() > deadline
            {
                break;
            }
        }

        let state = watch_rx.borrow();
        assert!(
            state.reports.contains_key(&NodeId::new("attacker")),
            "the attacker's own self-report is accepted"
        );
        assert!(
            state.reports.contains_key(&NodeId::new("honest")),
            "the honest node's report is accepted"
        );
        assert!(
            !state.reports.contains_key(&NodeId::new("victim")),
            "a report spoofing another node's id must be dropped, not stored"
        );
        assert!(state.readiness.contains_key(&NodeId::new("honest")));
        assert!(
            !state.readiness.contains_key(&NodeId::new("victim")),
            "readiness evidence must have the same mTLS identity binding"
        );
        assert!(state.capabilities.contains_key(&NodeId::new("honest")));
        assert!(
            !state.capabilities.contains_key(&NodeId::new("victim")),
            "capability reports must have the same mTLS identity binding"
        );
        drop(state);
        // Rollups are ingested off the report loop (#2443): give the
        // honest one a moment to land.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while rollups.read().await.buffer_len() == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            rollups.read().await.buffer_len(),
            1,
            "only the honest node's rollup may be ingested"
        );

        shutdown.cancel();
        let _ = handle.await;
    }

    /// How long a test waits for the aggregator to publish. A hang guard:
    /// the work is in memory, but 100-500 ms failed on a busy host (#2955).
    /// The locked-store test holds its lock past this, so a report that
    /// waited for it still fails.
    const WATCH_HANG_GUARD: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn without_mtls_reports_are_stored_unchanged() {
        // Plaintext cluster: no authenticated identity, so no binding applies
        // and behaviour is unchanged.
        let net = InMemoryReportingNetwork::new();
        let worker = net.register(addr(1)).await; // authenticated_as: None
        let council_transport = net.register(addr(2)).await;
        let shutdown = CancellationToken::new();
        let (mut aggregator, mut watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            None,
            None,
            None,
        );

        worker
            .send(addr(2), &ReportingMessage::Report(report("w1")))
            .await
            .unwrap();
        let handle = tokio::spawn(async move { aggregator.run().await });
        tokio::time::timeout(WATCH_HANG_GUARD, watch_rx.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(watch_rx.borrow().reports.contains_key(&NodeId::new("w1")));

        shutdown.cancel();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn stores_latest_report_per_node() {
        let net = InMemoryReportingNetwork::new();
        let worker_transport = net.register(addr(1)).await;
        let council_transport = net.register(addr(2)).await;
        let shutdown = CancellationToken::new();

        let (mut aggregator, mut watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            None,
            None,
            None,
        );

        // Send two reports from the same worker
        let msg1 = ReportingMessage::Report(report("w1"));
        let msg2 = ReportingMessage::Report(report("w1"));
        worker_transport.send(addr(2), &msg1).await.unwrap();
        worker_transport.send(addr(2), &msg2).await.unwrap();

        // Run the aggregator briefly
        let handle = tokio::spawn(async move { aggregator.run().await });

        // Wait for the watch to update
        tokio::time::timeout(WATCH_HANG_GUARD, watch_rx.changed())
            .await
            .unwrap()
            .unwrap();

        let state = watch_rx.borrow();
        // Only one entry for "w1" — second report overwrote the first
        assert_eq!(state.reports.len(), 1);
        assert!(state.reports.contains_key(&NodeId::new("w1")));

        shutdown.cancel();
        let _ = handle.await;
    }

    /// #2443: the aggregator ingested a rollup inline, awaiting the rollup
    /// store's write lock, on the loop that handles every report. A query
    /// or a flush holding that lock stalled state, capability and readiness
    /// reports with it. A report is now published while the store is
    /// locked, and the rollup is ingested once the lock is free.
    #[tokio::test]
    async fn a_report_is_published_while_the_rollup_store_is_locked() {
        let net = InMemoryReportingNetwork::new();
        let worker_transport = net.register(addr(1)).await;
        let council_transport = net.register(addr(2)).await;
        let shutdown = CancellationToken::new();
        let rollup_dir = tempfile::tempdir().unwrap();
        let rollups = Arc::new(RwLock::new(crate::mayo::rollup_store::RollupStore::new(
            rollup_dir.path().to_path_buf(),
        )));
        let (mut aggregator, mut watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            Some(Arc::clone(&rollups)),
            None,
            None,
        );

        let guard = rollups.read().await;
        let rollup = crate::mayo::rollup::NodeRollup {
            node_id: NodeId::new("w1"),
            timestamp: 60,
            part: 0,
            entries: vec![crate::mayo::rollup::RollupEntry {
                metric_name: "node_cpu_usage_percent".to_string(),
                labels: std::collections::BTreeMap::new(),
                aggregate: crate::mayo::rollup::RollupAggregate {
                    min: 1.0,
                    max: 1.0,
                    sum: 1.0,
                    count: 1,
                },
            }],
        };
        worker_transport
            .send(addr(2), &ReportingMessage::MetricsRollup(rollup))
            .await
            .unwrap();
        worker_transport
            .send(addr(2), &ReportingMessage::Report(report("w1")))
            .await
            .unwrap();
        let handle = tokio::spawn(async move { aggregator.run().await });

        tokio::time::timeout(WATCH_HANG_GUARD, watch_rx.changed())
            .await
            .expect("the report waited for the rollup store's lock")
            .unwrap();
        assert!(watch_rx.borrow().reports.contains_key(&NodeId::new("w1")));

        // The rollup isn't lost: it lands once the lock is free.
        drop(guard);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while rollups.read().await.buffer_len() == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the rollup was never ingested"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(rollups.read().await.buffer_len(), 1);

        shutdown.cancel();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn a_burst_of_reports_is_published_once_the_queue_is_empty() {
        let net = InMemoryReportingNetwork::new();
        let worker_transport = net.register(addr(1)).await;
        let council_transport = net.register(addr(2)).await;
        let shutdown = CancellationToken::new();
        // The whole burst is queued before the aggregator starts, so it
        // stores them back to back and publishes in batches.
        for index in 0..200 {
            worker_transport
                .send(
                    addr(2),
                    &ReportingMessage::Report(report(&format!("w{index}"))),
                )
                .await
                .unwrap();
        }
        let (mut aggregator, mut watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            None,
            None,
            None,
        );
        let handle = tokio::spawn(async move { aggregator.run().await });

        let complete = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if watch_rx.borrow_and_update().reports.len() == 200 {
                    return;
                }
                watch_rx.changed().await.unwrap();
            }
        })
        .await;
        assert!(complete.is_ok(), "the burst never reached the view");

        shutdown.cancel();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn a_report_does_not_rebuild_the_state_once_per_message() {
        // #2440: storing a report must cost the same whatever the fleet's
        // size. 200 members, each reported once, then a queued burst of
        // 200 more reports: one published view, and no pass over the
        // membership list, because membership didn't change.
        let net = InMemoryReportingNetwork::new();
        let worker_transport = net.register(addr(1)).await;
        let council_transport = net.register(addr(2)).await;
        let shutdown = CancellationToken::new();
        let names: Vec<String> = (0..200).map(|index| format!("w{index}")).collect();
        let (_members, membership) =
            watch::channel(names.iter().map(|name| member(name)).collect::<Vec<_>>());
        let (mut aggregator, mut watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            None,
            None,
            Some(membership),
        );
        for name in &names {
            aggregator.insert_local_report(report(name));
        }
        aggregator.work = WorkCounts::default();
        for index in 0..200 {
            worker_transport
                .send(
                    addr(2),
                    &ReportingMessage::Report(report(&format!("n{index}"))),
                )
                .await
                .unwrap();
        }
        let handle = tokio::spawn(async move {
            aggregator.run().await;
            aggregator
        });
        let complete = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if watch_rx.borrow_and_update().reports.len() == 400 {
                    return;
                }
                watch_rx.changed().await.unwrap();
            }
        })
        .await;
        assert!(complete.is_ok(), "the burst never reached the view");
        shutdown.cancel();
        let aggregator = handle.await.unwrap();
        // Tokio makes a task yield after about 128 channel operations (its
        // cooperative budget), so a long burst publishes once per stretch,
        // not once: two for these 200. Per message it was 200.
        assert!(aggregator.work.publishes <= 2, "{:?}", aggregator.work);
        assert_eq!(aggregator.work.reconciliations, 0, "{:?}", aggregator.work);
    }

    #[tokio::test]
    async fn publishes_via_watch_on_report() {
        let net = InMemoryReportingNetwork::new();
        let worker_transport = net.register(addr(1)).await;
        let council_transport = net.register(addr(2)).await;
        let shutdown = CancellationToken::new();

        let (mut aggregator, mut watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            None,
            None,
            None,
        );

        let handle = tokio::spawn(async move { aggregator.run().await });

        // Initially empty
        assert!(watch_rx.borrow().reports.is_empty());

        // Send a report
        worker_transport
            .send(addr(2), &ReportingMessage::Report(report("w1")))
            .await
            .unwrap();

        // Watch should update
        tokio::time::timeout(WATCH_HANG_GUARD, watch_rx.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(watch_rx.borrow().reports.len(), 1);

        shutdown.cancel();
        let _ = handle.await;
    }

    #[tokio::test(start_paused = true)]
    async fn marks_stale_by_receive_time() {
        let net = InMemoryReportingNetwork::new();
        let council_transport = net.register(addr(1)).await;
        let shutdown = CancellationToken::new();

        let (mut aggregator, _watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            None,
            None,
            None,
        );

        aggregator.insert_local_report(report("old-node"));

        // Not stale immediately after receipt.
        assert!(aggregator.build_aggregated_state().stale_nodes.is_empty());

        // 31 seconds of receive-side silence (timeout is 30s) makes it stale.
        tokio::time::advance(Duration::from_secs(31)).await;
        let state = aggregator.build_aggregated_state();
        assert!(state.stale_nodes.contains(&NodeId::new("old-node")));
    }

    #[tokio::test(start_paused = true)]
    async fn stale_capability_is_withdrawn_fail_closed() {
        let net = InMemoryReportingNetwork::new();
        let council_transport = net.register(addr(1)).await;
        let shutdown = CancellationToken::new();

        let (mut aggregator, _watch_rx) =
            ReportAggregator::new(council_transport, test_config(), shutdown, None, None, None);
        aggregator.store_capability(capability("guarded"));
        assert!(
            aggregator
                .build_aggregated_state()
                .capabilities
                .contains_key(&NodeId::new("guarded"))
        );

        tokio::time::advance(Duration::from_secs(31)).await;
        assert!(
            aggregator.build_aggregated_state().capabilities.is_empty(),
            "a stale hook report must never keep admitting protected workloads"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stale_readiness_is_withdrawn_fail_closed() {
        let net = InMemoryReportingNetwork::new();
        let council_transport = net.register(addr(1)).await;
        let shutdown = CancellationToken::new();
        let (mut aggregator, _watch_rx) =
            ReportAggregator::new(council_transport, test_config(), shutdown, None, None, None);
        aggregator.store_readiness(readiness("ready-node"));
        assert!(
            aggregator
                .build_aggregated_state()
                .readiness
                .contains_key(&NodeId::new("ready-node"))
        );

        tokio::time::advance(Duration::from_secs(31)).await;
        assert!(aggregator.build_aggregated_state().readiness.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn future_dated_report_does_not_outlive_its_receive_window() {
        // CP5: a sender with a wall clock a year ahead used to stay
        // "fresh" forever. Freshness must come from receive time.
        let net = InMemoryReportingNetwork::new();
        let council_transport = net.register(addr(1)).await;
        let shutdown = CancellationToken::new();

        let (mut aggregator, _watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            None,
            None,
            None,
        );

        let mut future = report("skewed");
        future.timestamp = SystemTime::now() + Duration::from_secs(365 * 24 * 3600);
        aggregator.insert_local_report(future);

        tokio::time::advance(Duration::from_secs(31)).await;
        let state = aggregator.build_aggregated_state();
        assert!(
            state.stale_nodes.contains(&NodeId::new("skewed")),
            "a future-dated report must go stale on receive time"
        );

        // And past the eviction bound (3 stale windows) it disappears.
        tokio::time::advance(Duration::from_secs(60)).await;
        aggregator.evict_expired(Duration::from_secs(30));
        assert_eq!(aggregator.report_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn past_dated_report_is_fresh_when_just_received() {
        // The mirror case: a sender with a slow clock must not be
        // instantly stale.
        let net = InMemoryReportingNetwork::new();
        let council_transport = net.register(addr(1)).await;
        let shutdown = CancellationToken::new();

        let (mut aggregator, _watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            None,
            None,
            None,
        );

        let mut old = report("slow-clock");
        old.timestamp = SystemTime::now() - Duration::from_secs(3600);
        aggregator.insert_local_report(old);
        assert!(aggregator.build_aggregated_state().stale_nodes.is_empty());
    }

    #[tokio::test]
    async fn epoch_bump_invalidates_previous_reports() {
        // CP5: a new leader's aggregator must not present pre-failover
        // reports as current-epoch truth.
        let net = InMemoryReportingNetwork::new();
        let council_transport = net.register(addr(1)).await;
        let shutdown = CancellationToken::new();
        let (epoch_tx, epoch_rx) = watch::channel(3u64);

        let (mut aggregator, _watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            None,
            Some(epoch_rx),
            None,
        );

        aggregator.insert_local_report(report("w1"));
        assert_eq!(aggregator.build_aggregated_state().reports.len(), 1);

        // Leadership change: term 3 → 4. The old report no longer counts.
        epoch_tx.send(4).unwrap();
        assert!(aggregator.build_aggregated_state().reports.is_empty());

        // A fresh report under the new epoch counts again.
        aggregator.insert_local_report(report("w1"));
        assert_eq!(aggregator.build_aggregated_state().reports.len(), 1);
    }

    #[tokio::test]
    async fn evicts_reports_for_departed_members() {
        let net = InMemoryReportingNetwork::new();
        let council_transport = net.register(addr(1)).await;
        let shutdown = CancellationToken::new();
        let (membership_tx, membership_rx) = watch::channel(vec![member("w1"), member("w2")]);

        let (mut aggregator, mut watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            None,
            None,
            Some(membership_rx),
        );
        aggregator.insert_local_report(report("w1"));
        aggregator.insert_local_report(report("w2"));

        let handle = tokio::spawn(async move { aggregator.run().await });

        // w2 dies: gossip drops it from the active snapshot.
        membership_tx.send(vec![member("w1")]).unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            tokio::time::timeout_at(deadline, watch_rx.changed())
                .await
                .expect("timed out waiting for eviction")
                .unwrap();
            if !watch_rx.borrow().reports.contains_key(&NodeId::new("w2")) {
                break;
            }
        }
        assert!(watch_rx.borrow().reports.contains_key(&NodeId::new("w1")));

        shutdown.cancel();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn empty_membership_snapshot_evicts_nothing() {
        let net = InMemoryReportingNetwork::new();
        let council_transport = net.register(addr(1)).await;
        let shutdown = CancellationToken::new();
        let (_membership_tx, membership_rx) = watch::channel(Vec::new());

        let (mut aggregator, _watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            None,
            None,
            Some(membership_rx),
        );
        aggregator.insert_local_report(report("w1"));
        assert!(!aggregator.evict_departed());
        assert_eq!(aggregator.report_count(), 1);
    }

    #[tokio::test]
    async fn handles_multiple_workers() {
        let net = InMemoryReportingNetwork::new();
        let w1 = net.register(addr(1)).await;
        let w2 = net.register(addr(2)).await;
        let w3 = net.register(addr(3)).await;
        let w4 = net.register(addr(4)).await;
        let w5 = net.register(addr(5)).await;
        let council_transport = net.register(addr(10)).await;
        let shutdown = CancellationToken::new();

        let (mut aggregator, mut watch_rx) = ReportAggregator::new(
            council_transport,
            test_config(),
            shutdown.clone(),
            None,
            None,
            None,
        );

        // Send reports from 5 workers
        for (i, w) in [&w1, &w2, &w3, &w4, &w5].iter().enumerate() {
            w.send(
                addr(10),
                &ReportingMessage::Report(report(&format!("w{}", i + 1))),
            )
            .await
            .unwrap();
        }

        let handle = tokio::spawn(async move { aggregator.run().await });

        // Wait until all 5 reports have been received. The watch channel
        // coalesces updates, so we can't count individual `changed()` calls.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            tokio::time::timeout_at(deadline, watch_rx.changed())
                .await
                .expect("timed out waiting for 5 reports")
                .unwrap();
            if watch_rx.borrow().reports.len() == 5 {
                break;
            }
        }

        assert_eq!(watch_rx.borrow().reports.len(), 5);

        shutdown.cancel();
        let _ = handle.await;
    }
    #[tokio::test(start_paused = true)]
    async fn audit_expired_and_missing_reports_remain_stale_after_eviction() {
        let net = InMemoryReportingNetwork::new();
        let (_members, membership) = watch::channel(vec![member("reported"), member("missing")]);
        let (epoch, epoch_rx) = watch::channel(1);
        let (mut aggregator, _view) = ReportAggregator::new(
            net.register(addr(2)).await,
            test_config(),
            CancellationToken::new(),
            None,
            Some(epoch_rx),
            Some(membership),
        );
        aggregator.store_report(report("reported"));
        aggregator.publish();
        assert!(aggregator.build_aggregated_state().stale_nodes.is_empty());
        tokio::time::advance(Duration::from_secs(91)).await;
        aggregator.evict_expired(Duration::from_secs(30));
        let expired = aggregator.build_aggregated_state();
        assert!(expired.reports.is_empty());
        for name in ["reported", "missing"] {
            assert!(expired.stale_nodes.contains(&NodeId::new(name)));
        }
        aggregator.store_report(report("reported"));
        assert!(
            !aggregator
                .build_aggregated_state()
                .stale_nodes
                .contains(&NodeId::new("reported"))
        );
        epoch.send(2).unwrap();
        aggregator.publish();
        assert!(aggregator.build_aggregated_state().stale_nodes.is_empty());
        tokio::time::advance(Duration::from_secs(31)).await;
        assert_eq!(aggregator.build_aggregated_state().stale_nodes.len(), 2);
    }

    /// Review of #3363: what the failover's fencing check reads. A fresh
    /// leader and a node that joins late each get the report timeout to
    /// send a capability report before it's overdue; a node whose state
    /// reports arrive but whose capability reports don't is overdue all
    /// the same.
    #[tokio::test(start_paused = true)]
    async fn capability_reports_are_overdue_only_past_their_deadline() {
        use crate::standby::failover::{TargetFencing, fencing_map};
        let net = InMemoryReportingNetwork::new();
        let (members_tx, membership) = watch::channel(vec![member("early"), member("fences")]);
        let (epoch, epoch_rx) = watch::channel(1);
        let (mut aggregator, _view) = ReportAggregator::new(
            net.register(addr(2)).await,
            test_config(),
            CancellationToken::new(),
            None,
            Some(epoch_rx),
            Some(membership),
        );
        let fencing = |aggregator: &ReportAggregator<_>, node: &str| {
            let known = fencing_map(&aggregator.build_aggregated_state(), Instant::now());
            TargetFencing::of(&known, &NodeId::new(node))
        };
        aggregator.publish();
        tokio::time::advance(Duration::from_secs(10)).await;
        members_tx
            .send(vec![member("early"), member("fences"), member("late")])
            .unwrap();
        aggregator.refresh_report_deadlines(true);
        tokio::time::advance(Duration::from_secs(15)).await;
        // 25 s into the term: nobody is overdue yet.
        for node in ["early", "late"] {
            assert_eq!(fencing(&aggregator, node), TargetFencing::NotReportedYet);
        }
        tokio::time::advance(Duration::from_secs(10)).await;
        // 35 s: `early` is 5 s past its deadline though its state reports
        // arrive; `late` joined at 10 s and has 5 s left; `fences` keeps
        // reporting.
        aggregator.store_report(report("early"));
        let mut fences = capability("fences");
        fences.capabilities.writer_lease = true;
        aggregator.store_capability(fences);
        assert_eq!(
            fencing(&aggregator, "early"),
            TargetFencing::Overdue { overdue_secs: 5 }
        );
        assert_eq!(fencing(&aggregator, "late"), TargetFencing::NotReportedYet);
        assert_eq!(fencing(&aggregator, "fences"), TargetFencing::Fences);
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(
            fencing(&aggregator, "late"),
            TargetFencing::Overdue { overdue_secs: 5 }
        );
        // A new leader starts every deadline again.
        epoch.send(2).unwrap();
        aggregator.publish();
        for node in ["early", "late", "fences"] {
            assert_eq!(fencing(&aggregator, node), TargetFencing::NotReportedYet);
        }
        tokio::time::advance(Duration::from_secs(31)).await;
        assert_eq!(
            fencing(&aggregator, "early"),
            TargetFencing::Overdue { overdue_secs: 1 }
        );
    }

    /// #702: the leader counts a stale node's grace from when it went
    /// stale: its last report plus the stale timeout, or for a member this
    /// epoch never heard from, when the epoch started listening.
    #[tokio::test(start_paused = true)]
    async fn the_state_says_when_each_report_arrived() {
        let net = InMemoryReportingNetwork::new();
        let (mut aggregator, _view) = ReportAggregator::new(
            net.register(addr(3)).await,
            test_config(),
            CancellationToken::new(),
            None,
            None,
            None,
        );
        aggregator.insert_local_report(report("first"));
        let first = Instant::now();
        tokio::time::advance(Duration::from_secs(5)).await;
        aggregator.insert_local_report(report("second"));
        let second = Instant::now();

        let received = aggregator.build_aggregated_state().received_at;

        assert_eq!(
            received,
            HashMap::from([
                (NodeId::new("first"), first),
                (NodeId::new("second"), second),
            ])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_node_says_when_it_went_stale() {
        let net = InMemoryReportingNetwork::new();
        let (_members, membership) = watch::channel(vec![member("reported"), member("silent")]);
        let (_epoch, epoch_rx) = watch::channel(1);
        let (mut aggregator, _view) = ReportAggregator::new(
            net.register(addr(2)).await,
            test_config(),
            CancellationToken::new(),
            None,
            Some(epoch_rx),
            Some(membership),
        );
        let listening = Instant::now();
        aggregator.publish();
        tokio::time::advance(Duration::from_secs(10)).await;
        let reported = Instant::now();
        aggregator.store_report(report("reported"));
        assert!(aggregator.build_aggregated_state().stale_since.is_empty());

        tokio::time::advance(Duration::from_secs(45)).await;
        let state = aggregator.build_aggregated_state();

        let timeout = Duration::from_secs(30);
        assert_eq!(
            state.stale_since.get(&NodeId::new("reported")),
            Some(&(reported + timeout))
        );
        assert_eq!(
            state.stale_since.get(&NodeId::new("silent")),
            Some(&(listening + timeout))
        );
    }

    fn running(name: &str, generation: &str, health: ReportHealthStatus) -> RunningApp {
        RunningApp {
            execution: Some(crate::grill::RuntimeExecution {
                instance_id: crate::grill::InstanceId(format!("default__{name}-0-{generation}")),
                generation: crate::grill::RuntimeGeneration::process(generation),
            }),
            app_name: name.to_string(),
            namespace: "default".to_string(),
            instance_id: 0,
            image: "web:v1".to_string(),
            port: Some(30_000),
            health_status: health,
            uptime: Duration::from_secs(1),
            resource_usage: Default::default(),
        }
    }

    /// Store `reports` of one node in turn, and say which brought news.
    async fn news_of(reports: Vec<StateReport>) -> Vec<bool> {
        let net = InMemoryReportingNetwork::new();
        let transport = net.register(addr(1)).await;
        let (mut aggregator, rx) = ReportAggregator::new(
            transport,
            test_config(),
            CancellationToken::new(),
            None,
            None,
            None,
        );
        reports
            .into_iter()
            .map(|report| {
                let before = rx.borrow().news;
                aggregator.insert_local_report(report);
                let after = rx.borrow().news;
                after > before
            })
            .collect()
    }

    fn with(apps: Vec<RunningApp>) -> StateReport {
        StateReport {
            running_apps: apps,
            ..report("w1")
        }
    }

    #[tokio::test]
    async fn an_instance_that_serves_or_stops_being_healthy_is_news_once() {
        use ReportHealthStatus::{Healthy, Starting, Unhealthy};
        let web = |health| with(vec![running("web", "g1", health)]);
        let sick = |failures| {
            web(Unhealthy {
                consecutive_failures: failures,
            })
        };
        assert_eq!(
            news_of(vec![
                with(vec![]),
                web(Starting),
                web(Healthy),
                web(Healthy),
                sick(3),
                sick(4),
                web(Healthy),
                with(vec![]),
            ])
            .await,
            [false, false, true, false, true, false, true, false]
        );
    }

    /// A replacement takes over the old instance's index.
    #[tokio::test]
    async fn a_replacement_under_the_same_index_is_news() {
        let web = |generation| {
            with(vec![running(
                "web",
                generation,
                ReportHealthStatus::Healthy,
            )])
        };
        assert_eq!(
            news_of(vec![with(vec![]), web("g1"), web("g2")]).await,
            [false, true, true]
        );
    }

    #[tokio::test]
    async fn a_finished_deploy_is_news_and_a_started_one_is_not() {
        let converged = |fingerprints: &[&str]| StateReport {
            rollouts: fingerprints
                .iter()
                .map(|fingerprint| RolloutReport {
                    app_name: "web".to_string(),
                    namespace: "default".to_string(),
                    fingerprint: fingerprint.to_string(),
                })
                .collect(),
            ..report("w1")
        };
        assert_eq!(
            news_of(vec![
                converged(&["v1"]),
                converged(&[]),
                converged(&["v2"]),
                converged(&["v2"]),
            ])
            .await,
            [false, false, true, false]
        );
    }

    /// A new leader hears of everything at once, and its learning period
    /// has its own clock: the tick takes those.
    #[tokio::test]
    async fn the_first_report_of_a_node_in_an_epoch_is_not_news() {
        let net = InMemoryReportingNetwork::new();
        let transport = net.register(addr(1)).await;
        let (epoch_tx, epoch_rx) = watch::channel(1);
        let (mut aggregator, rx) = ReportAggregator::new(
            transport,
            test_config(),
            CancellationToken::new(),
            None,
            Some(epoch_rx),
            None,
        );
        aggregator.insert_local_report(with(vec![]));
        epoch_tx.send(2).unwrap();
        aggregator.insert_local_report(with(vec![running(
            "web",
            "g1",
            ReportHealthStatus::Healthy,
        )]));
        assert_eq!(rx.borrow().news, 0);
    }
}
