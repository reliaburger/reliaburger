//! Start the cluster runtime and assemble a [`ClusterHandle`].
//!
//! Wires the gossip layer (real UDP, join-by-address), the Raft council (real
//! TCP RPC, bootstrap, and a selection loop that grows the council from gossip
//! membership), and the reporting tree (flat star: every node reports its
//! state to the current leader, whose aggregator collects the cluster view).
//! A node started this way gossips, runs Raft, and — once it's the leader —
//! admits other gossiped nodes to the council up to the size cap.
//!
//! The reporting topology is a deliberate MVP: a flat star to the leader. The
//! canonical consistent-hash tree (workers → council member → leader, with
//! multi-level aggregation) is a follow-up; it can replace the star without
//! changing this interface.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::bun::agent::ClusterHandle;
use crate::cluster::identity;
use crate::config::node::ReportingTreeSection;
use crate::council::handover::{HANDOVER_HOLD, pressured_voter_holds};
use crate::council::network::{TcpRaftNetworkFactory, serve_raft_rpc_with_admission};
use crate::council::node::CouncilNode;
use crate::council::selection::{
    CandidateCache, CouncilAction, CouncilObservation, CouncilSelectionConfig, HealthTracker,
    ObservedMember, plan_council_action,
};
use crate::council::state_machine::CouncilStateMachine;
use crate::council::types::{CouncilConfig, CouncilNodeInfo};
use crate::meat::types::NodeId;
use crate::mustard::config::GossipConfig;
use crate::mustard::directory::NodeDirectory;
use crate::mustard::membership::MembershipSnapshot;
use crate::mustard::message::LeaderHint;
use crate::mustard::protocol::MustardNode;
use crate::mustard::state::NodeState;
use crate::mustard::transport::UdpMustardTransport;
use crate::reporting::aggregator::{AggregatedState, ReportAggregator};
use crate::reporting::transport::{TcpReportingSender, TcpReportingTransport};
use crate::reporting::worker::ReportWorker;

/// How often the leader reconciles the council against gossip membership.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(2);

/// Upper bound on a single reconciler membership operation. A peer whose Raft
/// port is unreachable must not block the reconciler forever — on timeout we
/// log and retry on the next tick.
///
/// An operation is a fixed number of commits: the guard no-op, then one
/// membership entry (adding or removing a learner) or two (the joint and
/// uniform steps of a voter change). With a log store that takes 20 ms per
/// entry, the guard no-op took 46 ms, adding a learner 90 ms and a promotion
/// 147 ms, so five seconds leaves room for a busy leader's apply queue. A new learner's catch-up, which grows with its log gap, is not part
/// of any operation: it runs between ticks, and the planner promotes the
/// learner only once it's caught up (#779).
const RECONCILE_OP_TIMEOUT: Duration = Duration::from_secs(5);

/// Owns resources that must outlive `start()` for the cluster to keep
/// working, and exposes the local reporting aggregator's view. The spawned
/// tasks stop when the shared `CancellationToken` is cancelled.
pub struct ClusterRuntime {
    /// Fresh peer acknowledgement from this process, never restored membership.
    pub gossip_rejoined_rx: watch::Receiver<bool>,
    /// This node's reporting aggregator view. Only meaningful on the leader
    /// (the flat-star topology has every node report to the leader), where it
    /// holds the latest state report from every node.
    pub aggregated_rx: watch::Receiver<AggregatedState>,
    /// Rollup store fed by the aggregator from incoming `MetricsRollup`
    /// messages. Only populated on the leader (same flat-star rule);
    /// the API serves `/v1/metrics/cluster` from it.
    pub rollup_store: Arc<tokio::sync::RwLock<crate::mayo::rollup_store::RollupStore>>,
    /// The gossip-learned control-plane directory: per-node advertised
    /// endpoints and the best leader hint. This is what lets non-voters
    /// find the leader (Phase 12b.2, H1).
    pub directory_rx: watch::Receiver<NodeDirectory>,
    /// Every gossip member, Dead and Left ones included until they are
    /// reaped. For reporting on the cluster only: placement, the council and
    /// the registry read the live-only `ClusterHandle::membership_rx`.
    pub roster_rx: watch::Receiver<Vec<MembershipSnapshot>>,
    /// This node's gossip counters: updates received and the last
    /// membership change, read by `GET /v1/cluster/summary`.
    pub gossip_stats: crate::mustard::stats::GossipStats,
    /// This node's council backup loop state (#2016), served by
    /// `GET /v1/diagnostics` for `relish wtf`.
    pub backup_rx: watch::Receiver<crate::council::backup::BackupStatus>,
    /// The council this node expects while it has none of its own (#2397),
    /// kept current by the runtime. A seatless node's security-view fetch
    /// asks only its voters (#2406).
    pub expected_council: crate::council::admission::ExpectedCouncil,
    /// The council's clean stop, which Bun waits for before it exits (#3017).
    pub council_stop: CouncilStop,
}

/// Configuration for starting the cluster runtime, derived from node config.
pub struct ClusterParams {
    /// This node's gossip name.
    pub node_name: String,
    /// Address to bind gossip on and advertise (ip:gossip_port).
    pub gossip_addr: SocketAddr,
    /// Port for the Raft RPC server (same IP as gossip).
    pub raft_port: u16,
    /// Port for the reporting-tree transport (same IP as gossip).
    pub reporting_port: u16,
    /// Port the HTTP API listens on (same IP as gossip). Advertised via the
    /// gossip directory so peers stop deriving it by offset arithmetic.
    pub api_port: u16,
    /// Reporting-tree timing config.
    pub reporting_config: ReportingTreeSection,
    /// Seed addresses to join (other nodes' gossip endpoints). Empty for the
    /// first/bootstrap node.
    pub seeds: Vec<SocketAddr>,
    /// Master secret for unwrapping CA keys during council operations.
    pub wrapping_ikm: Option<[u8; 32]>,
    /// Initial `SecurityState` to seed into Raft on a fresh bootstrap. Only the
    /// bootstrap node sets this; it replicates to everyone else through Raft.
    pub bootstrap_security_state: Option<Box<crate::sesame::types::SecurityState>>,
    /// How many voters the council grows to (`[cluster] council_size`).
    /// Like the security state, only the bootstrap node commits it, once,
    /// and it reaches every other node through Raft.
    pub bootstrap_council_size: Option<crate::council::CouncilSize>,
    /// Node data directory; the durable Raft log/snapshot live under `{data_dir}/raft/`.
    pub data_dir: std::path::PathBuf,
    /// Local Mayo metrics store. When set, a `RollupWorker` pushes
    /// per-node rollups to the leader on `rollup_interval`.
    pub mayo: Option<Arc<tokio::sync::RwLock<crate::mayo::store::MayoStore>>>,
    /// How often the rollup worker pushes (from `[metrics] rollup_interval_secs`).
    pub rollup_interval: Duration,
    /// This node's mTLS identity. When set, the Raft RPC listener requires
    /// client certificates and peers are dialled over mTLS. `None` keeps the
    /// internal transports plaintext (the caller enforces `require_mtls`).
    pub identity: Option<crate::sesame::credentials::LiveNodeIdentity>,
    /// Encrypted external council backup (`[cluster.backup]`, 12b.2 D21/CP12).
    /// The leader-only export loop runs when `url` is set and a master key is
    /// available to seal with.
    pub backup: crate::council::backup::BackupConfig,
    /// This node's placement labels (`[node] labels` in node.toml).
    /// Advertised (bounded) via the gossip directory so remote members can
    /// filter on them and zone-aware council selection has real input (CP7).
    pub labels: std::collections::BTreeMap<String, String>,
    /// This node's own sustained-disk-pressure verdict (12b.2 T3). The bun
    /// disk-pressure loop publishes `true` once the node's disk has been over
    /// its threshold for the hold-down window; the runtime advertises the bit
    /// over gossip so the leader's reconciler resigns and replaces this voter.
    /// `None` (single-node / no disk-pressure loop) advertises "healthy".
    pub self_disk_pressured_rx: Option<watch::Receiver<bool>>,
    /// The kinds of job this node runs (#788), published by Bun once its
    /// task executor exists and advertised over gossip so the leader can
    /// refuse a run no live node could take at submission. `None`
    /// advertises nothing, and the leader leaves this node's runs to its
    /// tick.
    pub job_capabilities_rx:
        Option<watch::Receiver<Option<crate::meat::job_capability::JobCapabilities>>>,
    /// Process-wide critical-subsystem evidence owned by Bun.
    pub readiness: Option<crate::bun::readiness::ReadinessTracker>,
    /// How long a restarted voter listens for its peers' recovery epochs
    /// after gossip has synced, unless every persisted peer advertises
    /// sooner (`[cluster] recovery_probe_window_secs`, #694). `None` uses
    /// two anti-entropy intervals.
    pub recovery_probe_window: Option<Duration>,
    /// Most voters the council reconciler seats. `None` uses the default
    /// of up to seven. Bun always leaves it unset; the hollow-node harness
    /// holds its council at three while hundreds of hollow nodes join, so
    /// none of them becomes a voter (#1401).
    pub council_size_cap: Option<usize>,
}

/// Open and validate the durable Raft stores under `raft_dir`.
///
/// This is the startup gate for consensus persistence (CP3). Everything
/// suspicious is fatal here, before Raft starts: an unreadable log store is
/// an error rather than "fresh" (re-bootstrapping would split-brain), a
/// present snapshot must pass its checksum and version check, and the
/// snapshot must cover everything the log has purged. Returns the log store,
/// whether the durable store is genuinely fresh (drives the bootstrap
/// guard), and the loaded state machine.
///
/// `log_encryption_key` is the cluster master key (`wrapping_ikm`); when
/// present the Raft log is encrypted at rest with it. `None` keeps the log
/// plaintext (keyless / dev clusters). A log written under one mode still
/// opens under the other — the store detects each value's format on read — so
/// this never turns a populated store into a "fresh" one (CP3).
pub async fn open_raft_storage(
    raft_dir: &std::path::Path,
    log_encryption_key: Option<Vec<u8>>,
) -> std::io::Result<(
    crate::council::durable_log::DurableLogStore,
    bool,
    CouncilStateMachine,
)> {
    // BLOCKING-OK: opening the Raft stores at startup, before any workload runs
    let _opening_guard = crate::council::recovery_storage::lock(raft_dir)?;
    // BLOCKING-OK: opening the Raft stores at startup, before any workload runs
    crate::council::recovery_storage::finish_pending(raft_dir)?;
    // BLOCKING-OK: opening the Raft stores at startup, before any workload runs; the redb open below blocks the same way
    std::fs::create_dir_all(raft_dir)?;
    let log_path = raft_dir.join("log.redb");
    let log_store =
        crate::council::durable_log::DurableLogStore::open_with_key(&log_path, log_encryption_key)
            .map_err(|e| std::io::Error::other(format!("raft log store open failed: {e}")))?;
    let store_fresh = log_store.is_fresh().map_err(|e| {
        std::io::Error::other(format!(
            "raft log store at {} is unreadable, refusing to treat it as fresh: {e}",
            log_path.display()
        ))
    })?;
    let snapshot_path = raft_dir.join("snapshot.redb");
    let snapshot_db = Arc::new(redb::Database::create(&snapshot_path).map_err(|e| {
        std::io::Error::other(format!(
            "raft snapshot store open failed at {}: {e}",
            snapshot_path.display()
        ))
    })?);
    let state_machine = CouncilStateMachine::with_store(snapshot_db).map_err(|e| {
        std::io::Error::other(format!(
            "raft snapshot store load failed at {}: {e}",
            snapshot_path.display()
        ))
    })?;
    crate::council::validate_purge_boundary(&log_store, &state_machine)
        .await
        .map_err(|e| {
            std::io::Error::other(format!(
                "raft storage validation failed at {}: {e}",
                raft_dir.display()
            ))
        })?;
    Ok((log_store, store_fresh, state_machine))
}

/// Start gossip + the Raft council and return a `ClusterHandle` plus a
/// `ClusterRuntime` holding resources that must stay alive.
pub async fn start(
    params: ClusterParams,
    shutdown: CancellationToken,
) -> std::io::Result<(ClusterHandle, ClusterRuntime)> {
    // A failed startup must release every subsystem already launched.
    let startup_guard = shutdown.clone().drop_guard();
    let readiness = params.readiness.clone();
    let supervision = TaskSupervision {
        shutdown: shutdown.clone(),
        readiness: readiness.clone(),
    };
    if let Some(evidence) = &readiness {
        for name in [
            "cluster:gossip",
            "cluster:raft-rpc",
            "cluster:report-aggregator",
            "cluster:report-worker",
            "cluster:leader-hint",
            "cluster:leader-target",
        ] {
            evidence.register(name, true).await;
        }
        if params.mayo.is_some() {
            evidence.register("cluster:rollup-worker", true).await;
        }
    }
    // --- Gossip ---
    let node_gate = crate::smoker::node_fault::NodeTransportGate::new();
    // Authenticate gossip datagrams with an HMAC keyed by the shared master
    // secret (every node derives the same key). Nodes without a master key
    // (single-node / pre-security) get None and gossip in the clear as before.
    let gossip_key = params
        .wrapping_ikm
        .as_ref()
        .map(crate::sesame::mtls::gossip_hmac::derive_gossip_key);
    let transport = UdpMustardTransport::bind(params.gossip_addr)
        .await
        .map_err(|error| {
            // Keep the OS error's kind: a taken port is `AddrInUse`, as a
            // Raft bind failure already is.
            let kind = match &error {
                crate::mustard::MustardError::BindFailed { error, .. } => error.kind(),
                _ => std::io::ErrorKind::Other,
            };
            std::io::Error::new(kind, format!("gossip bind failed: {error}"))
        })?
        .with_key(gossip_key)
        .with_node_gate(node_gate.clone());
    // Grab the gossip blocklist before the transport moves into the
    // node — chaos partitions populate it to silently drop datagrams.
    let gossip_blocklist = transport.blocklist();

    let gossip_config = GossipConfig::default();
    let mut node = MustardNode::new(
        NodeId::new(&params.node_name),
        params.gossip_addr,
        gossip_config.clone(),
        transport,
    );
    node.set_node_gate(node_gate.clone());
    node.set_seeds(params.seeds.clone());

    let (membership_tx, membership_rx) = watch::channel::<Vec<MembershipSnapshot>>(Vec::new());
    node.set_membership_watch(membership_tx);
    let (roster_tx, roster_rx) = watch::channel::<Vec<MembershipSnapshot>>(Vec::new());
    node.set_roster_watch(roster_tx);
    let (rejoin_tx, gossip_rejoined_rx) = watch::channel(false);
    node.set_rejoin_watch(rejoin_tx);
    let (gossip_synced_tx, gossip_synced_rx) = watch::channel(false);
    node.set_synced_watch(gossip_synced_tx.clone());

    // Control-plane directory (12b.2): every datagram this node sends
    // advertises its API and reporting endpoints, plus the best leader hint
    // it knows. Received extensions accumulate into `directory_rx`, which is
    // how nodes OUTSIDE the Raft voter set learn who leads and where — local
    // Raft metrics only carry that for voters. The hint channel is fed by
    // the publisher task below once the council exists.
    node.set_advertised_endpoints(
        params.api_port,
        params.reporting_port,
        params.labels.clone(),
    );
    let (leader_hint_tx, leader_hint_rx) = watch::channel::<Option<LeaderHint>>(None);
    node.set_leader_hint_watch(leader_hint_rx);
    // Council roles (voter set + leader by name) derived from Raft metrics, so
    // the gossip `is_council`/`is_leader` flags are correct. The receiver is
    // wired in now (before the node spawns); the publisher below feeds the
    // sender once metrics exist. Without it the flags stay `false`.
    let (council_roles_tx, council_roles_rx) =
        watch::channel(crate::mustard::membership::CouncilRoles::default());
    node.set_council_roles_watch(council_roles_rx);
    // Disk-pressure resignation signal (12b.2 T3): the bun disk-pressure loop
    // publishes this node's own verdict, and gossip advertises it so the leader
    // learns which OTHER voters are pressured. Without a producer we advertise a
    // constant "healthy", the pre-theme behaviour.
    if let Some(rx) = params.self_disk_pressured_rx.clone() {
        node.set_disk_pressured_watch(rx);
    }
    if let Some(rx) = params.job_capabilities_rx.clone() {
        node.set_job_capabilities_watch(rx);
    }
    let (directory_tx, directory_rx) = watch::channel(NodeDirectory::default());
    node.set_directory_watch(directory_tx);
    let gossip_stats = node.stats();
    // The gossip node is spawned *after* the council is built, so a restarted
    // node can seed gossip from its restored Raft membership (see below).

    // --- Raft council ---
    // Every clustered node runs a CouncilNode and a Raft RPC server so the
    // leader can admit it without a separate handshake. The first node (no
    // seeds) bootstraps itself; others wait to be added by the leader's
    // reconciler. Workers beyond the size cap simply never become voters.
    let raft_id = identity::raft_id_from_name(&params.node_name);
    let raft_addr = SocketAddr::new(params.gossip_addr.ip(), params.raft_port);
    let self_info = CouncilNodeInfo {
        addr: raft_addr,
        name: params.node_name.clone(),
    };
    // Raft port relative to gossip port; used to derive each peer's Raft
    // address from its advertised gossip address (see identity::council_info).
    let port_offset = params.raft_port as i32 - params.gossip_addr.port() as i32;

    // Durable Raft storage: the log/vote (log.redb) and the state-machine
    // snapshot (snapshot.redb) live under {data_dir}/raft/ so the node
    // remembers its vote/log across restarts (Raft safety) instead of forming a
    // fresh cluster. `store_fresh` drives the bootstrap guard below.
    let raft_dir = params.data_dir.join("raft");
    // Encrypt the Raft log at rest with the cluster master key when one is
    // available; keyless clusters keep writing plaintext.
    let log_encryption_key = params.wrapping_ikm.map(|k| k.to_vec());
    let (log_store, store_fresh, state_machine) =
        open_raft_storage(&raft_dir, log_encryption_key).await?;

    // Build the shared CRL handle (seeded from the bootstrap security state
    // if present) and, when this node has an identity, the mTLS acceptor and
    // connector for the internal transports. bun's security refresh ticker
    // updates `crl_handle` as `RevokeCertificate` entries replicate.
    let crl_handle = crate::sesame::mtls::CrlHandle::new(
        params
            .bootstrap_security_state
            .as_ref()
            .map(|s| s.crl.clone())
            .unwrap_or_default(),
    );
    // The Raft acceptor (server side) and a node-id-bound dial material for
    // the factory (PKI3). Reporting still dials by address, so it keeps the
    // unbound connector below.
    let (raft_acceptor, raft_connector, raft_tls_material) = match &params.identity {
        Some(identity) => {
            let server =
                crate::sesame::mtls::build_live_mtls_server_config(identity, crl_handle.clone())
                    .map_err(|e| std::io::Error::other(format!("mTLS server config: {e}")))?;
            let client = crate::sesame::mtls::build_live_mtls_client_config(
                identity,
                crl_handle.clone(),
                None,
            )
            .map_err(|e| std::io::Error::other(format!("mTLS client config: {e}")))?;
            let material =
                crate::council::network::RaftTlsMaterial::new(identity.clone(), crl_handle.clone());
            (
                Some(tokio_rustls::TlsAcceptor::from(server)),
                Some(tokio_rustls::TlsConnector::from(client)),
                Some(material),
            )
        }
        None => (None, None, None),
    };

    // Bootstrap ONLY a genuinely new cluster: no seeds AND a fresh durable
    // store. A restarted seed node has a populated store, so it resumes its
    // existing cluster from durable state instead of re-initialising into a
    // fresh single-node cluster (which would elect itself a second leader —
    // the split-brain bug this stage fixes). The one other fresh store that
    // bootstraps is a survivor `relish council recover` just stamped (#429):
    // it must re-form its council even when its config still lists join
    // seeds. Only an offline recovery snapshot counts (an epoch, but no log
    // position or membership); a joiner holding an installed snapshot from
    // the recovered council must never start a council of its own.
    let snapshot_claim = state_machine
        .read_desired(|state| crate::council::types::RecoveryClaim {
            epoch: state.recovery_epoch,
            id: state.recovery_id,
        })
        .await;
    let recovered_bootstrap = state_machine.recovered_bootstrap_pending().await;
    let restored_security = state_machine
        .read_desired(|state| state.security_state.is_initialised())
        .await;
    let bootstrapping = store_fresh && (params.seeds.is_empty() || recovered_bootstrap);

    // The recovery fence (C5, #424): this node's epoch claim, stamped on
    // every Raft RPC and enforced in both directions. A node holding Raft
    // state starts probing (no Raft until gossip shows its peers' epochs); a
    // fresh joiner claims nothing and adopts the epoch of the council that
    // admits it.
    let fence = crate::council::fence::RecoveryFence::load(
        &raft_dir,
        snapshot_claim,
        !store_fresh,
        bootstrapping,
    )
    .await?;
    let factory = match raft_tls_material {
        Some(material) => TcpRaftNetworkFactory::new_tls_bound(raft_id, material),
        None => TcpRaftNetworkFactory::new(raft_id),
    }
    .with_fence(fence.clone())
    .with_node_gate(node_gate.clone());
    // Same for the Raft RPC blocklist — a partition must cut both the
    // gossip and Raft transports or SWIM half-detects the peer.
    let raft_blocklist = factory.blocklist();
    // The council membership check dials the voters this node knows with
    // the node's own identity, to ask about a leader it has never heard of.
    // While it has no council of its own it expects the one `relish join`
    // saved beside its identity (#2397).
    // BLOCKING-OK: one small file read once at startup, before any task runs on this worker
    let expected_council = match &params.identity {
        Some(identity) => crate::council::admission::ExpectedCouncil::load(identity.directory())
            .unwrap_or_else(|error| {
                crate::diag!(
                    "cluster: could not read the expected council in {} ({error}); this node \
                     takes Raft replication only once a voter it knows vouches for the leader",
                    identity.directory().display()
                );
                crate::council::admission::ExpectedCouncil::default()
            }),
        None => crate::council::admission::ExpectedCouncil::default(),
    };
    // BLOCKING-OK: one small file read once at startup, before any task runs on this worker
    let previous_council = crate::council::admission::load_previous_council(&raft_dir)
        .unwrap_or_else(|error| {
            crate::diag!(
                "cluster: could not read the voters this node's recovery replaced ({error}); \
                 gossip epoch claims are confirmed with its current voters only"
            );
            Default::default()
        });
    let raft_admission = crate::council::admission::RaftAdmission::new(factory.clone())
        .expecting(expected_council.clone())
        .remembering(previous_council);
    let committed_flusher = log_store.committed_flusher();
    let council = CouncilNode::new(
        raft_id,
        CouncilConfig::default(),
        factory,
        log_store,
        state_machine,
        params.wrapping_ikm,
    )
    .await
    .map_err(|e| std::io::Error::other(format!("council init failed: {e}")))?
    .with_recovery_fence(fence.clone());
    let council = Arc::new(council);
    node.set_recovery_fence_watch(fence.subscribe());
    let council_stop =
        spawn_council_stop(Arc::clone(&council), committed_flusher, shutdown.clone());

    // On a restart (a populated durable store), add the members of the
    // RESTORED Raft membership to the configured seeds. A restarted node with
    // no reachable seed otherwise comes up knowing no peers, so its perimeter
    // firewall keeps the cluster ports closed and it never reconverges: the
    // bootstrap node has no seeds (C3), and the others usually list only that
    // node, which may be dead (#3509). Probing the restored peers (gossip is
    // UDP, unfirewalled) reopens the firewall and lets Raft reconnect.
    // Only gossip sees these: `params.seeds` still decides who bootstraps.
    if !store_fresh {
        node.set_seeds(with_restored_peers(
            params.seeds.clone(),
            restored_members(council.raft()).await,
            raft_id,
            port_offset,
        ));
    }
    // A node with nobody to sync with (a single-voter council restarting
    // with no seeds) has had all the gossip it can get: its startup probe
    // window runs from now.
    if params.seeds.is_empty() && !node.has_seeds() {
        gossip_synced_tx.send_replace(true);
    }

    // Now start gossip.
    let gossip_shutdown = shutdown.clone();
    spawn_supervised("cluster:gossip", supervision.clone(), async move {
        node.run(gossip_shutdown).await;
    });

    let raft_listener = tokio::net::TcpListener::bind(raft_addr).await?;
    let raft = council.raft().clone();
    let rpc_contact = council.leader_contact();
    let rpc_shutdown = shutdown.clone();
    let rpc_acceptor = raft_acceptor.clone();
    let rpc_node_gate = node_gate.clone();
    let rpc_fence = fence.clone();
    // The listener re-checks each open connection's peer against the live
    // CRL before every request (#928).
    let rpc_crl = crl_handle.clone();
    // A council partition refuses the blocked peers' RPCs here as well as
    // sending none to them, or the leader keeps replicating to a
    // "partitioned" node over the connections it opens (#1810).
    let rpc_blocklist = raft_blocklist.clone();
    let expected_maintainer = raft_admission.clone();
    let fence_admission = raft_admission.clone();
    let expected_raft = council.raft().clone();
    let expected_shutdown = shutdown.clone();
    spawn_supervised(
        "cluster:expected-council",
        supervision.clone(),
        async move {
            expected_maintainer
                .maintain_expected_council(expected_raft, expected_shutdown)
                .await;
        },
    );
    spawn_supervised("cluster:raft-rpc", supervision.clone(), async move {
        serve_raft_rpc_with_admission(
            raft_listener,
            raft,
            rpc_contact,
            rpc_shutdown,
            rpc_acceptor,
            rpc_fence,
            rpc_node_gate,
            Some(rpc_crl),
            rpc_blocklist,
            raft_admission,
        )
        .await;
    });
    let probe_window = params
        .recovery_probe_window
        .unwrap_or_else(|| crate::cluster::recovery_fence::default_probe_window(&gossip_config));
    crate::cluster::recovery_fence::spawn_recovery_fence_supervisor(
        fence.clone(),
        Arc::clone(&council),
        fence_admission,
        crate::cluster::recovery_fence::FenceSupervisorInputs {
            directory_rx: directory_rx.clone(),
            gossip_synced_rx,
            probe_window,
        },
        params.node_name.clone(),
        shutdown.clone(),
    );

    if bootstrapping {
        let mut members = BTreeMap::new();
        members.insert(raft_id, self_info.clone());
        // A recovered snapshot already holds the cluster's security state,
        // tokens included; the bootstrap file is only the init-time copy, so
        // seeding it would roll the restored state back (#477). The state
        // machine refuses that too; this just doesn't ask.
        let bootstrap_security = if restored_security {
            None
        } else {
            params.bootstrap_security_state.as_deref()
        };
        initialise_bootstrap(
            &council,
            members,
            bootstrap_security,
            params.bootstrap_council_size,
        )
        .await?;
        if recovered_bootstrap {
            compact_recovered_log(&council).await?;
        }
    }

    let raft_metrics_rx = council.metrics();

    // Disk-pressure resignation (12b.2 T3): a consumer task folds the gossip
    // directory's advertised `disk_pressured` set (which peers OTHER than this
    // one populate — a voter only sees its own disk locally) and the current
    // voter set into the Raft-id set the reconciler acts on. Feeding gossip
    // through this channel is what makes resignation engage in production; the
    // reconciler used to receive a permanently empty set here.
    let (disk_pressured_tx, disk_pressured_rx) = watch::channel(BTreeSet::new());
    spawn_disk_pressure_consumer(
        Arc::clone(&council),
        directory_rx.clone(),
        disk_pressured_tx,
        shutdown.clone(),
    );

    // A council node back on its old log holds its elections while gossip
    // names a live leader, until a leader replicates to it (#1524).
    spawn_gossip_leader_reporter(
        Arc::clone(&council),
        directory_rx.clone(),
        membership_rx.clone(),
        NodeId::new(&params.node_name),
        shutdown.clone(),
    );

    // Fenced voters of a replaced council refuse every Raft RPC, so they can
    // never catch up as learners: keep them out of the reconciler's view.
    let reconciler_membership_rx =
        crate::cluster::recovery_fence::spawn_reconciler_membership_filter(
            membership_rx.clone(),
            directory_rx.clone(),
            fence.clone(),
            shutdown.clone(),
        );
    spawn_council_reconciler_with_pressure(
        Arc::clone(&council),
        reconciler_membership_rx,
        disk_pressured_rx,
        port_offset,
        raft_id,
        self_info,
        CouncilReconcilerConfig::with_size_cap(params.council_size_cap),
        shutdown.clone(),
    );

    // Encrypted external council backup (12b.2 D21/CP12): a leader-only export
    // loop, only when a destination is configured, the store opens, and a
    // master key is present to seal with. Without the master key there is
    // nothing to derive the seal key from, so we skip it rather than ship
    // plaintext state. Either way the status reaches `relish wtf` (#2016).
    let started_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let (backup_status, backup_store) = crate::council::backup::prepare_backup(
        &params.backup,
        params.wrapping_ikm.is_some(),
        started_at,
    );
    if let crate::council::backup::BackupStatus::Disabled { reason } = &backup_status {
        crate::diag!("cluster: council backup configured but disabled: {reason}");
    }
    let (backup_tx, backup_rx) = watch::channel(backup_status);
    if let (Some(store), Some(master_key)) = (backup_store, params.wrapping_ikm) {
        tokio::spawn(crate::council::backup::run_backup_loop(
            Arc::clone(&council),
            master_key,
            params.backup.clone(),
            store,
            backup_tx,
            shutdown.clone(),
        ));
    }

    // --- Reporting tree (flat star: every node reports to the leader) ---
    let reporting_offset = params.reporting_port as i32 - params.raft_port as i32;
    let api_offset = params.api_port as i32 - params.raft_port as i32;
    let reporting_addr = SocketAddr::new(params.gossip_addr.ip(), params.reporting_port);
    let api_addr = SocketAddr::new(params.gossip_addr.ip(), params.api_port);

    // Leader hint publisher: while THIS node is the Raft leader, gossip
    // carries a hint naming it (with its advertised endpoints and term).
    // Every other node relays the highest-term hint, so workers outside the
    // council learn the leader without Raft metrics.
    spawn_leader_hint_publisher(
        raft_metrics_rx.clone(),
        fence.clone(),
        leader_hint_tx,
        NodeId::new(&params.node_name),
        api_addr,
        reporting_addr,
        supervision.clone(),
    );

    // Keep the gossip council/leader flags in step with the Raft voter set.
    spawn_council_roles_publisher(
        raft_metrics_rx.clone(),
        council_roles_tx,
        supervision.clone(),
    );

    // A maintainer keeps `council_rx` pointing at the current leader's
    // reporting address (the worker reports there) and `epoch_rx` at the
    // current leadership term (the aggregator scopes reports to it).
    let (council_tx, council_rx) = watch::channel::<Vec<(NodeId, SocketAddr)>>(Vec::new());
    let (epoch_tx, epoch_rx) = watch::channel(0u64);
    spawn_leader_target_maintainer(
        raft_metrics_rx.clone(),
        directory_rx.clone(),
        council_tx,
        epoch_tx,
        api_offset,
        reporting_offset,
        supervision.clone(),
    );

    // Aggregator: every node listens, but only the leader actually receives
    // reports (workers target the leader), so a leadership change needs no
    // start/stop dance — the new leader's aggregator is already running.
    let agg_transport = TcpReportingTransport::bind_tls_with_node_gate(
        reporting_addr,
        shutdown.clone(),
        raft_acceptor.clone(),
        raft_connector.clone(),
        node_gate.clone(),
        // A worker's connection outlives its handshake (#2605), so every
        // report on it is checked against the live CRL.
        Some(crl_handle.clone()),
    )
    .await
    .map_err(|e| std::io::Error::other(format!("reporting bind failed: {e}")))?;
    // The rollup store lives on every node (cheap when empty) so a
    // leadership change needs no start/stop dance — only the leader's
    // aggregator actually receives rollups to ingest into it. Seed the
    // idempotency tracker from any Parquet already on disk so a restart doesn't
    // double-count a re-sent window that was already flushed (M17).
    let mut initial_rollup_store =
        // BLOCKING-OK: startup, before the agent loop or any workload runs
        crate::mayo::rollup_store::RollupStore::new(params.data_dir.join("rollups"));
    if let Err(e) = initial_rollup_store.hydrate_seen_windows().await {
        crate::diag!("bun: WARNING: could not seed rollup idempotency from disk: {e}");
    }
    let rollup_store = Arc::new(tokio::sync::RwLock::new(initial_rollup_store));
    let (mut aggregator, aggregated_rx) = ReportAggregator::new(
        agg_transport,
        params.reporting_config.clone(),
        shutdown.clone(),
        Some(Arc::clone(&rollup_store)),
        Some(epoch_rx),
        Some(membership_rx.clone()),
    );
    spawn_supervised(
        "cluster:report-aggregator",
        supervision.clone(),
        async move { aggregator.run().await },
    );

    // Worker: snapshots this node's state (via the agent) and sends it to the
    // leader over one connection it keeps open (#2605). It has no listener:
    // replies are not part of this protocol.
    let (snapshot_tx, snapshot_rx) = mpsc::channel(16);
    let report_wake = Arc::new(tokio::sync::Notify::new());
    let worker_transport = TcpReportingSender::new(raft_connector.clone(), node_gate.clone());
    let rollup_council_rx = council_rx.clone();
    let mut worker = ReportWorker::new(
        NodeId::new(&params.node_name),
        worker_transport,
        params.reporting_config.clone(),
        snapshot_tx,
        council_rx,
        shutdown.clone(),
    )
    .with_wake(Arc::clone(&report_wake), membership_rx.clone());
    if let Some(tracker) = readiness.clone() {
        worker = worker.with_readiness(tracker);
    }
    spawn_supervised("cluster:report-worker", supervision.clone(), async move {
        worker.run().await
    });

    // Rollup worker: pushes this node's metric rollups to the leader,
    // where the aggregator ingests them into the rollup store.
    if let Some(mayo) = params.mayo.clone() {
        let rollup_transport = TcpReportingSender::new(raft_connector.clone(), node_gate.clone());
        let mut rollup_worker = crate::mayo::rollup_worker::RollupWorker::new(
            NodeId::new(&params.node_name),
            rollup_transport,
            mayo,
            rollup_council_rx,
            params.rollup_interval,
            shutdown.clone(),
        );
        spawn_supervised("cluster:rollup-worker", supervision.clone(), async move {
            rollup_worker.run().await
        });
    }

    let handle = ClusterHandle {
        local_node_id: NodeId::new(&params.node_name),
        membership_rx,
        raft_metrics_rx: Some(raft_metrics_rx),
        council: Some(council),
        snapshot_rx,
        report_wake,
        wrapping_ikm: params.wrapping_ikm,
        partition_blocklists: crate::bun::agent::PartitionBlocklists {
            gossip: Some(gossip_blocklist),
            raft: Some(raft_blocklist),
            raft_port_offset: port_offset,
            node_gate,
        },
        crl_handle,
    };

    startup_guard.disarm();
    Ok((
        handle,
        ClusterRuntime {
            gossip_rejoined_rx,
            aggregated_rx,
            rollup_store,
            directory_rx,
            roster_rx,
            gossip_stats,
            backup_rx,
            expected_council,
            council_stop,
        },
    ))
}

/// The council's clean stop, which starts when the node's shutdown token is
/// cancelled: Raft shuts down, and then the committed pointer is written.
///
/// Bun waits for it before it returns from its agent (#3017). Its runtime's
/// teardown is bounded, and a pointer write cut off there is a crash as far
/// as `relish council recover` can tell: it replays one batch short.
pub struct CouncilStop(Option<tokio::task::JoinHandle<()>>);

impl CouncilStop {
    /// Wait up to `patience` for the council to stop and its committed
    /// pointer to reach disk. `false` means it didn't finish in time; the
    /// stop goes on, and a later wait can still see it finish.
    pub async fn wait(&mut self, patience: Duration) -> bool {
        // Awaiting a `JoinHandle` through `&mut` leaves it here when the
        // timeout wins. Once it has finished it's taken, because a finished
        // handle mustn't be polled again.
        let Some(stop) = &mut self.0 else {
            return true;
        };
        if tokio::time::timeout(patience, stop).await.is_err() {
            return false;
        }
        self.0 = None;
        true
    }
}

/// Stop `council` once `shutdown` is cancelled, then write its waiting
/// committed pointer.
///
/// The Raft log store's handles live in openraft's core and replication
/// tasks, so `shutdown` is what lets go of them; the store's `Drop` would
/// write the pointer too, but only when the last of those tasks is dropped,
/// which can be during the runtime's teardown. The flush writes it here.
fn spawn_council_stop(
    council: Arc<CouncilNode>,
    committed_flusher: crate::council::durable_log::CommittedFlusher,
    shutdown: CancellationToken,
) -> CouncilStop {
    CouncilStop(Some(tokio::spawn(async move {
        shutdown.cancelled().await;
        if let Err(error) = council.shutdown().await {
            crate::diag!("cluster: council shutdown failed: {error}");
        }
        drop(council);
        // The committed pointer rides on the next append (#2437); a clean
        // stop writes the last one, so recovery replays every committed write.
        if let Err(error) = committed_flusher.flush().await {
            crate::diag!("cluster: could not write the committed pointer: {error}");
        }
    })))
}

/// Spawn a long-lived subsystem task and log loudly if it exits while the
/// node is still running.
///
/// Every task passed here is wired to stop only at shutdown; an earlier
/// exit means a closed channel or a dead transport — a bug we want visible
/// in the logs, not a silently missing subsystem (CP10). We deliberately
/// don't respawn: each of these tasks owns sockets and channel endpoints
/// that can't be rebuilt from inside a generic wrapper, and a
/// degraded-but-alive node still serves traffic, so the honest move is to
/// surface the failure and keep the rest of the node up.
#[derive(Clone)]
struct TaskSupervision {
    shutdown: CancellationToken,
    readiness: Option<crate::bun::readiness::ReadinessTracker>,
}

fn spawn_supervised(
    name: &'static str,
    supervision: TaskSupervision,
    task: impl std::future::Future<Output = ()> + Send + 'static,
) {
    let task_shutdown = supervision.shutdown.clone();
    let guarded = async move {
        task.await;
        if !task_shutdown.is_cancelled() {
            crate::diag!("cluster: {name} task exited unexpectedly (before shutdown)");
        }
    };
    match supervision.readiness {
        Some(evidence) => {
            crate::bun::readiness::spawn_owned(
                name,
                true,
                evidence,
                supervision.shutdown,
                move |ready| async move {
                    // Callers bind transports and construct channel owners before
                    // passing their run loop to this supervisor.
                    ready.ready();
                    guarded.await;
                },
            );
        }
        None => {
            tokio::spawn(guarded);
        }
    }
}

/// Wait for this node's Raft core to stop before shutdown, and say why.
///
/// openraft stops its core for good on a fatal error. A log append that fails
/// because the disk is full is one (#480), and nothing restarts the core in
/// process: the node keeps answering its API but never applies another entry,
/// so the council looks healthy while it's a voter short. Bun watches this and
/// exits non-zero, so the service manager restarts it and the restarted core
/// catches up once space is free.
///
/// Returns `None` once `shutdown` is cancelled: an orderly stop also stops the
/// core, and that isn't a failure.
pub async fn raft_core_stopped(
    mut metrics_rx: watch::Receiver<openraft::RaftMetrics<u64, CouncilNodeInfo>>,
    shutdown: CancellationToken,
) -> Option<String> {
    loop {
        let running = metrics_rx.borrow_and_update().running_state.clone();
        if let Err(fatal) = running {
            return (!shutdown.is_cancelled()).then(|| fatal.to_string());
        }
        tokio::select! {
            _ = shutdown.cancelled() => return None,
            changed = metrics_rx.changed() => {
                if changed.is_err() {
                    // The core's task ended without publishing why (a panic).
                    return (!shutdown.is_cancelled()).then(|| "Raft core task ended".to_string());
                }
            }
        }
    }
}

/// Publish a [`LeaderHint`] naming THIS node while it is the Raft leader,
/// and `None` otherwise. The gossip node stamps the hint (or the best
/// relayed one) onto every outgoing datagram; ordering by recovery epoch,
/// then term, lets the whole cluster converge on the newest leader.
fn spawn_leader_hint_publisher(
    mut metrics_rx: watch::Receiver<openraft::RaftMetrics<u64, CouncilNodeInfo>>,
    fence: crate::council::fence::RecoveryFence,
    hint_tx: watch::Sender<Option<LeaderHint>>,
    node_id: NodeId,
    api_address: SocketAddr,
    reporting_address: SocketAddr,
    supervision: TaskSupervision,
) {
    let shutdown = supervision.shutdown.clone();
    let self_id = identity::raft_id_from_name(&node_id.0);
    spawn_supervised("cluster:leader-hint", supervision, async move {
        loop {
            // Read the fence before the metrics borrow, so the two watch
            // borrows are never held together (#1273, #1433).
            let recovery_epoch = fence.snapshot().epoch;
            let hint = {
                let m = metrics_rx.borrow();
                (m.current_leader == Some(self_id)).then(|| LeaderHint {
                    node_id: node_id.clone(),
                    term: m.current_term,
                    recovery_epoch,
                    api_address,
                    reporting_address,
                })
            };
            hint_tx.send_if_modified(|current| {
                if *current != hint {
                    *current = hint;
                    true
                } else {
                    false
                }
            });
            tokio::select! {
                _ = shutdown.cancelled() => break,
                changed = metrics_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }
    });
}

/// Publish the live council voter set and leader, by gossip node name, so the
/// gossip membership table's `is_council`/`is_leader` flags reflect the Raft
/// voter set and leader instead of the always-`false` defaults. Re-derives on
/// every Raft metrics change, exactly like [`spawn_leader_hint_publisher`].
fn spawn_council_roles_publisher(
    mut metrics_rx: watch::Receiver<openraft::RaftMetrics<u64, CouncilNodeInfo>>,
    roles_tx: watch::Sender<crate::mustard::membership::CouncilRoles>,
    supervision: TaskSupervision,
) {
    let shutdown = supervision.shutdown.clone();
    spawn_supervised("cluster:council-roles", supervision, async move {
        loop {
            let roles = {
                let m = metrics_rx.borrow();
                let membership = m.membership_config.membership();
                let council: std::collections::HashSet<NodeId> = membership
                    .voter_ids()
                    .filter_map(|id| membership.get_node(&id).map(|n| NodeId::new(&n.name)))
                    .collect();
                let leader = m
                    .current_leader
                    .and_then(|id| membership.get_node(&id).map(|n| NodeId::new(&n.name)));
                crate::mustard::membership::CouncilRoles { council, leader }
            };
            roles_tx.send_if_modified(|current| {
                if *current != roles {
                    *current = roles;
                    true
                } else {
                    false
                }
            });
            tokio::select! {
                _ = shutdown.cancelled() => break,
                changed = metrics_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }
    });
}

/// Keep `council_tx` pointing at the current Raft leader's reporting address
/// (a single-element council list), so the flat-star worker always reports
/// to the leader, and `epoch_tx` at the leadership term the aggregator
/// scopes reports to.
///
/// Resolution combines local Raft metrics (authoritative on voters) with
/// the gossip directory (the only source on workers outside the council),
/// via [`crate::cluster::directory::resolve_leader`]. This is the H1 fix:
/// the old version read metrics alone, so an eighth node in a seven-voter
/// council never found anywhere to report.
fn spawn_leader_target_maintainer(
    mut metrics_rx: watch::Receiver<openraft::RaftMetrics<u64, CouncilNodeInfo>>,
    mut directory_rx: watch::Receiver<NodeDirectory>,
    council_tx: watch::Sender<Vec<(NodeId, SocketAddr)>>,
    epoch_tx: watch::Sender<u64>,
    api_offset: i32,
    reporting_offset: i32,
    supervision: TaskSupervision,
) {
    let shutdown = supervision.shutdown.clone();
    spawn_supervised("cluster:leader-target", supervision, async move {
        // The `(recovery_epoch, term)` last published as the epoch.
        let mut published = None;
        loop {
            let view = crate::cluster::directory::resolve_leader(
                &metrics_rx,
                &directory_rx,
                api_offset,
                reporting_offset,
            );
            if let Some(view) = view {
                if let Some(reporting) = view.reporting_address {
                    let target = vec![(view.node_id.clone(), reporting)];
                    council_tx.send_if_modified(|current| {
                        if *current != target {
                            *current = target;
                            true
                        } else {
                            false
                        }
                    });
                }
                // This node's own Raft term always sets the epoch; a gossip
                // hint only moves it forward, by recovery epoch then term
                // (#1997).
                if let Some(key) = crate::cluster::directory::next_reporting_epoch(published, &view)
                {
                    published = Some(key);
                    epoch_tx.send_if_modified(|epoch| {
                        if *epoch != view.term {
                            *epoch = view.term;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                changed = metrics_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                changed = directory_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }
    });
}

/// How long each of a fresh council's bootstrap writes may take to commit.
/// A new node's first fsyncs can be slow (eMMC on a small box at first
/// boot), and nothing else is waiting on it yet, so it gets far longer than
/// the [`crate::council::node::WRITE_TIMEOUT`] other writes get.
const BOOTSTRAP_WRITE_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a restarting node waits for openraft to hand over the council
/// membership it restored.
const RESTORED_MEMBERS_TIMEOUT: Duration = Duration::from_secs(3);

/// How long the whole bootstrap may take: initialisation, then up to two
/// writes.
const BOOTSTRAP_TIMEOUT: Duration =
    Duration::from_secs(10).saturating_add(BOOTSTRAP_WRITE_TIMEOUT.saturating_mul(2));

/// The members of the membership this node's Raft store held at start, or
/// none when it holds none (a node that never had a seat).
async fn restored_members(
    raft: &openraft::Raft<crate::council::types::TypeConfig>,
) -> Vec<(u64, CouncilNodeInfo)> {
    let read = raft.with_raft_state(|state| {
        let membership = state.membership_state.effective().membership();
        membership
            .nodes()
            .map(|(id, info)| (*id, info.clone()))
            .collect()
    });
    match tokio::time::timeout(RESTORED_MEMBERS_TIMEOUT, read).await {
        Ok(Ok(members)) => members,
        Ok(Err(_)) | Err(_) => {
            crate::diag!(
                "cluster: couldn't read the saved council membership; joining through the \
                 configured addresses only"
            );
            Vec::new()
        }
    }
}

/// The configured seeds, then the gossip address of every restored council
/// member other than this node, each address once.
fn with_restored_peers(
    mut seeds: Vec<SocketAddr>,
    members: Vec<(u64, CouncilNodeInfo)>,
    own_raft_id: u64,
    port_offset: i32,
) -> Vec<SocketAddr> {
    for (id, info) in members {
        let gossip_port = (i32::from(info.addr.port()) - port_offset) as u16;
        let address = SocketAddr::new(info.addr.ip(), gossip_port);
        if id != own_raft_id && !seeds.contains(&address) {
            seeds.push(address);
        }
    }
    seeds
}

async fn initialise_bootstrap(
    council: &CouncilNode,
    members: BTreeMap<u64, CouncilNodeInfo>,
    security: Option<&crate::sesame::types::SecurityState>,
    council_size: Option<crate::council::CouncilSize>,
) -> std::io::Result<()> {
    tokio::time::timeout(BOOTSTRAP_TIMEOUT, async {
        council.initialize(members).await.map_err(|error| {
            std::io::Error::other(format!("failed to initialise fresh council: {error}"))
        })?;
        if let Some(state) = security {
            seed_bootstrap_state(council, state)
                .await
                .map_err(|error| {
                    std::io::Error::other(format!(
                        "failed to commit security bootstrap state: {error}"
                    ))
                })?;
        }
        if let Some(voters) = council_size {
            council
                .write_within(
                    BOOTSTRAP_WRITE_TIMEOUT,
                    crate::council::types::RaftRequest::CouncilSize { voters },
                )
                .await
                .map_err(|error| {
                    std::io::Error::other(format!("failed to commit the council size: {error}"))
                })?;
        }
        Ok(())
    })
    .await
    .map_err(|_| std::io::Error::other("council bootstrap timed out"))?
}

/// Snapshot a freshly recovered council and purge its log (#424).
///
/// Recovery seeds the state machine directly from the restored state; no log
/// entry carries it. A new member replicating the log from index zero would
/// get only what was written after recovery: no apps, no CAs, no tokens. Once
/// the log's head is purged behind a snapshot, Raft has to send new members
/// that snapshot instead, and it holds the whole restored state.
async fn compact_recovered_log(council: &CouncilNode) -> std::io::Result<()> {
    tokio::time::timeout(Duration::from_secs(15), async {
        // A committed no-op proves leadership and gives the snapshot an index.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while let Err(error) = council
            .write(crate::council::types::RaftRequest::Noop)
            .await
        {
            if tokio::time::Instant::now() >= deadline {
                return Err(std::io::Error::other(format!(
                    "recovered council never committed: {error}"
                )));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let applied = council
            .metrics()
            .borrow()
            .last_applied
            .map(|log_id| log_id.index)
            .unwrap_or_default();
        council
            .raft()
            .trigger()
            .snapshot()
            .await
            .map_err(|e| std::io::Error::other(format!("snapshot recovered state: {e}")))?;
        let mut metrics = council.metrics();
        metrics
            .wait_for(|m| m.snapshot.is_some_and(|s| s.index >= applied))
            .await
            .map_err(|e| std::io::Error::other(format!("await recovered snapshot: {e}")))?;
        council
            .raft()
            .trigger()
            .purge_log(applied)
            .await
            .map_err(|e| std::io::Error::other(format!("purge recovered log: {e}")))?;
        metrics
            .wait_for(|m| m.purged.is_some_and(|p| p.index >= applied))
            .await
            .map_err(|e| std::io::Error::other(format!("await recovered purge: {e}")))?;
        Ok(())
    })
    .await
    .map_err(|_| std::io::Error::other("compacting the recovered council's log timed out"))?
}

/// Seed the initial `SecurityState` into Raft on a freshly bootstrapped
/// cluster.
///
/// Called once, on the bootstrap node, immediately after `initialize`. Retries
/// briefly while leadership settles: `client_write` can race the election that
/// `initialize` kicks off and briefly return `ForwardToLeader` before this node
/// finishes becoming leader. A write that is merely slow to commit isn't
/// retried: it gets [`BOOTSTRAP_WRITE_TIMEOUT`] on its own.
async fn seed_bootstrap_state(
    council: &CouncilNode,
    state: &crate::sesame::types::SecurityState,
) -> Result<(), crate::council::CouncilError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let request =
            crate::council::types::RaftRequest::SecurityStateInit(Box::new(state.clone()));
        match council.write_within(BOOTSTRAP_WRITE_TIMEOUT, request).await {
            Ok(_) => return Ok(()),
            Err(e @ crate::council::CouncilError::WriteTimedOut { .. }) => return Err(e),
            Err(e) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(e);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// One gossiped node as the reconciler sees it: its gossip identity, SWIM
/// observation and derived Raft connection info, keyed by Raft id in
/// [`council_directory`].
#[derive(Debug, Clone)]
struct DirectoryEntry {
    node_id: NodeId,
    member: ObservedMember,
    info: CouncilNodeInfo,
}

/// Map every gossiped member (plus self, always alive) to its Raft id.
///
/// This is the one place the reconciler translates gossip names into Raft
/// ids; everything downstream — health tracking, candidate ranking, the
/// planner — works on `u64`s from this directory.
fn council_directory(
    snapshot: &[MembershipSnapshot],
    self_id: u64,
    self_info: &CouncilNodeInfo,
    port_offset: i32,
    now: Instant,
) -> HashMap<u64, DirectoryEntry> {
    let mut directory = HashMap::with_capacity(snapshot.len() + 1);
    directory.insert(
        self_id,
        DirectoryEntry {
            node_id: NodeId::new(self_info.name.clone()),
            member: ObservedMember {
                state: NodeState::Alive,
                first_seen: now,
            },
            info: self_info.clone(),
        },
    );
    for member in snapshot {
        let (rid, info) = identity::council_info(member, port_offset);
        directory.entry(rid).or_insert_with(|| DirectoryEntry {
            node_id: member.node_id.clone(),
            member: ObservedMember {
                state: member.state,
                first_seen: member.first_seen,
            },
            info,
        });
    }
    directory
}

/// Timing knobs for the council reconciler. The defaults are production
/// values; the gated cluster tests shrink them to sub-second windows.
#[derive(Debug, Clone)]
pub struct CouncilReconcilerConfig {
    /// Selection thresholds and self-healing hysteresis windows.
    pub selection: CouncilSelectionConfig,
    /// How often to reconcile the council against gossip membership.
    pub tick_interval: Duration,
    /// Upper bound on a single membership operation: the guard no-op plus
    /// one or two membership commits, never a learner's catch-up. A peer
    /// whose Raft port is unreachable must not block the reconciler forever —
    /// on timeout we log and retry on the next tick.
    pub op_timeout: Duration,
}

impl Default for CouncilReconcilerConfig {
    fn default() -> Self {
        Self {
            // min_node_age is 0 so a fresh cluster can form a council
            // immediately; age still affects *ordering* (older nodes
            // preferred), just not eligibility.
            selection: CouncilSelectionConfig {
                min_node_age: Duration::from_secs(0),
                ..Default::default()
            },
            tick_interval: RECONCILE_INTERVAL,
            op_timeout: RECONCILE_OP_TIMEOUT,
        }
    }
}

impl CouncilReconcilerConfig {
    /// The default reconciler, with the council held at `cap` voters when
    /// `cap` is set. `None` keeps the default of up to seven. A cap below
    /// the default minimum of three lowers the minimum with it.
    pub fn with_size_cap(cap: Option<usize>) -> Self {
        let mut config = Self::default();
        if let Some(cap) = cap {
            config.selection.max_council_size = cap;
            config.selection.min_council_size = config.selection.min_council_size.min(cap);
        }
        config
    }
}

/// Spawn the council reconciler: on the leader, each tick re-plans the Raft
/// membership from observed state (gossip health, Raft metrics) and executes
/// at most one action — add a learner, promote a caught-up learner, evict a
/// dead voter, or drop a dead learner. No-ops on followers, so it's safe to
/// run on every node; followers still feed the health tracker so a freshly
/// elected leader doesn't start blind.
///
/// Planning is idempotent (nothing is assumed about the previous tick's
/// action landing), every operation is bounded by `op_timeout`, and errors
/// are logged rather than propagated — the non-wedging property from M15.
pub fn spawn_council_reconciler_with_config(
    council: Arc<CouncilNode>,
    membership_rx: watch::Receiver<Vec<MembershipSnapshot>>,
    port_offset: i32,
    self_id: u64,
    self_info: CouncilNodeInfo,
    config: CouncilReconcilerConfig,
    shutdown: CancellationToken,
) {
    // No disk-pressure signal: the reconciler behaves exactly as before this
    // theme. Dropping the sender is fine — `watch::Receiver::borrow` keeps
    // returning the initial empty set after the sender is gone.
    let (_pressure_tx, pressure_rx) = watch::channel(BTreeSet::new());
    spawn_council_reconciler_with_pressure(
        council,
        membership_rx,
        pressure_rx,
        port_offset,
        self_id,
        self_info,
        config,
        shutdown,
    );
}

/// As [`spawn_council_reconciler_with_config`], plus a `disk_pressured_rx`
/// carrying the Raft ids of voters (including possibly this node) that have
/// resigned under sustained disk pressure (12b.2 T3). The leader feeds this
/// set to the planner so a pressured follower is replaced add-before-remove,
/// and if this node is the pressured leader it deposes itself first.
#[allow(clippy::too_many_arguments)]
pub fn spawn_council_reconciler_with_pressure(
    council: Arc<CouncilNode>,
    mut membership_rx: watch::Receiver<Vec<MembershipSnapshot>>,
    disk_pressured_rx: watch::Receiver<BTreeSet<u64>>,
    port_offset: i32,
    self_id: u64,
    self_info: CouncilNodeInfo,
    config: CouncilReconcilerConfig,
    shutdown: CancellationToken,
) {
    tokio::spawn(async move {
        let mut tracker = HealthTracker::default();
        let mut deposition_throttle = DepositionThrottle::default();
        let mut candidates = ReconcilerCandidates::default();
        let mut tick = tokio::time::interval(config.tick_interval);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => {
                    let disk_pressured = disk_pressured_rx.borrow().clone();
                    reconcile_council_once(
                        &council,
                        &mut membership_rx,
                        port_offset,
                        self_id,
                        &self_info,
                        &config,
                        &mut tracker,
                        &mut deposition_throttle,
                        &mut candidates,
                        &disk_pressured,
                    )
                    .await;
                }
            }
        }
    });
}

#[derive(Default)]
struct DepositionThrottle {
    last_attempt: Option<(u64, Instant)>,
}

impl DepositionThrottle {
    fn allow(&mut self, leader: u64, now: Instant, cooldown: Duration) -> bool {
        let allowed = self.last_attempt.is_none_or(|(previous, attempted_at)| {
            previous != leader || now.duration_since(attempted_at) >= cooldown
        });
        if allowed {
            self.last_attempt = Some((leader, now));
        }
        allowed
    }

    fn clear_when_resolved(&mut self, current_leader: Option<u64>, disk_pressured: &BTreeSet<u64>) {
        let Some((attempted_leader, _)) = self.last_attempt else {
            return;
        };
        if !disk_pressured.contains(&attempted_leader)
            || current_leader.is_some_and(|leader| leader != attempted_leader)
        {
            self.last_attempt = None;
        }
    }
}

/// The Raft ids of current voters that gossip reports under sustained disk
/// pressure (12b.2 T3).
///
/// A voter only ever knows its OWN disk locally, so it advertises the bit over
/// gossip; here on the reconciler node we translate every pressured gossip name
/// to its Raft id (the one mapping the rest of the runtime uses,
/// [`identity::raft_id_from_name`]) and keep only those that are current
/// voters. Non-voters under pressure aren't the council's problem, and a stale
/// directory entry for a departed voter is filtered out by the voter check.
pub fn pressured_voter_ids(directory: &NodeDirectory, voters: &BTreeSet<u64>) -> BTreeSet<u64> {
    directory
        .disk_pressured
        .iter()
        .map(|node_id| identity::raft_id_from_name(&node_id.0))
        .filter(|rid| voters.contains(rid))
        .collect()
}

/// Spawn the consumer that turns the gossip directory's advertised disk
/// pressure into the Raft-id set the reconciler acts on (12b.2 T3).
///
/// It re-derives the set whenever the directory changes and republishes only on
/// a genuine change, so the reconciler's `watch` doesn't churn. Runs on every
/// node; the set only matters where the reconciler is the leader, but computing
/// it everywhere keeps a freshly elected leader from starting blind.
pub fn spawn_disk_pressure_consumer(
    council: Arc<CouncilNode>,
    mut directory_rx: watch::Receiver<NodeDirectory>,
    disk_pressured_tx: watch::Sender<BTreeSet<u64>>,
    shutdown: CancellationToken,
) {
    tokio::spawn(async move {
        // A periodic re-derive catches voter-set changes (which arrive on the
        // Raft metrics watch, not the directory) even when the directory itself
        // is momentarily quiet.
        let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
        loop {
            let voters: BTreeSet<u64> = council
                .metrics()
                .borrow()
                .membership_config
                .membership()
                .voter_ids()
                .collect();
            let pressured = pressured_voter_ids(&directory_rx.borrow(), &voters);
            if *disk_pressured_tx.borrow() != pressured {
                let _ = disk_pressured_tx.send(pressured);
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => {}
                changed = directory_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }
    });
}

/// Whether gossip names a live leader other than `self_node` (#1524): the
/// leader's own hint, for a node gossip counts alive. A suspect leader
/// doesn't count, so a hint left over from a dying leader can't keep a
/// returning node from campaigning.
pub fn gossip_names_live_leader(
    directory: &NodeDirectory,
    members: &[MembershipSnapshot],
    self_node: &NodeId,
) -> bool {
    directory.leader.as_ref().is_some_and(|hint| {
        hint.node_id != *self_node
            && members
                .iter()
                .any(|member| member.node_id == hint.node_id && member.state == NodeState::Alive)
    })
}

/// Tell a council node that came back on its old log whether gossip names
/// a live leader, until its return hold ends (#1524). Elsewhere it reports
/// nothing and exits at once.
pub fn spawn_gossip_leader_reporter(
    council: Arc<CouncilNode>,
    mut directory_rx: watch::Receiver<NodeDirectory>,
    mut membership_rx: watch::Receiver<Vec<MembershipSnapshot>>,
    self_node: NodeId,
    shutdown: CancellationToken,
) {
    tokio::spawn(async move {
        while council.elections_held_on_return() {
            // One borrow at a time (#1273): copy the hint out first.
            let directory = directory_rx.borrow().clone();
            let live = gossip_names_live_leader(&directory, &membership_rx.borrow(), &self_node);
            council.report_gossip_leader(live);
            tokio::select! {
                _ = shutdown.cancelled() => break,
                changed = directory_rx.changed() => if changed.is_err() { break },
                changed = membership_rx.changed() => if changed.is_err() { break },
                // The hold can end on contact alone, with gossip quiet.
                () = tokio::time::sleep(RECONCILE_INTERVAL) => {}
            }
        }
    });
}

/// The reconciler's copy of gossip's membership, and the council
/// candidates ranked from it, kept between ticks (#1413). The copy and the
/// filtered list change only when the membership watch, the retired names
/// or the disk-pressured set do, and each change moves `generation`, which
/// is what tells the [`CandidateCache`] to rank again.
#[derive(Default)]
struct ReconcilerCandidates {
    /// Gossip's live members, less retired nodes.
    members: Vec<MembershipSnapshot>,
    /// `members` less disk-pressured nodes: who may be a candidate.
    unpressured: Vec<MembershipSnapshot>,
    /// The retired names and pressured ids `members` was filtered with.
    filter: Option<(BTreeSet<String>, BTreeSet<u64>)>,
    generation: u64,
    cache: CandidateCache,
}

impl ReconcilerCandidates {
    /// Bring the copy up to date, if the watch or the filters changed.
    fn refresh(
        &mut self,
        membership_rx: &mut watch::Receiver<Vec<MembershipSnapshot>>,
        retired: &BTreeSet<String>,
        disk_pressured: &BTreeSet<u64>,
    ) {
        let filter_changed = self
            .filter
            .as_ref()
            .is_none_or(|(r, p)| r != retired || p != disk_pressured);
        // One borrow: whether it's new and the copy come from the same value.
        let members = {
            let latest = membership_rx.borrow_and_update();
            (latest.has_changed() || filter_changed || self.generation == 0).then(|| latest.clone())
        };
        let Some(mut members) = members else {
            return;
        };
        members.retain(|member| !retired.contains(&member.node_id.0));
        self.unpressured = members
            .iter()
            .filter(|member| {
                !disk_pressured.contains(&identity::raft_id_from_name(&member.node_id.0))
            })
            .cloned()
            .collect();
        self.members = members;
        self.filter = Some((retired.clone(), disk_pressured.clone()));
        self.generation += 1;
    }
}

/// One reconciler tick: observe, plan, execute at most one action.
#[allow(clippy::too_many_arguments)]
async fn reconcile_council_once(
    council: &CouncilNode,
    membership_rx: &mut watch::Receiver<Vec<MembershipSnapshot>>,
    port_offset: i32,
    self_id: u64,
    self_info: &CouncilNodeInfo,
    config: &CouncilReconcilerConfig,
    tracker: &mut HealthTracker,
    deposition_throttle: &mut DepositionThrottle,
    candidates_memo: &mut ReconcilerCandidates,
    disk_pressured: &BTreeSet<u64>,
) {
    let now = Instant::now();
    let metrics = council.metrics().borrow().clone();
    let membership = metrics.membership_config.membership().clone();
    let voters: BTreeSet<u64> = membership.voter_ids().collect();
    // Everything below is a voter's: only a voter can lead, be deposed or
    // campaign to depose. A node outside the voter set used to rebuild the
    // directory and rank the whole membership every tick for nothing, which
    // is O(N) a tick on each of N nodes (#1413). Its tracker is dropped, so
    // a node promoted later starts its hysteresis clocks afresh rather than
    // from a stale reading.
    if !voters.contains(&self_id) {
        *tracker = HealthTracker::default();
        return;
    }
    // Only the retired names, copied out under the lock (#2436).
    let retired: BTreeSet<String> = council
        .read_desired(|state| {
            state
                .security_state
                .crl
                .retired_nodes
                .keys()
                .cloned()
                .collect()
        })
        .await;
    if retired.contains(&self_info.name) {
        return;
    }
    candidates_memo.refresh(membership_rx, &retired, disk_pressured);
    let snapshot = &candidates_memo.members;
    let directory = council_directory(snapshot, self_id, self_info, port_offset, now);

    let learners: BTreeSet<u64> = membership
        .nodes()
        .map(|(id, _)| *id)
        .filter(|id| !voters.contains(id))
        .collect();
    let change_in_flight = membership.get_joint_config().len() > 1;

    // Rank spares against the voters gossip can still see; a reaped dead
    // voter drops out of `current_council` here, which is exactly what
    // frees its seat for the best-ranked replacement.
    let present_voters: Vec<NodeId> = voters
        .iter()
        .filter_map(|id| directory.get(id).map(|e| e.node_id.clone()))
        .collect();
    // The cluster's own council size, if it was created with one, caps the
    // default. Every leader reads it from council state, so a failover
    // can't grow the council past what the operator chose.
    let selection = config.selection.sized(council.council_size().await);
    // A disk-pressured voter is giving its seat up (12b.2 T3), so it frees
    // that seat for a replacement and isn't a candidate for one, nor is any
    // other pressured node. Otherwise a full council has no seat to offer
    // and the pressured voter is never replaced (#1523). `unpressured`
    // leaves them out of the candidates.
    let is_pressured =
        |name: &NodeId| disk_pressured.contains(&identity::raft_id_from_name(&name.0));
    let staying_voters: Vec<NodeId> = present_voters
        .iter()
        .filter(|name| !is_pressured(name))
        .cloned()
        .collect();
    let selected = candidates_memo.cache.select(
        candidates_memo.generation,
        &candidates_memo.unpressured,
        &staying_voters,
        selection.max_council_size,
        &selection,
        now,
    );
    let candidates: Vec<u64> = selected
        .iter()
        .map(|nid| identity::raft_id_from_name(&nid.0))
        .collect();

    // Track health for everyone the planner may reason about. This runs on
    // following voters too, so the hysteresis clocks are warm on leader
    // failover.
    let tracked: BTreeSet<u64> = voters
        .iter()
        .chain(learners.iter())
        .chain(candidates.iter())
        .copied()
        .collect();
    let present: HashMap<u64, ObservedMember> = directory
        .iter()
        .map(|(id, entry)| (*id, entry.member))
        .collect();
    let health = tracker.observe(&present, &tracked, now);

    // Leader disk-pressure resignation (12b.2 T3). openraft 0.9 has no
    // graceful leadership transfer, and a node can only trigger an election on
    // *itself*. So the pressured leader can't hand off directly; instead the
    // chosen healthy follower campaigns. A follower's election at a higher term
    // deposes the pressured leader by Raft's own rules, after which the ex-
    // leader is an ordinary voter the new leader's planner replaces. Runs on
    // followers (before the leader gate) so exactly the deposition target acts.
    //
    // The deposition only removes the old leader; the election after it
    // favours the longest log, which is usually the old leader's. So the
    // pressured node holds its own elections while it leads or nobody does,
    // and can't win that election (#755). The hold ends once another voter
    // leads, or HANDOVER_HOLD after the last tick that renewed it.
    let current_leader = metrics.current_leader;
    if pressured_voter_holds(
        self_id,
        current_leader,
        disk_pressured.contains(&self_id),
        pick_deposition_target(&voters, &health, self_id, disk_pressured).is_some(),
    ) {
        council.hold_elections_until(now + HANDOVER_HOLD);
    }
    deposition_throttle.clear_when_resolved(current_leader, disk_pressured);
    if let Some(leader) = current_leader
        && leader != self_id
        && disk_pressured.contains(&leader)
        && pick_deposition_target(&voters, &health, leader, disk_pressured) == Some(self_id)
    {
        // `trigger().elect()` starts a campaign; it does not wait for the
        // election to settle. Retrying every reconciler tick continually
        // advanced the term and could prevent any candidate from winning.
        if !deposition_throttle.allow(leader, now, config.op_timeout) {
            return;
        }
        match council.raft().trigger().elect().await {
            Ok(()) => crate::diag!(
                "council reconciler: voter {self_id} campaigning to depose disk-pressured leader {leader}"
            ),
            Err(e) => crate::diag!(
                "council reconciler: voter {self_id} failed to trigger deposition election: {e}"
            ),
        }
        return;
    }

    if !council.is_leader().await {
        return;
    }

    // A bounded operation that timed out between openraft's two membership
    // steps, or a leader that failed over between them, leaves a committed
    // joint config that nothing else finishes. Finish it before planning, or
    // the change-in-flight gate below holds every later change forever (#673).
    if change_in_flight && council.unfinished_membership_change().is_some() {
        let result = tokio::time::timeout(config.op_timeout, council.finish_membership_change())
            .await
            .map(|finished| finished.map(drop));
        log_membership_op("finish membership change", result);
        return;
    }

    // An operator's committed fence does not need SWIM's failure timeout.
    // The membership write still passes the shared fault/decommission guard.
    if !change_in_flight {
        let retired_ids: BTreeSet<u64> = membership
            .nodes()
            .filter(|(_, node)| retired.contains(&node.name))
            .map(|(id, _)| *id)
            .collect();
        if !voters.is_disjoint(&retired_ids) {
            let next = voters.difference(&retired_ids).copied().collect();
            let result =
                tokio::time::timeout(config.op_timeout, council.change_membership_evicting(next))
                    .await;
            log_membership_op("remove retired voters", result);
            return;
        }
        if let Some(id) = retired_ids.iter().next() {
            execute_council_action(
                council,
                CouncilAction::RemoveLearner(*id),
                &voters,
                &directory,
                config.op_timeout,
            )
            .await;
            return;
        }
    }

    // A pressured leader never plans its own removal; it waits for a follower
    // to depose it (above), then gets replaced as an ordinary voter.
    if disk_pressured.contains(&self_id) {
        if pick_deposition_target(&voters, &health, self_id, disk_pressured).is_none() {
            crate::diag!(
                "council reconciler: leader {self_id} under disk pressure but no healthy voter to hand off to; holding"
            );
        }
        return;
    }

    let replication: BTreeMap<u64, Option<u64>> = metrics
        .replication
        .as_ref()
        .map(|r| {
            r.iter()
                .map(|(id, log_id)| (*id, log_id.map(|l| l.index)))
                .collect()
        })
        .unwrap_or_default();

    let observation = CouncilObservation {
        voters: &voters,
        learners: &learners,
        leader_id: self_id,
        health: &health,
        candidates: &candidates,
        leader_last_log_index: metrics.last_log_index,
        replication: &replication,
        change_in_flight,
        disk_pressured,
    };
    let action = plan_council_action(&observation, &selection, now);
    execute_council_action(council, action, &voters, &directory, config.op_timeout).await;
}

/// Pick a healthy voter (not the leader itself, and not under disk pressure)
/// for the leader to hand off to when resigning under disk pressure. Returns
/// `None` when no other voter is fit to lead, in which case resignation waits
/// rather than risking an election no one can win, or handing leadership to a
/// voter that would have to resign in turn.
fn pick_deposition_target(
    voters: &BTreeSet<u64>,
    health: &HashMap<u64, crate::council::selection::MemberHealth>,
    leader_id: u64,
    disk_pressured: &BTreeSet<u64>,
) -> Option<u64> {
    use crate::council::selection::MemberHealth;
    voters.iter().copied().find(|id| {
        *id != leader_id
            && !disk_pressured.contains(id)
            && matches!(health.get(id), Some(MemberHealth::Alive { .. }))
    })
}

/// Execute a single planner action against the council, bounded by
/// `op_timeout`. Failures are logged, never propagated: the next tick
/// re-plans from observed state, so retrying is free and safe.
async fn execute_council_action(
    council: &CouncilNode,
    action: CouncilAction,
    voters: &BTreeSet<u64>,
    directory: &HashMap<u64, DirectoryEntry>,
    op_timeout: Duration,
) {
    match action {
        CouncilAction::Nothing => {}
        CouncilAction::AddLearner(id) => {
            // Gossip may have moved on since the plan; the next tick will
            // re-plan, so a vanished candidate is simply skipped.
            let Some(entry) = directory.get(&id) else {
                return;
            };
            let result =
                tokio::time::timeout(op_timeout, council.add_learner(id, entry.info.clone())).await;
            log_membership_op(&format!("add_learner({id})"), result);
        }
        CouncilAction::Promote(_) | CouncilAction::PromotePair(..) => {
            let next = action.voters_after(voters);
            let result = tokio::time::timeout(op_timeout, council.change_membership(next)).await;
            log_membership_op(&format!("{action:?}"), result);
        }
        CouncilAction::Replace { .. }
        | CouncilAction::RemoveVoter(_)
        | CouncilAction::RemoveVoterPair(..) => {
            // Leaving voters drop out of the membership entirely, so a dead
            // one never lingers as a learner.
            let next = action.voters_after(voters);
            let result =
                tokio::time::timeout(op_timeout, council.change_membership_evicting(next)).await;
            log_membership_op(&format!("{action:?}"), result);
        }
        CouncilAction::RemoveLearner(id) => {
            let result = tokio::time::timeout(op_timeout, council.remove_learner(id)).await;
            log_membership_op(&format!("remove_learner({id})"), result);
        }
    }
}

/// Log the outcome of a bounded membership operation without discarding
/// the error — an unreachable peer must not wedge the reconciler.
fn log_membership_op(
    operation: &str,
    result: Result<Result<(), crate::council::CouncilError>, tokio::time::error::Elapsed>,
) {
    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => crate::diag!("council reconciler: {operation} failed: {e}"),
        Err(_) => crate::diag!("council reconciler: {operation} timed out; will retry"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::cluster::identity::raft_id_from_name;
    use crate::mustard::state::NodeState;

    fn leader_hint(name: &str) -> LeaderHint {
        LeaderHint {
            node_id: NodeId::new(name),
            term: 3,
            recovery_epoch: 0,
            api_address: "127.0.0.1:9000".parse().unwrap(),
            reporting_address: "127.0.0.1:9001".parse().unwrap(),
        }
    }

    fn gossip_member(name: &str, state: NodeState) -> MembershipSnapshot {
        MembershipSnapshot {
            node_id: NodeId::new(name),
            address: "127.0.0.1:9443".parse().unwrap(),
            state,
            incarnation: 1,
            is_council: false,
            is_leader: false,
            labels: BTreeMap::new().into(),
            first_seen: Instant::now(),
            resources: None,
        }
    }

    #[test]
    fn gossip_names_a_live_leader_when_the_hint_names_an_alive_peer() {
        let directory = NodeDirectory {
            leader: Some(leader_hint("node-1")),
            ..NodeDirectory::default()
        };
        let members = [gossip_member("node-1", NodeState::Alive)];
        assert!(gossip_names_live_leader(
            &directory,
            &members,
            &NodeId::new("node-2")
        ));
    }

    #[test]
    fn gossip_names_no_live_leader_without_a_hint() {
        let members = [gossip_member("node-1", NodeState::Alive)];
        assert!(!gossip_names_live_leader(
            &NodeDirectory::default(),
            &members,
            &NodeId::new("node-2")
        ));
    }

    #[test]
    fn a_hint_naming_this_node_is_no_live_leader() {
        let directory = NodeDirectory {
            leader: Some(leader_hint("node-2")),
            ..NodeDirectory::default()
        };
        let members = [gossip_member("node-2", NodeState::Alive)];
        assert!(!gossip_names_live_leader(
            &directory,
            &members,
            &NodeId::new("node-2")
        ));
    }

    #[test]
    fn a_hint_naming_a_suspect_or_unknown_node_is_no_live_leader() {
        let directory = NodeDirectory {
            leader: Some(leader_hint("node-1")),
            ..NodeDirectory::default()
        };
        let suspect = [gossip_member("node-1", NodeState::Suspect)];
        assert!(!gossip_names_live_leader(
            &directory,
            &suspect,
            &NodeId::new("node-2")
        ));
        let other = [gossip_member("node-3", NodeState::Alive)];
        assert!(!gossip_names_live_leader(
            &directory,
            &other,
            &NodeId::new("node-2")
        ));
    }

    #[test]
    fn reconciler_without_a_size_cap_grows_the_council_to_seven() {
        let config = CouncilReconcilerConfig::with_size_cap(None);
        assert_eq!(config.selection.max_council_size, 7);
        assert_eq!(config.selection.min_council_size, 3);
        assert_eq!(config.selection.min_node_age, Duration::ZERO);
    }

    #[test]
    fn reconciler_with_a_size_cap_of_three_never_seats_a_fourth_voter() {
        let config = CouncilReconcilerConfig::with_size_cap(Some(3));
        assert_eq!(config.selection.max_council_size, 3);
        assert_eq!(config.selection.min_council_size, 3);
    }

    #[test]
    fn a_size_cap_below_three_lowers_the_minimum_too() {
        let config = CouncilReconcilerConfig::with_size_cap(Some(1));
        assert_eq!(config.selection.max_council_size, 1);
        assert_eq!(config.selection.min_council_size, 1);
    }

    #[tokio::test]
    async fn bootstrap_propagates_initialisation_failure_and_persists_security() {
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        let router = InMemoryRaftRouter::new();
        let council = CouncilNode::new(
            1,
            CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(1, router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(1, &council).await;
        let members = BTreeMap::from([(1, info("bootstrap", 9444))]);
        let security = crate::sesame::types::SecurityState {
            next_serial: 42,
            ..Default::default()
        };
        initialise_bootstrap(
            &council,
            members.clone(),
            Some(&security),
            Some(crate::council::CouncilSize::APPLIANCE),
        )
        .await
        .unwrap();
        assert_eq!(council.security_state().await.next_serial, 42);
        assert_eq!(
            council.council_size().await,
            Some(crate::council::CouncilSize::APPLIANCE),
            "the bootstrap node commits the cluster's council size"
        );
        let error = initialise_bootstrap(&council, members, None, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("initialise"));
        council.shutdown().await.unwrap();
    }

    /// A fresh node's first commits can be slow: on a small box's eMMC at
    /// first boot an fsync can take many seconds. The bootstrap used to give
    /// the whole sequence 10 s and the seed write a 5 s retry window, so a
    /// slow disk failed the bootstrap. The writes now get
    /// [`BOOTSTRAP_WRITE_TIMEOUT`] each.
    #[tokio::test(start_paused = true)]
    async fn a_slow_first_commit_still_bootstraps_the_council() {
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        let log = MemLogStore::new();
        // Longer than the write timeout every other write gets.
        log.slow_entry_writes(crate::council::node::WRITE_TIMEOUT + Duration::from_secs(5));
        let router = InMemoryRaftRouter::new();
        let council = CouncilNode::new(
            1,
            CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(1, router.clone()),
            log,
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(1, &council).await;
        let members = BTreeMap::from([(1, info("bootstrap", 9444))]);
        let security = crate::sesame::types::SecurityState {
            next_serial: 42,
            ..Default::default()
        };
        initialise_bootstrap(
            &council,
            members,
            Some(&security),
            Some(crate::council::CouncilSize::APPLIANCE),
        )
        .await
        .unwrap();
        assert_eq!(council.security_state().await.next_serial, 42);
        assert_eq!(
            council.council_size().await,
            Some(crate::council::CouncilSize::APPLIANCE)
        );
        council.shutdown().await.unwrap();
    }

    /// #3017: Bun's runtime teardown is bounded, and on a slow eMMC a
    /// pointer write takes seconds. Waiting for the council's stop must
    /// leave the newest committed pointer on disk, before that teardown
    /// can cut anything off.
    #[test]
    fn a_waited_council_stop_leaves_the_committed_pointer_on_disk_when_writes_are_slow() {
        use crate::council::durable_log::DurableLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        use openraft::storage::RaftLogStorage;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.redb");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (applied, finished) = runtime.block_on(async {
            let store = DurableLogStore::open(&path).unwrap();
            let flusher = store.committed_flusher();
            let router = InMemoryRaftRouter::new();
            let council = CouncilNode::new(
                1,
                CouncilConfig::default(),
                InMemoryRaftNetworkFactory::new(1, router.clone()),
                store.clone(),
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap();
            router.register(1, &council).await;
            let members = BTreeMap::from([(1, info("bootstrap", 9444))]);
            initialise_bootstrap(&council, members, None, None)
                .await
                .unwrap();
            // Bootstrap returns before the node has elected itself; under
            // load a write straight after it meets no leader (#3168).
            let elected = tokio::time::timeout(Duration::from_secs(10), async {
                while council.current_leader().await != Some(1) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(elected.is_ok(), "the one-node council never led");
            council
                .write(crate::council::types::RaftRequest::Noop)
                .await
                .unwrap();
            let applied = council.metrics().borrow().last_applied;
            // Slow from here on: the stop's own pointer write is what's timed.
            store.slow_pointer_writes(Duration::from_secs(2));
            drop(store);
            let shutdown = CancellationToken::new();
            let mut stop = spawn_council_stop(Arc::new(council), flusher, shutdown.clone());
            shutdown.cancel();
            let finished = stop.wait(Duration::from_secs(30)).await;
            (applied, finished)
        });
        assert!(finished, "the council's stop did not finish in time");
        // What Bun's main does next: a bounded teardown, which leaves a
        // write still in flight unfinished.
        runtime.shutdown_timeout(Duration::from_millis(100));

        let mut reopened = DurableLogStore::open(&path)
            .expect("the log store is closed once the council's stop is done");
        let (on_disk, last) = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let on_disk = reopened.read_committed().await.unwrap();
                let last = reopened.get_log_state().await.unwrap().last_log_id;
                (on_disk, last)
            });
        // A lone voter commits every entry it appends, so the newest pointer
        // names the log's last entry, at or past the write that was applied.
        assert!(on_disk >= applied, "{on_disk:?} is behind {applied:?}");
        assert_eq!(on_disk, last, "the newest committed pointer is on disk");
    }

    #[test]
    fn restored_peers_join_the_configured_seeds_once_each_without_this_node() {
        let configured: Vec<SocketAddr> = vec!["10.0.0.1:9443".parse().unwrap()];
        let member = |id: u64| {
            let addr = format!("10.0.0.{id}:9444").parse().unwrap();
            let name = format!("node-{id}");
            (id, CouncilNodeInfo { addr, name })
        };

        let seeds = with_restored_peers(configured.clone(), (1..=3).map(member).collect(), 2, 1);

        let expected: Vec<SocketAddr> = vec![
            "10.0.0.1:9443".parse().unwrap(),
            "10.0.0.3:9443".parse().unwrap(),
        ];
        assert_eq!(seeds, expected);
        assert_eq!(
            with_restored_peers(configured.clone(), Vec::new(), 2, 1),
            configured
        );
    }

    #[tokio::test]
    async fn a_store_without_a_membership_restores_no_members_and_does_not_wait() {
        // A node without a council seat: its store exists, and every restart
        // would pay for a wait here.
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        let council = CouncilNode::new(
            1,
            CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(1, InMemoryRaftRouter::new()),
            crate::council::log_store::MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        let started = std::time::Instant::now();
        assert!(restored_members(council.raft()).await.is_empty());
        assert!(started.elapsed() < Duration::from_secs(1));
        council.shutdown().await.unwrap();
    }

    async fn bootstrapped_council(
        log_store: crate::council::log_store::MemLogStore,
    ) -> CouncilNode {
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        let router = InMemoryRaftRouter::new();
        let council = CouncilNode::new(
            1,
            CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(1, router.clone()),
            log_store,
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(1, &council).await;
        let members = BTreeMap::from([(1, info("bootstrap", 9444))]);
        initialise_bootstrap(&council, members, None, None)
            .await
            .unwrap();
        council
    }

    #[tokio::test]
    async fn reconciler_finishes_a_promotion_its_bounded_operation_abandoned() {
        // #673: the reconciler's five-second bound dropped a promotion after
        // its joint step was proposed. The joint step committed later, the
        // uniform step was never proposed, and every later tick saw a change
        // "in flight" and planned nothing, so the third node never joined.
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        let config = stable_council_config();
        let router = InMemoryRaftRouter::new();
        let mut nodes = Vec::new();
        for id in 1..=2 {
            let council = CouncilNode::new(
                id,
                config.clone(),
                InMemoryRaftNetworkFactory::new(id, router.clone()),
                MemLogStore::new(),
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap();
            router.register(id, &council).await;
            nodes.push(council);
        }
        initialise_bootstrap(
            &nodes[0],
            BTreeMap::from([(1, info("node-1", 9001))]),
            None,
            None,
        )
        .await
        .unwrap();
        nodes[0].add_learner(2, info("node-2", 9002)).await.unwrap();
        router.partition(1, 2).await;
        let abandoned = tokio::time::timeout(
            Duration::from_millis(500),
            nodes[0].change_membership(BTreeSet::from([1, 2])),
        )
        .await;
        assert!(abandoned.is_err(), "the promotion should still be pending");
        router.heal().await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while nodes[0].unfinished_membership_change().is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the abandoned joint step committed");

        let (_membership_tx, mut membership_rx) = watch::channel(Vec::new());
        let config = CouncilReconcilerConfig::default();
        let mut tracker = HealthTracker::default();
        let mut throttle = DepositionThrottle::default();
        reconcile_council_once(
            &nodes[0],
            &mut membership_rx,
            1,
            1,
            &info("node-1", 9001),
            &config,
            &mut tracker,
            &mut throttle,
            &mut ReconcilerCandidates::default(),
            &BTreeSet::new(),
        )
        .await;

        let configs = nodes[0]
            .metrics()
            .borrow()
            .membership_config
            .membership()
            .get_joint_config()
            .clone();
        assert_eq!(configs, vec![BTreeSet::from([1, 2])]);
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn reconciler_grows_onto_slow_learners_without_waiting_for_their_catch_up() {
        // #779: on a slow disk, a new learner's catch-up takes as long as its
        // log gap needs. The reconciler waited for it inside its bounded
        // operation, so every add timed out. Each operation is now a few
        // commits; the catch-up runs between ticks, and promotion waits for
        // it.
        //
        // #2801: this test used to check that each operation finished inside
        // a 1 s bound, which a starved host broke without any bug. It now
        // checks the order of events instead: when the tick that adds a
        // learner returns, that learner is still further behind than
        // openraft's blocking add would wait for. An add that waited for the
        // catch-up can't return that early, however fast or slow the host.
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};

        // Long enough for a host that is only starved, short enough to fail
        // a hung reconciler with a message of its own before nextest's 60 s
        // limit ends the test.
        const HANG_GUARD: Duration = Duration::from_secs(50);
        const GAP: u64 = 8_000;

        let router = InMemoryRaftRouter::new();
        let names = ["node-1", "node-2", "node-3"];
        let mut nodes = Vec::new();
        for name in names {
            let id = raft_id_from_name(name);
            let log_store = MemLogStore::new();
            if name != "node-1" {
                // Half a millisecond per entry: at least four seconds to
                // replay the gap, however fast the host, and at least 1.5 s
                // before the learner is within openraft's catch-up threshold.
                log_store.slow_entry_writes(Duration::from_micros(500));
            }
            let node = CouncilNode::new(
                id,
                stable_council_config(),
                InMemoryRaftNetworkFactory::new(id, router.clone()),
                log_store,
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap();
            router.register(id, &node).await;
            nodes.push(node);
        }
        let self_id = raft_id_from_name("node-1");
        let self_info = info("node-1", 9444);
        nodes[0]
            .initialize(BTreeMap::from([(self_id, self_info.clone())]))
            .await
            .unwrap();
        tokio::time::timeout(HANG_GUARD, async {
            while !nodes[0].is_leader().await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("node-1 never led its own council");
        // A hundred writes at a time, so a slow host spends its time on the
        // catch-up under test, not on building the gap one commit at a time.
        for _ in 0..GAP / 100 {
            let writes = (0..100).map(|_| nodes[0].write(crate::council::RaftRequest::Noop));
            for written in futures_util::future::join_all(writes).await {
                written.unwrap();
            }
        }
        let leader_log = nodes[0].metrics().borrow().last_log_index.unwrap_or(0);
        // openraft's blocking `add_learner` returns once the learner trails
        // the leader by at most this many entries; the council doesn't change
        // it.
        let caught_up_lag = openraft::Config::default().replication_lag_threshold;
        assert!(
            leader_log > GAP && GAP > caught_up_lag,
            "the gap must be wider than a blocking add's catch-up threshold"
        );

        let now = Instant::now();
        let mut peer_a = snap("node-2", 9445, now);
        peer_a.first_seen = now - Duration::from_secs(600);
        let mut peer_b = snap("node-3", 9447, now);
        peer_b.first_seen = now - Duration::from_secs(600);
        let (_membership_tx, mut membership_rx) = watch::channel(vec![peer_a, peer_b]);

        let mut config = fast_reconciler_config();
        // The bound mustn't cut a waiting add short: an add that waited for
        // the catch-up has to show up as a learner that caught up, not as a
        // timeout that hid it.
        config.op_timeout = HANG_GUARD;
        config.selection.max_promotion_lag = 8;
        let mut tracker = HealthTracker::default();
        let mut deposition_throttle = DepositionThrottle::default();
        let mut candidates = ReconcilerCandidates::default();
        let no_pressure = BTreeSet::new();
        let expected: BTreeSet<u64> = names.iter().map(|n| raft_id_from_name(n)).collect();
        // Each learner, with how far its log matched the leader's when a
        // tick first returned with it in the membership.
        let mut matched_when_added: BTreeMap<u64, u64> = BTreeMap::new();
        tokio::time::timeout(HANG_GUARD, async {
            loop {
                reconcile_council_once(
                    &nodes[0],
                    &mut membership_rx,
                    1,
                    self_id,
                    &self_info,
                    &config,
                    &mut tracker,
                    &mut deposition_throttle,
                    &mut candidates,
                    &no_pressure,
                )
                .await;

                // Copy everything out of one borrow before the next
                // statement takes another (#1273).
                let (members, voters, replication) = {
                    let metrics = nodes[0].metrics().borrow().clone();
                    let membership = metrics.membership_config.membership();
                    (
                        membership
                            .nodes()
                            .map(|(id, _)| *id)
                            .collect::<BTreeSet<u64>>(),
                        membership.voter_ids().collect::<BTreeSet<u64>>(),
                        metrics.replication.clone().unwrap_or_default(),
                    )
                };
                // A learner counts as added at the first tick after which
                // the leader's metrics show it, at most one tick late.
                for added in members.into_iter().filter(|id| *id != self_id) {
                    matched_when_added.entry(added).or_insert_with(|| {
                        replication
                            .get(&added)
                            .copied()
                            .flatten()
                            .map_or(0, |log_id| log_id.index)
                    });
                }
                if voters == expected {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the council did not grow to 3 voters");

        let learners: BTreeSet<u64> = matched_when_added.keys().copied().collect();
        let expected_learners: BTreeSet<u64> = ["node-2", "node-3"]
            .iter()
            .map(|n| raft_id_from_name(n))
            .collect();
        assert_eq!(learners, expected_learners, "each peer joined as a learner");
        for (learner, matched) in &matched_when_added {
            assert!(
                leader_log.saturating_sub(*matched) > caught_up_lag,
                "adding learner {learner} returned with its log at {matched} of \
                 {leader_log}: the add waited for the catch-up"
            );
        }
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn raft_core_stopped_reports_a_failed_log_append() {
        // #480: a full disk fails the append, openraft stops its core, and
        // the node must find out rather than carry on not applying anything.
        let log_store = crate::council::log_store::MemLogStore::new();
        let council = bootstrapped_council(log_store.clone()).await;
        let shutdown = CancellationToken::new();
        let watcher = tokio::spawn(raft_core_stopped(
            council.raft().metrics(),
            shutdown.clone(),
        ));

        log_store.fail_appends();
        let security = crate::sesame::types::SecurityState::default();
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            seed_bootstrap_state(&council, &security),
        )
        .await;

        let reason = tokio::time::timeout(Duration::from_secs(10), watcher)
            .await
            .expect("the watcher noticed the stopped core")
            .unwrap()
            .expect("a stop before shutdown is a failure");
        assert!(reason.to_lowercase().contains("space"), "{reason}");
    }

    #[tokio::test]
    async fn raft_core_stopped_is_quiet_on_an_orderly_shutdown() {
        let council = bootstrapped_council(crate::council::log_store::MemLogStore::new()).await;
        let shutdown = CancellationToken::new();
        let watcher = tokio::spawn(raft_core_stopped(
            council.raft().metrics(),
            shutdown.clone(),
        ));
        shutdown.cancel();
        council.shutdown().await.unwrap();
        let reason = tokio::time::timeout(Duration::from_secs(5), watcher)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reason, None);
    }

    fn snap(name: &str, port: u16, now: Instant) -> MembershipSnapshot {
        MembershipSnapshot {
            node_id: NodeId::new(name),
            address: format!("127.0.0.1:{port}").parse().unwrap(),
            state: NodeState::Alive,
            incarnation: 1,
            is_council: false,
            is_leader: false,
            labels: BTreeMap::new().into(),
            first_seen: now,
            resources: None,
        }
    }

    fn info(name: &str, port: u16) -> CouncilNodeInfo {
        CouncilNodeInfo {
            addr: format!("127.0.0.1:{port}").parse().unwrap(),
            name: name.to_string(),
        }
    }

    fn directory_advertising_pressure(pressured: &[&str]) -> NodeDirectory {
        let mut dir = NodeDirectory::default();
        for name in pressured {
            dir.disk_pressured.insert(NodeId::new(*name));
        }
        dir
    }

    #[test]
    fn pressured_voter_ids_keeps_only_pressured_current_voters() {
        let voters: BTreeSet<u64> = ["v1", "v2", "v3"]
            .iter()
            .map(|n| raft_id_from_name(n))
            .collect();
        // v2 is pressured (a voter) and "spare" is pressured but NOT a voter.
        let directory = directory_advertising_pressure(&["v2", "spare"]);

        let pressured = pressured_voter_ids(&directory, &voters);
        assert_eq!(pressured, BTreeSet::from([raft_id_from_name("v2")]));
    }

    #[test]
    fn pressured_voter_ids_is_empty_when_no_voter_is_pressured() {
        let voters: BTreeSet<u64> = ["v1", "v2"].iter().map(|n| raft_id_from_name(n)).collect();
        // Only a non-voter advertises pressure.
        let directory = directory_advertising_pressure(&["spare"]);
        assert!(pressured_voter_ids(&directory, &voters).is_empty());
    }

    #[test]
    fn pressured_voter_ids_collects_multiple_pressured_voters() {
        let voters: BTreeSet<u64> = ["v1", "v2", "v3"]
            .iter()
            .map(|n| raft_id_from_name(n))
            .collect();
        let directory = directory_advertising_pressure(&["v1", "v3"]);
        let expected: BTreeSet<u64> = ["v1", "v3"].iter().map(|n| raft_id_from_name(n)).collect();
        assert_eq!(pressured_voter_ids(&directory, &voters), expected);
    }

    #[test]
    fn deposition_throttle_waits_for_an_election_to_settle() {
        let now = Instant::now();
        let cooldown = Duration::from_secs(1);
        let pressured = BTreeSet::from([7]);
        let mut throttle = DepositionThrottle::default();

        assert!(throttle.allow(7, now, cooldown));
        assert!(!throttle.allow(7, now + Duration::from_millis(999), cooldown));
        assert!(throttle.allow(7, now + cooldown, cooldown));

        // A leaderless election keeps the attempt throttled. Once another
        // leader wins, a later deposition gets a fresh first attempt.
        throttle.clear_when_resolved(None, &pressured);
        assert!(!throttle.allow(7, now + cooldown, cooldown));
        throttle.clear_when_resolved(Some(8), &pressured);
        assert!(throttle.allow(7, now + cooldown, cooldown));
    }

    #[test]
    fn directory_maps_self_and_gossip_members() {
        let now = Instant::now();
        let self_info = info("leader", 9444);
        let self_id = raft_id_from_name("leader");
        let snapshot = vec![snap("peer-a", 9445, now)];

        let directory = council_directory(&snapshot, self_id, &self_info, 1, now);

        // Self is present and always observed alive, whatever gossip says.
        let own = directory.get(&self_id).unwrap();
        assert_eq!(own.member.state, NodeState::Alive);
        assert_eq!(own.info.name, "leader");

        // The peer's Raft id and address derive from its gossip identity.
        let peer = directory.get(&raft_id_from_name("peer-a")).unwrap();
        assert_eq!(peer.node_id, NodeId::new("peer-a"));
        assert_eq!(peer.info.addr, "127.0.0.1:9446".parse().unwrap());
    }

    /// Raft timings for a council these tests only need as a stable
    /// leader. A heartbeat starved for a few hundred milliseconds on a busy
    /// or instrumented host would end a 200 ms election timeout and depose
    /// the leader the test took once; one to two seconds leaves room for
    /// that (#2801). Snapshots keep their defaults, so a learner catches up
    /// from the log, as the slow-learner test needs.
    fn stable_council_config() -> CouncilConfig {
        CouncilConfig {
            heartbeat_interval_ms: 50,
            election_timeout_min_ms: 1000,
            election_timeout_max_ms: 2000,
            ..CouncilConfig::default()
        }
    }

    /// How long a growth test drives ticks before it calls the council
    /// stuck. A hang guard, not a speed check: in-memory Raft on a busy
    /// host takes many times its quiet-host time, and 10-15 s failed
    /// healthy runs (#2955). Inside nextest's 60 s kill.
    const COUNCIL_GROWTH_HANG_GUARD: Duration = Duration::from_secs(40);

    /// Reconciler config with zero hysteresis so in-memory growth tests run
    /// fast; the windows themselves are covered by the planner unit tests.
    fn fast_reconciler_config() -> CouncilReconcilerConfig {
        CouncilReconcilerConfig {
            selection: CouncilSelectionConfig {
                min_node_age: Duration::from_secs(0),
                dead_window: Duration::from_secs(0),
                candidate_alive_window: Duration::from_secs(0),
                ..Default::default()
            },
            tick_interval: Duration::from_millis(50),
            op_timeout: Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn reconciler_ticks_grow_council_one_action_at_a_time() {
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};

        let router = InMemoryRaftRouter::new();
        let names = ["node-1", "node-2", "node-3"];
        let mut nodes = Vec::new();
        for name in names {
            let id = raft_id_from_name(name);
            let network = InMemoryRaftNetworkFactory::new(id, router.clone());
            let node = CouncilNode::new(
                id,
                stable_council_config(),
                network,
                MemLogStore::new(),
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap();
            router.register(id, &node).await;
            nodes.push(node);
        }

        // Bootstrap node-1 alone; it becomes leader of a 1-voter council.
        let self_id = raft_id_from_name("node-1");
        let self_info = info("node-1", 9444);
        let mut members = BTreeMap::new();
        members.insert(self_id, self_info.clone());
        nodes[0].initialize(members).await.unwrap();

        // Gossip sees the two peers, alive and warm.
        let now = Instant::now();
        let mut peer_a = snap("node-2", 9445, now);
        peer_a.first_seen = now - Duration::from_secs(600);
        let mut peer_b = snap("node-3", 9447, now);
        peer_b.first_seen = now - Duration::from_secs(600);
        let (_membership_tx, mut membership_rx) = watch::channel(vec![peer_a, peer_b]);

        // Drive ticks manually until the council reaches three voters. Each
        // tick performs at most one membership action.
        let config = fast_reconciler_config();
        let mut tracker = HealthTracker::default();
        let mut deposition_throttle = DepositionThrottle::default();
        let mut candidates = ReconcilerCandidates::default();
        let no_pressure = BTreeSet::new();
        let expected: BTreeSet<u64> = names.iter().map(|n| raft_id_from_name(n)).collect();
        let deadline = tokio::time::Instant::now() + COUNCIL_GROWTH_HANG_GUARD;
        loop {
            reconcile_council_once(
                &nodes[0],
                &mut membership_rx,
                1,
                self_id,
                &self_info,
                &config,
                &mut tracker,
                &mut deposition_throttle,
                &mut candidates,
                &no_pressure,
            )
            .await;

            let voters: BTreeSet<u64> = nodes[0]
                .metrics()
                .borrow()
                .membership_config
                .membership()
                .voter_ids()
                .collect();
            // The leader keeps its seat through every intermediate config.
            assert!(voters.contains(&self_id), "leader dropped from {voters:?}");
            if voters == expected {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "council did not grow to 3 voters; got {voters:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn reconciler_stops_growing_at_the_cluster_council_size() {
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};

        let router = InMemoryRaftRouter::new();
        let names = ["node-1", "node-2", "node-3", "node-4", "node-5"];
        let mut nodes = Vec::new();
        for name in names {
            let id = raft_id_from_name(name);
            let network = InMemoryRaftNetworkFactory::new(id, router.clone());
            let node = CouncilNode::new(
                id,
                stable_council_config(),
                network,
                MemLogStore::new(),
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap();
            router.register(id, &node).await;
            nodes.push(node);
        }

        // node-1 bootstraps with a three-voter council; gossip sees four
        // warm peers, enough for the default cap of seven to take them all.
        let self_id = raft_id_from_name("node-1");
        let self_info = info("node-1", 9444);
        initialise_bootstrap(
            &nodes[0],
            BTreeMap::from([(self_id, self_info.clone())]),
            None,
            Some(crate::council::CouncilSize::new(3).unwrap()),
        )
        .await
        .unwrap();
        let now = Instant::now();
        let peers: Vec<MembershipSnapshot> = names[1..]
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let mut peer = snap(name, 9445 + 2 * i as u16, now);
                peer.first_seen = now - Duration::from_secs(600);
                peer
            })
            .collect();
        let (_membership_tx, mut membership_rx) = watch::channel(peers);

        let config = fast_reconciler_config();
        let mut tracker = HealthTracker::default();
        let mut deposition_throttle = DepositionThrottle::default();
        let mut candidates = ReconcilerCandidates::default();
        let no_pressure = BTreeSet::new();
        let membership = |node: &CouncilNode| {
            let metrics = node.metrics().borrow().clone();
            let membership = metrics.membership_config.membership().clone();
            let voters: BTreeSet<u64> = membership.voter_ids().collect();
            let all: BTreeSet<u64> = membership.nodes().map(|(id, _)| *id).collect();
            (voters, all)
        };
        let deadline = tokio::time::Instant::now() + COUNCIL_GROWTH_HANG_GUARD;
        let mut settled_ticks = 0;
        while settled_ticks < 10 {
            reconcile_council_once(
                &nodes[0],
                &mut membership_rx,
                1,
                self_id,
                &self_info,
                &config,
                &mut tracker,
                &mut deposition_throttle,
                &mut candidates,
                &no_pressure,
            )
            .await;
            let (voters, all) = membership(&nodes[0]);
            assert!(voters.len() <= 3, "council grew past 3: {voters:?}");
            assert!(
                all.len() <= 3,
                "a fourth member joined as a learner: {all:?}"
            );
            if voters.len() == 3 {
                settled_ticks += 1;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "council did not reach 3 voters; got {voters:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// #1523: on a council at its cap, a disk-pressured voter still counts as
    /// present in gossip, so the planner used to find no seat free and no
    /// candidate to replace it with. The pressured seat is being given up,
    /// so the spare joins as a learner and is swapped in for it.
    #[tokio::test]
    async fn a_pressured_voter_on_a_full_council_is_replaced_by_a_spare() {
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};

        let router = InMemoryRaftRouter::new();
        let names = ["node-1", "node-2", "node-3", "node-4"];
        let mut nodes = Vec::new();
        for name in names {
            let id = raft_id_from_name(name);
            let network = InMemoryRaftNetworkFactory::new(id, router.clone());
            let node = CouncilNode::new(
                id,
                stable_council_config(),
                network,
                MemLogStore::new(),
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap();
            router.register(id, &node).await;
            nodes.push(node);
        }

        // A cap of three, so node-1..3 fill the council and node-4 waits as a
        // plain spare: the eight-node, seven-voter case of #1523, smaller.
        let self_id = raft_id_from_name("node-1");
        let self_info = info("node-1", 9444);
        initialise_bootstrap(
            &nodes[0],
            BTreeMap::from([(self_id, self_info.clone())]),
            None,
            Some(crate::council::CouncilSize::new(3).unwrap()),
        )
        .await
        .unwrap();
        let now = Instant::now();
        let peers: Vec<MembershipSnapshot> = names[1..]
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let mut peer = snap(name, 9445 + 2 * i as u16, now);
                peer.first_seen = now - Duration::from_secs(600);
                peer
            })
            .collect();
        let (_membership_tx, mut membership_rx) = watch::channel(peers);

        let config = fast_reconciler_config();
        let mut tracker = HealthTracker::default();
        let mut deposition_throttle = DepositionThrottle::default();
        let mut candidates = ReconcilerCandidates::default();
        let voters = |node: &CouncilNode| -> BTreeSet<u64> {
            node.metrics()
                .borrow()
                .membership_config
                .membership()
                .voter_ids()
                .collect()
        };
        let full: BTreeSet<u64> = names[..3].iter().map(|n| raft_id_from_name(n)).collect();
        let pressured_id = raft_id_from_name("node-2");
        let spare_id = raft_id_from_name("node-4");
        let mut pressure = BTreeSet::new();
        let deadline = tokio::time::Instant::now() + COUNCIL_GROWTH_HANG_GUARD;
        loop {
            reconcile_council_once(
                &nodes[0],
                &mut membership_rx,
                1,
                self_id,
                &self_info,
                &config,
                &mut tracker,
                &mut deposition_throttle,
                &mut candidates,
                &pressure,
            )
            .await;
            let seated = voters(&nodes[0]);
            if pressure.is_empty() && seated == full {
                // The council is full; now node-2's disk fills up.
                pressure.insert(pressured_id);
            }
            if !pressure.is_empty() && !seated.contains(&pressured_id) {
                assert!(seated.contains(&spare_id), "{seated:?}");
                assert_eq!(seated.len(), 3, "{seated:?}");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the pressured voter was never replaced; voters {seated:?}, pressure {pressure:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
    }

    /// Build a single-node in-memory council, initialised so it becomes leader.
    async fn single_bootstrap_council() -> CouncilNode {
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};

        let router = InMemoryRaftRouter::new();
        let id = 1u64;
        let network = InMemoryRaftNetworkFactory::new(id, router.clone());
        let node = CouncilNode::new(
            id,
            CouncilConfig::default(),
            network,
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(id, &node).await;
        let mut members = BTreeMap::new();
        members.insert(id, info("node-1", 9444));
        node.initialize(members).await.unwrap();
        node
    }

    #[tokio::test]
    async fn seed_bootstrap_state_writes_security_state_to_raft() {
        let council = single_bootstrap_council().await;
        let dir = std::env::temp_dir().join("rb-runtime-seed-write");
        std::fs::create_dir_all(&dir).unwrap();
        let init = crate::sesame::init::initialize_cluster("seedwrite", "node-1").unwrap();

        seed_bootstrap_state(&council, &init.security_state)
            .await
            .unwrap();

        let state = council.security_state().await;
        assert_eq!(state.certificate_authorities.len(), 4);
        assert!(state.cluster_age_keypair().is_some());
        assert!(state.oidc_signing_config.is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn seed_bootstrap_state_is_idempotent_on_reapply() {
        let council = single_bootstrap_council().await;
        let dir = std::env::temp_dir().join("rb-runtime-seed-idem");
        std::fs::create_dir_all(&dir).unwrap();
        let init = crate::sesame::init::initialize_cluster("seedidem", "node-1").unwrap();

        // The apply arm refuses a second seed, so re-seeding leaves the
        // first state in place.
        seed_bootstrap_state(&council, &init.security_state)
            .await
            .unwrap();
        seed_bootstrap_state(&council, &init.security_state)
            .await
            .unwrap();

        let state = council.security_state().await;
        assert_eq!(state.certificate_authorities.len(), 4);
        assert_eq!(
            state.age_keypairs.len(),
            init.security_state.age_keypairs.len()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn reconciler_tick_noop_with_no_candidates() {
        let council = single_bootstrap_council().await;
        let self_id = 1u64;
        let self_info = info("node-1", 9444);
        let (_membership_tx, mut membership_rx) = watch::channel(Vec::new());

        let config = fast_reconciler_config();
        let mut tracker = HealthTracker::default();
        let mut deposition_throttle = DepositionThrottle::default();
        let mut candidates = ReconcilerCandidates::default();
        // A couple of ticks with an empty gossip view: the single-voter
        // council must stay exactly as it is.
        let no_pressure = BTreeSet::new();
        for _ in 0..3 {
            reconcile_council_once(
                &council,
                &mut membership_rx,
                1,
                self_id,
                &self_info,
                &config,
                &mut tracker,
                &mut deposition_throttle,
                &mut candidates,
                &no_pressure,
            )
            .await;
        }

        let voters: BTreeSet<u64> = council
            .metrics()
            .borrow()
            .membership_config
            .membership()
            .voter_ids()
            .collect();
        assert_eq!(voters, BTreeSet::from([1]));
    }

    /// A three-voter in-memory council whose nodes are named `node-1..3`,
    /// returned with the index of its leader.
    async fn named_council_of_three() -> (Vec<CouncilNode>, usize) {
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};

        let router = InMemoryRaftRouter::new();
        let mut nodes = Vec::new();
        let mut members = BTreeMap::new();
        for (index, name) in ["node-1", "node-2", "node-3"].into_iter().enumerate() {
            let id = raft_id_from_name(name);
            let node = CouncilNode::new(
                id,
                stable_council_config(),
                InMemoryRaftNetworkFactory::new(id, router.clone()),
                MemLogStore::new(),
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap();
            router.register(id, &node).await;
            members.insert(id, info(name, 9444 + 2 * index as u16));
            nodes.push(node);
        }
        nodes[0].initialize(members).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(index) = nodes.iter().position(|node| {
                let metrics = node.raft().metrics().borrow().clone();
                metrics.current_leader == Some(metrics.id)
            }) {
                return (nodes, index);
            }
            assert!(tokio::time::Instant::now() < deadline, "no leader elected");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// One reconciler tick on `nodes[index]`, with gossip showing `alive`
    /// and `pressured` resigning under disk pressure.
    async fn tick_with_pressure(
        nodes: &[CouncilNode],
        index: usize,
        alive: &[usize],
        pressured: &BTreeSet<u64>,
    ) {
        let name = format!("node-{}", index + 1);
        let now = Instant::now();
        let peers = alive
            .iter()
            .filter(|peer| **peer != index)
            .map(|peer| {
                let mut peer = snap(&format!("node-{}", peer + 1), 9444 + 2 * *peer as u16, now);
                peer.first_seen = now - Duration::from_secs(600);
                peer
            })
            .collect();
        let (_membership_tx, mut membership_rx) = watch::channel(peers);
        reconcile_council_once(
            &nodes[index],
            &mut membership_rx,
            1,
            raft_id_from_name(&name),
            &info(&name, 9444 + 2 * index as u16),
            &fast_reconciler_config(),
            &mut HealthTracker::default(),
            &mut DepositionThrottle::default(),
            &mut ReconcilerCandidates::default(),
            pressured,
        )
        .await;
    }

    /// The deposed leader must not win the election its deposition starts
    /// (#755), so it holds its elections before any follower campaigns.
    #[tokio::test]
    async fn a_pressured_leader_holds_its_elections_before_it_is_deposed() {
        let (nodes, leader) = named_council_of_three().await;
        let leader_id = raft_id_from_name(&format!("node-{}", leader + 1));
        let pressured = BTreeSet::from([leader_id]);

        tick_with_pressure(&nodes, leader, &[0, 1, 2], &pressured).await;
        assert!(nodes[leader].elections_held());
        // The followers keep theirs: one of them has to win.
        for follower in (0..3).filter(|index| *index != leader) {
            assert!(!nodes[follower].elections_held());
        }
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_pressured_leader_with_no_healthy_successor_keeps_its_elections() {
        let (nodes, leader) = named_council_of_three().await;
        let leader_id = raft_id_from_name(&format!("node-{}", leader + 1));

        // Gossip sees neither follower, so nobody else could lead.
        tick_with_pressure(&nodes, leader, &[leader], &BTreeSet::from([leader_id])).await;
        assert!(!nodes[leader].elections_held());

        // Nor does a successor that is itself under pressure count.
        let everyone: BTreeSet<u64> = (1..=3)
            .map(|index| raft_id_from_name(&format!("node-{index}")))
            .collect();
        tick_with_pressure(&nodes, leader, &[0, 1, 2], &everyone).await;
        assert!(!nodes[leader].elections_held());
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
    }

    #[test]
    fn a_pressured_voter_is_never_chosen_to_depose_the_leader() {
        use crate::council::selection::MemberHealth;
        let now = Instant::now();
        let voters = BTreeSet::from([1, 2, 3]);
        let health: HashMap<u64, MemberHealth> = voters
            .iter()
            .map(|id| (*id, MemberHealth::Alive { since: now }))
            .collect();
        assert_eq!(
            pick_deposition_target(&voters, &health, 1, &BTreeSet::from([1])),
            Some(2)
        );
        assert_eq!(
            pick_deposition_target(&voters, &health, 1, &BTreeSet::from([1, 2])),
            Some(3)
        );
        assert_eq!(
            pick_deposition_target(&voters, &health, 1, &BTreeSet::from([1, 2, 3])),
            None
        );
    }
}
