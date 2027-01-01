//! High-level council node wrapper.
//!
//! Owns an `openraft::Raft<TypeConfig>` instance and provides a clean
//! API for the rest of Reliaburger to write desired state, query
//! leadership, and manage council membership.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use openraft::error::ClientWriteError;
use openraft::{ChangeMembers, Raft, RaftNetworkFactory};
use tokio::sync::watch;

use super::CouncilError;
use super::fence::{FenceSnapshot, RecoveryFence};
use super::handover::{ElectionHold, campaign_round, leader_after_handover};
#[cfg(test)]
use super::log_store::MemLogStore;
use super::return_hold::{
    LeaderContact, council_contact_window, out_of_touch, return_hold_cap, return_hold_grace,
};
use super::state_machine::CouncilStateMachine;
use super::types::{
    CouncilConfig, CouncilNodeInfo, CouncilResponse, DesiredState, RaftRequest, TypeConfig,
};
use crate::sesame::types::{CaRole, SerialNumber, SpiffeUri};

/// How long a leader gets to prove it leads before a request it serves
/// gives up: [`CouncilNode::confirm_leadership`]'s `within` on request
/// paths. One heartbeat round isn't enough, since on a loaded host a
/// settled leader's followers can answer it late (#1009, #1393, #1937).
pub const LEADER_CONFIRMATION: std::time::Duration = std::time::Duration::from_secs(3);

/// How long [`CouncilNode::write`] waits for a write to commit. A leader
/// that lost its quorum after it last proved it leads keeps a write
/// pending until a new term reaches it, which can be the whole partition;
/// past this the caller gets [`CouncilError::WriteTimedOut`] instead.
/// A healthy commit takes milliseconds; the margin is for fsync stalls
/// on a loaded host (#1902), matching the task-array write timeout.
pub const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How old the leader's security view may grow on a node with no Raft seat
/// before the node stops vouching that its token list is current (#2822).
/// Bun fetches the view every five seconds, so this is three missed
/// fetches.
pub const LEADER_VIEW_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(15);

/// How often [`CouncilNode::applied_api_token`] looks at the replica again.
const API_TOKEN_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// Result of signing a workload CSR.
#[derive(Debug, Clone)]
pub struct CsrSignResult {
    /// DER-encoded signed workload certificate.
    pub cert_der: Vec<u8>,
    /// DER-encoded Workload CA certificate.
    pub workload_ca_cert_der: Vec<u8>,
    /// DER-encoded Root CA certificate.
    pub root_ca_cert_der: Vec<u8>,
    /// Every trusted Workload CA and root, for the workload's `ca.pem`
    /// (F04 R2).
    pub ca_bundle_der: Vec<Vec<u8>>,
    /// OIDC JWT token (if OIDC config is present), with the
    /// `spiffe://<cluster>` audience: the one a workload hands to others.
    pub jwt_token: Option<String>,
    /// The same workload's JWT for the cluster API alone, with
    /// [`crate::sesame::oidc::api_audience`] (if OIDC config is present).
    pub api_jwt_token: Option<String>,
    /// Allocated serial number.
    pub serial: SerialNumber,
}

/// The Raft metrics type every council consumer watches.
pub type RaftMetrics = openraft::RaftMetrics<u64, CouncilNodeInfo>;

/// How the rest of the node should see `metrics` under `fence`: a fenced
/// node's council was replaced, so it names no leader and is no leader.
fn fenced_view(mut metrics: RaftMetrics, fence: &FenceSnapshot) -> RaftMetrics {
    if fence.fenced_by().is_some() {
        metrics.current_leader = None;
        metrics.state = openraft::ServerState::Follower;
    }
    metrics
}

// ---------------------------------------------------------------------------
// CouncilNode
// ---------------------------------------------------------------------------

/// A namespace's first secret key, as the node that proposed it saw the
/// state machine adopt it (#3409).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceKeyCreated {
    /// The namespace.
    pub namespace: String,
    /// Whether the key rode on the write that first named the namespace.
    /// `false` for one the catch-up loop made afterwards.
    pub with_namespace: bool,
}

/// The least time between two requests for an early security refresh
/// ([`CouncilNode::request_security_refresh`]).
pub const SECURITY_REFRESH_REQUEST_INTERVAL: Duration = Duration::from_secs(1);

/// How many adopted keys wait to be recorded before new ones are dropped.
const NAMESPACE_KEY_NOTICES: usize = 1024;

/// High-level wrapper around an openraft Raft instance.
///
/// Provides a clean API for writing desired state, querying
/// leadership, and managing council membership.
pub struct CouncilNode {
    raft: Raft<TypeConfig>,
    #[allow(dead_code)]
    raft_id: u64,
    state_machine: CouncilStateMachine,
    /// Order grant proposals against membership transitions on this leader.
    node_fault_membership: tokio::sync::Mutex<()>,
    /// When this node, as leader, last served each endpoint consumer.
    consumer_contacts: tokio::sync::Mutex<crate::onion::lease::ConsumerContacts>,
    /// When this node, as leader, last answered each node's failover
    /// address renewal (#2109).
    address_contacts: tokio::sync::Mutex<crate::address::contacts::AddressContacts>,
    /// When this node, as leader, last granted each standby-protected
    /// replica's writer lease, and the failovers it is committing (#2114).
    writer_contacts: tokio::sync::Mutex<crate::moves::writer_lease::WriterContacts>,
    /// The failovers this node, as leader, proposed and doesn't know the
    /// outcome of yet (#2114). Always taken after `writer_contacts`.
    pending_failovers: tokio::sync::Mutex<
        crate::moves::writer_lease::PendingFailovers<crate::standby::failover::FailoverChange>,
    >,
    /// What nodes have told this node, as leader, about their moves (#657).
    move_reports: tokio::sync::Mutex<std::collections::BTreeSet<crate::moves::node::MoveReport>>,
    /// Master secret for unwrapping CA private keys (in-memory only).
    wrapping_ikm: Option<[u8; 32]>,
    /// The recovery fence (#424) and the Raft metrics as the rest of the node
    /// should see them: a fenced node never claims a leader.
    fence: Option<(RecoveryFence, watch::Receiver<RaftMetrics>)>,
    /// Whether this voter is holding its elections while leadership moves
    /// off it (#755), or since it came back on its old log (#1524).
    election_hold: ElectionHold,
    /// Whether a leader's AppendEntries has reached this node since it
    /// started; the Raft transport notes it (#1524).
    leader_contact: LeaderContact,
    /// Whether this node's gossip view names a live leader other than
    /// itself, as the cluster runtime reports it (#1524).
    gossip_leader: watch::Sender<bool>,
    /// The leadership proof callers share, so a burst of requests doesn't
    /// send a burst of heartbeat rounds (#1441).
    leadership_proof: super::proof::SharedProof,
    /// The leader's [`node_view`](crate::sesame::types::SecurityState::node_view)
    /// of the security state, with the `[permission]` blocks that go with
    /// its tokens (#2538), for a node whose own replica holds none because
    /// it has no Raft seat (#1477). `None` until it has fetched one.
    leader_security_view: tokio::sync::RwLock<Option<crate::sesame::security_view::SecurityView>>,
    /// When this node last adopted the leader's view, or when it started if
    /// it never has. Only a node with no Raft seat adopts one.
    leader_view_adopted: watch::Sender<std::time::Instant>,
    /// Wakes the security refresh before its tick, for a node that was
    /// asked to open a value with a key it hasn't seen yet (#3409).
    security_refresh_wanted: tokio::sync::Notify,
    /// When a refresh was last asked for, in milliseconds since
    /// `refresh_clock`; `u64::MAX` until the first. An atomic, so every
    /// waiter on the node shares one limit without a lock.
    security_refresh_asked_ms: std::sync::atomic::AtomicU64,
    /// What `security_refresh_asked_ms` counts from.
    refresh_clock: std::time::Instant,
    /// First keys this node proposed that the state machine adopted, for
    /// whoever records them as audit events (#3409). Bounded: with nobody
    /// reading, the newest are dropped.
    namespace_keys_created: (
        tokio::sync::mpsc::Sender<NamespaceKeyCreated>,
        tokio::sync::Mutex<tokio::sync::mpsc::Receiver<NamespaceKeyCreated>>,
    ),
    /// Test hook: writes and linearizable reads never return, as they don't
    /// on a leader that has lost its quorum and not yet stepped down.
    #[cfg(test)]
    writes_hang: std::sync::atomic::AtomicBool,
    /// Test hook: every write that hung, with the moment it arrived.
    #[cfg(test)]
    hung_writes: std::sync::Mutex<Vec<(tokio::time::Instant, RaftRequest)>>,
    /// Test hook: how long each later write waits before it reaches Raft,
    /// in microseconds, as a slow commit would.
    #[cfg(test)]
    write_delay_micros: std::sync::atomic::AtomicU64,
    /// Test hook: how many times [`Self::desired_state`] cloned the whole
    /// desired state, so a loop can be shown not to (#1030).
    #[cfg(test)]
    full_desired_reads: std::sync::atomic::AtomicU64,
    /// Test hook: how many leadership proofs this node has run (#1441).
    #[cfg(test)]
    leadership_proofs: std::sync::atomic::AtomicU64,
    /// Test hook: leadership proofs running now, and the most ever at once.
    #[cfg(test)]
    proofs_in_flight: (std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64),
    /// Test hook: how many times a request has had to wait on the quorum,
    /// either a round [`Self::confirm_leadership`] failed and will retry or
    /// a write handed to Raft, so a test can heal a partition once a
    /// request is really waiting on it (#2955).
    #[cfg(test)]
    quorum_waits: watch::Sender<u64>,
    /// Test hook: the longest [`Self::confirm_leadership`] may wait, in
    /// microseconds, whatever `within` its caller passed; 0 means no cap. A
    /// test whose leader can never prove it leads sets this, so each request
    /// fails in a fraction of [`LEADER_CONFIRMATION`] (#2955).
    #[cfg(test)]
    confirmation_cap_micros: std::sync::atomic::AtomicU64,
}

/// Test hook: counts a leadership proof while it runs, including one a
/// caller's timeout cancels (#1441).
#[cfg(test)]
struct ProofInFlight<'a>(&'a std::sync::atomic::AtomicU64);

#[cfg(test)]
impl<'a> ProofInFlight<'a> {
    fn start(node: &'a CouncilNode) -> Self {
        use std::sync::atomic::Ordering;
        node.leadership_proofs.fetch_add(1, Ordering::SeqCst);
        let (now, most) = &node.proofs_in_flight;
        most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        Self(now)
    }
}

#[cfg(test)]
impl Drop for ProofInFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl CouncilNode {
    /// Create a new council node.
    ///
    /// This starts the Raft engine but does not initialise the
    /// cluster. Call `initialize()` on the first node, then use
    /// `add_learner()` + `change_membership()` from the leader to
    /// grow the council.
    pub async fn new<N, LS>(
        raft_id: u64,
        config: CouncilConfig,
        network: N,
        log_store: LS,
        state_machine: CouncilStateMachine,
        wrapping_ikm: Option<[u8; 32]>,
    ) -> Result<Self, CouncilError>
    where
        N: RaftNetworkFactory<TypeConfig>,
        LS: openraft::storage::RaftLogStorage<TypeConfig>,
    {
        // A saved vote means this node has been in a council before: it's
        // back on its old log, and starts with its elections held (#1524).
        let mut log_store = log_store;
        let returning = log_store
            .read_vote()
            .await
            .map_err(|e| CouncilError::Fatal(e.to_string()))?
            .is_some();
        let mut openraft_config = config.to_openraft_config();
        openraft_config.enable_elect = !returning;
        let raft_config = Arc::new(
            openraft_config
                .validate()
                .map_err(|e| CouncilError::InitError(e.to_string()))?,
        );
        let election_timeout_max = Duration::from_millis(raft_config.election_timeout_max);

        let raft = Raft::new(
            raft_id,
            raft_config,
            network,
            log_store,
            state_machine.clone(),
        )
        .await
        .map_err(|e| CouncilError::Fatal(e.to_string()))?;

        let election_hold = ElectionHold::new(raft.clone(), raft_id, returning);
        let leader_contact = LeaderContact::new();
        let gossip_leader = watch::Sender::new(false);
        if returning {
            election_hold.hold_on_return(
                leader_contact.subscribe(),
                gossip_leader.subscribe(),
                return_hold_grace(election_timeout_max),
                return_hold_cap(election_timeout_max),
            );
        }
        Ok(Self {
            raft,
            raft_id,
            election_hold,
            leader_contact,
            gossip_leader,
            leadership_proof: super::proof::SharedProof::new(),
            leader_security_view: tokio::sync::RwLock::new(None),
            leader_view_adopted: watch::Sender::new(std::time::Instant::now()),
            security_refresh_wanted: tokio::sync::Notify::new(),
            security_refresh_asked_ms: std::sync::atomic::AtomicU64::new(u64::MAX),
            refresh_clock: std::time::Instant::now(),
            namespace_keys_created: {
                let (sender, receiver) = tokio::sync::mpsc::channel(NAMESPACE_KEY_NOTICES);
                (sender, tokio::sync::Mutex::new(receiver))
            },
            state_machine,
            node_fault_membership: tokio::sync::Mutex::new(()),
            consumer_contacts: tokio::sync::Mutex::new(crate::onion::lease::ConsumerContacts::new(
                std::time::Instant::now(),
            )),
            move_reports: tokio::sync::Mutex::new(std::collections::BTreeSet::new()),
            address_contacts: tokio::sync::Mutex::new(
                crate::address::contacts::AddressContacts::new(),
            ),
            writer_contacts: tokio::sync::Mutex::new(
                crate::moves::writer_lease::WriterContacts::new(),
            ),
            pending_failovers: tokio::sync::Mutex::new(Default::default()),
            wrapping_ikm,
            fence: None,
            #[cfg(test)]
            writes_hang: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            hung_writes: std::sync::Mutex::new(Vec::new()),
            #[cfg(test)]
            write_delay_micros: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            full_desired_reads: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            leadership_proofs: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            proofs_in_flight: Default::default(),
            #[cfg(test)]
            quorum_waits: watch::Sender::new(0),
            #[cfg(test)]
            confirmation_cap_micros: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Put this node behind a recovery fence (#424), shared with its Raft
    /// transport. Once the fence closes, writes and linearizable reads are
    /// refused, and [`metrics`](Self::metrics) stops naming any leader, so
    /// the leader hint, placement and every leader-only loop stand down.
    ///
    /// Spawns the task that filters the metrics, so call it on the runtime.
    pub fn with_recovery_fence(mut self, fence: RecoveryFence) -> Self {
        let mut raw = self.raft.metrics();
        let mut fence_rx = fence.subscribe();
        // Each borrow is copied out in its own statement, so the metrics
        // and fence borrows are never held together (#1273, #1433).
        let metrics = raw.borrow().clone();
        let snapshot = *fence_rx.borrow();
        let (filtered_tx, filtered_rx) = watch::channel(fenced_view(metrics, &snapshot));
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = raw.changed() => if changed.is_err() { break },
                    changed = fence_rx.changed() => if changed.is_err() { break },
                }
                let metrics = raw.borrow().clone();
                let snapshot = *fence_rx.borrow();
                let view = fenced_view(metrics, &snapshot);
                if filtered_tx.send(view).is_err() {
                    break;
                }
            }
        });
        self.fence = Some((fence, filtered_rx));
        self
    }

    /// This node's recovery fence, when it runs behind one.
    pub fn recovery_fence(&self) -> Option<&RecoveryFence> {
        self.fence.as_ref().map(|(fence, _)| fence)
    }

    /// The fence error, when this node is fenced.
    fn fenced_error(&self) -> Option<CouncilError> {
        let snapshot = self.recovery_fence()?.snapshot();
        if snapshot.split_with().is_some() {
            return Some(CouncilError::Split {
                epoch: snapshot.epoch,
            });
        }
        snapshot
            .fenced_by()
            .map(|newer_epoch| CouncilError::Fenced {
                epoch: snapshot.epoch,
                newer_epoch,
            })
    }

    /// Test hook: watch how many times a request has waited on the quorum.
    #[cfg(test)]
    pub(crate) fn quorum_waits(&self) -> watch::Receiver<u64> {
        self.quorum_waits.subscribe()
    }

    /// Test hook: from now on [`Self::confirm_leadership`] waits at most
    /// `cap`, whatever its caller asked for.
    #[cfg(test)]
    pub(crate) fn cap_leader_confirmation(&self, cap: Duration) {
        let micros = u64::try_from(cap.as_micros()).unwrap_or(u64::MAX);
        self.confirmation_cap_micros
            .store(micros, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test hook: from now on every write and linearizable read hangs.
    #[cfg(test)]
    pub(crate) fn hang_writes(&self) {
        self.writes_hang
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test hook: the writes that have hung since [`Self::hang_writes`], in
    /// arrival order.
    #[cfg(test)]
    pub(crate) fn hung_writes(&self) -> Vec<(tokio::time::Instant, RaftRequest)> {
        self.hung_writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Test hook: make every later write take `delay` longer to commit.
    #[cfg(test)]
    pub(crate) fn slow_writes(&self, delay: Duration) {
        let micros = u64::try_from(delay.as_micros()).unwrap_or(u64::MAX);
        self.write_delay_micros
            .store(micros, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    async fn hang_write_if_asked(&self, request: &RaftRequest) {
        let delay = self
            .write_delay_micros
            .load(std::sync::atomic::Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_micros(delay)).await;
        }
        if self.writes_hang.load(std::sync::atomic::Ordering::SeqCst) {
            // A plain mutex in a test hook: the guard is a temporary,
            // dropped before the await below.
            self.hung_writes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((tokio::time::Instant::now(), request.clone()));
            std::future::pending::<()>().await;
        }
    }

    #[cfg(test)]
    async fn hang_if_asked(&self) {
        if self.writes_hang.load(std::sync::atomic::Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
    }

    /// Initialise the cluster with an initial set of members.
    ///
    /// Call this once on the very first node (with itself as the only
    /// member). It becomes leader immediately (quorum of 1 = itself).
    pub async fn initialize(
        &self,
        members: BTreeMap<u64, CouncilNodeInfo>,
    ) -> Result<(), CouncilError> {
        self.raft
            .initialize(members)
            .await
            .map_err(|e| CouncilError::InitError(e.to_string()))?;
        Ok(())
    }

    /// Write a request to the Raft log, waiting at most [`WRITE_TIMEOUT`]
    /// for it to commit.
    ///
    /// Returns `ForwardToLeader` if this node is not the leader, and
    /// `WriteTimedOut` if the write didn't commit in time. A timed-out
    /// write may still commit later.
    pub async fn write(&self, request: RaftRequest) -> Result<CouncilResponse, CouncilError> {
        self.write_within(WRITE_TIMEOUT, request).await
    }

    /// [`Self::write`] with a deadline of the caller's choosing, for a loop
    /// that must get back to its other work sooner.
    pub async fn write_within(
        &self,
        deadline: Duration,
        request: RaftRequest,
    ) -> Result<CouncilResponse, CouncilError> {
        // Dropping openraft's pending `client_write` only stops waiting for
        // its answer: the entry, if proposed, still commits or is lost by
        // Raft's own rules, so the outcome is unknown rather than undone.
        tokio::time::timeout(deadline, self.write_unbounded(request))
            .await
            .unwrap_or(Err(CouncilError::WriteTimedOut { waited: deadline }))
    }

    async fn write_unbounded(&self, request: RaftRequest) -> Result<CouncilResponse, CouncilError> {
        #[cfg(test)]
        self.hang_write_if_asked(&request).await;
        if let Some(error) = self.fenced_error() {
            return Err(error);
        }
        #[cfg(test)]
        self.quorum_waits.send_modify(|waits| *waits += 1);
        // A key the caller attached itself is one made after its namespace.
        let with_namespace = !matches!(request, RaftRequest::WithNamespaceKeys { .. });
        let request = self.with_namespace_keys(request).await?;
        let carried: Vec<(String, String)> = match &request {
            RaftRequest::WithNamespaceKeys { keys, .. } => keys
                .iter()
                .filter_map(|keypair| match &keypair.scope {
                    crate::sesame::types::AgeKeyScope::Namespace(namespace) => {
                        Some((namespace.clone(), keypair.public_key.clone()))
                    }
                    crate::sesame::types::AgeKeyScope::ClusterWide => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        // An entry no AppendEntries frame can carry would never replicate,
        // and every later commit would wait behind it (#2370).
        let bytes = super::types::json_len(&request);
        if bytes > super::types::MAX_ENTRY_BYTES {
            return Err(CouncilError::EntryTooLarge {
                bytes,
                limit: super::types::MAX_ENTRY_BYTES,
            });
        }
        let _membership = if matches!(
            &request,
            RaftRequest::ReserveNodeFault { .. } | RaftRequest::DecommissionNode { .. }
        ) {
            Some(self.node_fault_membership.lock().await)
        } else {
            None
        };
        let result = self.raft.client_write(request).await;
        match result {
            Ok(resp) => {
                if !carried.is_empty() {
                    self.report_namespace_keys(carried, with_namespace).await;
                }
                Ok(resp.data)
            }
            Err(e) => match e {
                openraft::error::RaftError::APIError(ClientWriteError::ForwardToLeader(fwd)) => {
                    Err(CouncilError::ForwardToLeader {
                        leader: fwd.leader_node.map(|node| node.name),
                    })
                }
                other => Err(CouncilError::WriteFailed(other.to_string())),
            },
        }
    }

    /// `request`, carrying the first secret key of each namespace it names
    /// that has none yet (#3409).
    ///
    /// Every namespace has a key of its own from the entry that first
    /// names it, so there's never a moment in which its values could only
    /// be sealed for some other key. Apply must be deterministic and can't
    /// roll a key, so the proposer does it here, on the way into the log.
    /// The check reads this node's applied state, which can trail what's
    /// committed; a second key for a namespace is dropped at apply.
    ///
    /// A node without the wrapping key can't wrap a private key. It leaves
    /// the request alone, and [`crate::bun::namespace_keys`] catches up.
    async fn with_namespace_keys(&self, request: RaftRequest) -> Result<RaftRequest, CouncilError> {
        let Some(ikm) = self.wrapping_ikm() else {
            return Ok(request);
        };
        if matches!(request, RaftRequest::WithNamespaceKeys { .. }) {
            return Ok(request);
        }
        // One look at the applied state: which namespaces the write names
        // (a proposal's, by its id), and which of them have no key.
        let named = self
            .state_machine
            .read_desired(|state| {
                let mut named = request.namespaces_named_in(state);
                named.retain(|namespace| !state.security_state.has_namespace_key(namespace));
                named
            })
            .await;
        if named.is_empty() {
            return Ok(request);
        }
        let mut keys = Vec::with_capacity(named.len());
        for namespace in named {
            let scope = crate::sesame::types::AgeKeyScope::Namespace(namespace.clone());
            let (keypair, _identity) = crate::sesame::secret::generate_age_keypair(scope, ikm, 0)
                .map_err(|error| {
                CouncilError::WriteFailed(format!(
                    "creating namespace {namespace}'s secret key failed: {error}"
                ))
            })?;
            keys.push(keypair);
        }
        Ok(RaftRequest::WithNamespaceKeys {
            keys,
            change: Box::new(request),
        })
    }

    /// Note each of `carried` (namespace, public key) that the state machine
    /// adopted, for the audit log.
    ///
    /// Only the node that proposed a key gets here, and only a key that won
    /// is noted, so each namespace's first key is recorded once however
    /// many council members apply it. A write whose caller stopped waiting
    /// (`WriteTimedOut`) never gets here, and a key it committed goes
    /// unrecorded.
    async fn report_namespace_keys(&self, carried: Vec<(String, String)>, with_namespace: bool) {
        let security = self.local_security_state().await;
        for (namespace, public_key) in carried {
            let scope = crate::sesame::types::AgeKeyScope::Namespace(namespace.clone());
            let adopted = security
                .age_keypairs
                .iter()
                .any(|keypair| keypair.scope == scope && keypair.public_key == public_key);
            if adopted {
                // Full only when nobody records them: drop, don't wait.
                let _ = self.namespace_keys_created.0.try_send(NamespaceKeyCreated {
                    namespace,
                    with_namespace,
                });
            }
        }
    }

    /// The next first key this node proposed and the state machine adopted.
    /// Waits until there is one.
    pub async fn next_namespace_key_created(&self) -> Option<NamespaceKeyCreated> {
        self.namespace_keys_created.1.lock().await.recv().await
    }

    /// Every such key noted so far and not yet taken, without waiting.
    pub async fn take_namespace_keys_created(&self) -> Vec<NamespaceKeyCreated> {
        let mut receiver = self.namespace_keys_created.1.lock().await;
        let mut taken = Vec::new();
        while let Ok(created) = receiver.try_recv() {
            taken.push(created);
        }
        taken
    }

    /// Ask for the security refresh to run now instead of at its next tick.
    /// It's a request, not a wait: the caller carries on. Returns whether
    /// this call asked.
    ///
    /// At most one request every [`SECURITY_REFRESH_REQUEST_INTERVAL`] gets
    /// through, for the whole node. A launch waiting for a key looks again
    /// four times a second, and an app with an instance on every node does
    /// that from every node at once: each refresh is a request to the
    /// leader, and the key isn't there any sooner for being asked for
    /// more often.
    pub fn request_security_refresh(&self) -> bool {
        self.request_security_refresh_at(std::time::Instant::now())
    }

    fn request_security_refresh_at(&self, now: std::time::Instant) -> bool {
        use std::sync::atomic::Ordering;
        let now_ms = u64::try_from(
            now.saturating_duration_since(self.refresh_clock)
                .as_millis(),
        )
        .unwrap_or(u64::MAX - 1);
        let interval_ms =
            u64::try_from(SECURITY_REFRESH_REQUEST_INTERVAL.as_millis()).unwrap_or(u64::MAX);
        // One atomic step, so two waiters asking at once get one request.
        let asked = self
            .security_refresh_asked_ms
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |last| {
                (last == u64::MAX || now_ms.saturating_sub(last) >= interval_ms).then_some(now_ms)
            })
            .is_ok();
        if asked {
            self.security_refresh_wanted.notify_one();
        }
        asked
    }

    /// What wakes the security refresh early (see
    /// [`Self::request_security_refresh`]).
    pub fn security_refresh_wanted(&self) -> &tokio::sync::Notify {
        &self.security_refresh_wanted
    }

    /// Return the current leader's node ID, if known.
    pub async fn current_leader(&self) -> Option<u64> {
        if self.fenced_error().is_some() {
            return None;
        }
        self.raft.current_leader().await
    }

    /// Return `true` if this node is the current leader, proved by a quorum
    /// answering a heartbeat sent after this call.
    ///
    /// Concurrent callers share one proof at a time (#1441): a caller that
    /// arrives while one runs waits for the next, which every caller that
    /// arrived meanwhile shares.
    pub async fn is_leader(&self) -> bool {
        if self.fenced_error().is_some() {
            return false;
        }
        self.leadership_proof
            .run(|| async {
                #[cfg(test)]
                let _in_flight = ProofInFlight::start(self);
                self.raft.ensure_linearizable().await.is_ok()
            })
            .await
    }

    /// Return `true` once this node proves it leads, trying until `within`
    /// passes while it still believes it leads.
    ///
    /// One [`is_leader`](Self::is_leader) round gives each follower a single
    /// heartbeat interval to answer. On a loaded host both can miss it, and
    /// a settled leader then reads as "not leader" (#1009). A node that
    /// names another voter, or no leader at all, returns `false` straight
    /// away: it has nothing to confirm.
    pub async fn confirm_leadership(&self, within: std::time::Duration) -> bool {
        #[cfg(test)]
        let within = match self
            .confirmation_cap_micros
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            0 => within,
            cap => within.min(Duration::from_micros(cap)),
        };
        let deadline = tokio::time::Instant::now() + within;
        let retry_pause = std::time::Duration::from_millis(self.raft.config().heartbeat_interval);
        loop {
            match tokio::time::timeout_at(deadline, self.is_leader()).await {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => return false,
            }
            let believes_it_leads = {
                let metrics = self.metrics();
                let metrics = metrics.borrow();
                metrics.current_leader == Some(metrics.id)
            };
            if !believes_it_leads || tokio::time::Instant::now() + retry_pause >= deadline {
                return false;
            }
            #[cfg(test)]
            self.quorum_waits.send_modify(|waits| *waits += 1);
            tokio::time::sleep(retry_pause).await;
        }
    }

    /// Stop this voter campaigning until another voter leads or `until`
    /// passes (#755).
    ///
    /// openraft 0.9 has no leadership transfer: another voter's campaign
    /// deposes the leader, but the election that follows favours the longest
    /// log, which is usually the old leader's. A leader that must give way
    /// holds its elections first, so it can't win that election. It still
    /// votes, and it still leads until a higher term deposes it. Calling this
    /// again pushes the deadline out.
    pub fn hold_elections_until(&self, until: std::time::Instant) {
        self.election_hold.hold_until(until);
    }

    /// Whether this voter is holding its elections
    /// ([`hold_elections_until`](Self::hold_elections_until)).
    pub fn elections_held(&self) -> bool {
        self.election_hold.is_held()
    }

    /// Whether this node is still holding the elections it started holding
    /// because it came back on its old log (#1524, see
    /// [`return_hold`](super::return_hold)).
    pub fn elections_held_on_return(&self) -> bool {
        self.election_hold.is_held_on_return()
    }

    /// The signal the Raft transport notes when a leader's AppendEntries
    /// arrives. Hand it to the RPC server serving this node.
    pub fn leader_contact(&self) -> LeaderContact {
        self.leader_contact.clone()
    }

    /// Report whether this node's gossip view names a live leader other
    /// than itself. While it does, a returning node keeps holding its
    /// elections past the startup grace, up to the cap.
    pub fn report_gossip_leader(&self, live_leader: bool) {
        self.gossip_leader
            .send_if_modified(|current| std::mem::replace(current, live_leader) != live_leader);
    }

    /// Campaign until a voter other than `previous` leads, and return it.
    ///
    /// The first campaign deposes `previous` at a higher term. Followers
    /// refuse every candidate while the leader lease runs, so this campaigns
    /// again each [`campaign_round`] until leadership moves. The winner may
    /// be another voter with a longer log than this one; Raft's vote rule
    /// picks it, and that's still a handover. `previous` should be holding
    /// its elections, or it may win the election its deposition starts.
    pub async fn campaign_until_leadership_moves(
        &self,
        previous: Option<u64>,
        deadline: std::time::Instant,
    ) -> Result<u64, CouncilError> {
        if let Some(error) = self.fenced_error() {
            return Err(error);
        }
        let started = std::time::Instant::now();
        let round = campaign_round(std::time::Duration::from_millis(
            self.raft.config().election_timeout_max,
        ));
        let mut metrics = self.raft.metrics();
        loop {
            let leader = metrics.borrow().current_leader;
            if let Some(leader) = leader_after_handover(previous, leader) {
                return Ok(leader);
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                let previous = previous
                    .and_then(|id| {
                        let metrics = metrics.borrow();
                        let membership = metrics.membership_config.membership();
                        membership.get_node(&id).map(|node| node.name.clone())
                    })
                    .unwrap_or_else(|| "no known leader".to_string());
                return Err(CouncilError::HandoverTimedOut {
                    previous,
                    waited: now.duration_since(started),
                });
            }
            self.raft
                .trigger()
                .elect()
                .await
                .map_err(|e| CouncilError::Fatal(e.to_string()))?;
            let round_end = tokio::time::Instant::from_std((now + round).min(deadline));
            let moved =
                metrics.wait_for(|m| leader_after_handover(previous, m.current_leader).is_some());
            // A timeout ends the round; a closed watch means Raft stopped, and
            // the next campaign reports that.
            let _ = tokio::time::timeout_at(round_end, moved).await;
        }
    }

    /// The leader's volatile record of when it last served each endpoint
    /// consumer. Serving a consumer and discharging one both take this lock,
    /// so a discharge can never race a poll that renews the same lease.
    pub fn consumer_contacts(&self) -> &tokio::sync::Mutex<crate::onion::lease::ConsumerContacts> {
        &self.consumer_contacts
    }

    /// The leader's volatile record of failover address renewals (#2109).
    /// The renewal handler and the assigner both take this lock.
    pub fn address_contacts(
        &self,
    ) -> &tokio::sync::Mutex<crate::address::contacts::AddressContacts> {
        &self.address_contacts
    }

    /// The leader's volatile record of writer-lease grants and failovers in
    /// flight (#2114). The renewal handler takes this lock after its
    /// leadership proof; a failover takes it before it commits.
    pub fn writer_contacts(
        &self,
    ) -> &tokio::sync::Mutex<crate::moves::writer_lease::WriterContacts> {
        &self.writer_contacts
    }

    /// The failovers this node proposed as leader whose outcome it doesn't
    /// know yet (#2114). Take it only while holding
    /// [`writer_contacts`](Self::writer_contacts), never the other way round.
    pub fn pending_failovers(
        &self,
    ) -> &tokio::sync::Mutex<
        crate::moves::writer_lease::PendingFailovers<crate::standby::failover::FailoverChange>,
    > {
        &self.pending_failovers
    }

    /// The leader's volatile record of what nodes report about their moves
    /// (#657). The report handler and the move loop both take this lock.
    pub fn move_reports(
        &self,
    ) -> &tokio::sync::Mutex<std::collections::BTreeSet<crate::moves::node::MoveReport>> {
        &self.move_reports
    }

    /// The Raft term this node currently knows.
    pub fn current_term(&self) -> u64 {
        self.raft.metrics().borrow().current_term
    }

    /// Subscribe to Raft metrics changes.
    ///
    /// Behind a recovery fence, a fenced node's metrics name no leader.
    pub fn metrics(&self) -> watch::Receiver<RaftMetrics> {
        match &self.fence {
            Some((_, filtered)) => filtered.clone(),
            None => self.raft.metrics(),
        }
    }

    /// Observe committed requested and completed GitOps trigger generations.
    pub fn gitops_trigger_updates(&self) -> watch::Receiver<(u64, u64)> {
        self.state_machine.gitops_trigger_updates()
    }

    /// Observe the API tokens this node's replica has applied: a receiver
    /// sees each change as it's applied. A node with no Raft seat reads the
    /// leader's view instead (see [`Self::api_tokens`]), which this doesn't
    /// announce.
    pub fn api_token_updates(&self) -> watch::Receiver<Vec<crate::sesame::types::ApiToken>> {
        self.state_machine.api_token_updates()
    }

    /// Observe the ACME state this node's replica has applied (#1667): the
    /// challenges its ingress answers and the certificates it serves.
    pub fn acme_updates(&self) -> watch::Receiver<std::sync::Arc<crate::wrapper::acme::AcmeState>> {
        self.state_machine.acme_updates()
    }

    /// Read the current desired state from the state machine.
    ///
    /// This copies the whole state (cheaply since #2435, but it still holds
    /// every collection). It's for callers that need all of it, the
    /// scheduler tick and the backup; a caller that wants one field uses
    /// [`Self::read_desired`] or an accessor built on it.
    pub async fn desired_state(&self) -> DesiredState {
        #[cfg(test)]
        self.full_desired_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.state_machine.desired_state().await
    }

    /// Test hook: how many whole-state clones [`Self::desired_state`] has
    /// made on this node.
    #[cfg(test)]
    pub(crate) fn full_desired_reads(&self) -> u64 {
        self.full_desired_reads
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Borrow the local desired state for `read`, without cloning all of
    /// it. Follower-local, like [`Self::desired_state`].
    pub async fn read_desired<T>(&self, read: impl FnOnce(&DesiredState) -> T) -> T {
        self.state_machine.read_desired(read).await
    }

    /// Establish an applied log barrier before inspecting fault ownership.
    /// A timed-out grant write may still commit. A following no-op must apply
    /// first, so dropping the caller's future cannot hide that reservation.
    async fn guard_membership_change(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, CouncilError> {
        let guard = self.node_fault_membership.lock().await;
        self.write(RaftRequest::Noop).await?;
        if self
            .read_desired(|state| state.node_fault_reservations.active.is_some())
            .await
        {
            return Err(CouncilError::WriteFailed(
                "membership change waits for node fault reversal".into(),
            ));
        }
        Ok(guard)
    }

    /// Add a learner node to the cluster.
    ///
    /// The learner receives log replication but does not vote. This returns
    /// once the membership entry that adds it has committed, which takes the
    /// existing voters a commit or two. It does not wait for the learner to
    /// catch up: on a slow disk that takes as long as the learner's log gap
    /// needs (#779). Replication carries on in the background; promote the
    /// learner with `change_membership()` once its replication metrics show
    /// it close behind the leader, as the council planner does.
    pub async fn add_learner(&self, id: u64, info: CouncilNodeInfo) -> Result<(), CouncilError> {
        let _guard = self.guard_membership_change().await?;
        if self
            .security_state()
            .await
            .crl
            .retired_nodes
            .contains_key(&info.name)
        {
            return Err(CouncilError::WriteFailed("node identity is retired".into()));
        }
        self.raft
            .add_learner(id, info, false)
            .await
            .map_err(|e| CouncilError::WriteFailed(e.to_string()))?;
        Ok(())
    }

    /// Change the voter set of the cluster.
    ///
    /// All nodes in `members` must already be learners (added via
    /// `add_learner()`). Nodes not in `members` are demoted to
    /// learners (retained, not removed).
    pub async fn change_membership(&self, members: BTreeSet<u64>) -> Result<(), CouncilError> {
        let _guard = self.guard_membership_change().await?;
        self.refuse_retired_voters(&members).await?;
        self.raft
            .change_membership(ChangeMembers::ReplaceAllVoters(members), true)
            .await
            .map_err(|e| CouncilError::WriteFailed(e.to_string()))?;
        Ok(())
    }

    /// Change the voter set, dropping demoted voters from the membership
    /// entirely rather than retaining them as learners.
    ///
    /// The self-healing reconciler uses this to evict dead voters: the
    /// joint-consensus change commits with a majority of both the old and
    /// new configurations, so it never waits on the evicted node's vote.
    pub async fn change_membership_evicting(
        &self,
        members: BTreeSet<u64>,
    ) -> Result<(), CouncilError> {
        let _guard = self.guard_membership_change().await?;
        self.refuse_retired_voters(&members).await?;
        self.raft
            .change_membership(ChangeMembers::ReplaceAllVoters(members), false)
            .await
            .map_err(|e| CouncilError::WriteFailed(e.to_string()))?;
        Ok(())
    }

    /// The voter set a committed but unfinished membership change is heading
    /// for, or `None` when the membership is uniform or its joint step has
    /// not committed yet.
    ///
    /// openraft changes voters in two steps, and the second (uniform) step is
    /// proposed by the caller's future once the joint step commits. A caller
    /// that gives up in between, such as the council reconciler's bounded
    /// operation, leaves the council in the joint config, and nothing in
    /// openraft finishes it (#673).
    pub fn unfinished_membership_change(&self) -> Option<BTreeSet<u64>> {
        let metrics = self.metrics().borrow().clone();
        let configs = metrics.membership_config.membership().get_joint_config();
        if configs.len() < 2 {
            return None;
        }
        let membership_index = metrics.membership_config.log_id().map(|id| id.index);
        let applied_index = metrics.last_applied.map(|id| id.index);
        if applied_index < membership_index {
            return None;
        }
        configs.last().cloned()
    }

    /// Propose the uniform step of an unfinished membership change, so the
    /// council reaches the voter set the original change asked for. Returns
    /// whether a change was proposed. Demoted voters are kept as learners: the
    /// reconciler removes any that are dead once the council is whole again.
    pub async fn finish_membership_change(&self) -> Result<bool, CouncilError> {
        let Some(target) = self.unfinished_membership_change() else {
            return Ok(false);
        };
        self.change_membership(target).await?;
        Ok(true)
    }

    async fn refuse_retired_voters(&self, members: &BTreeSet<u64>) -> Result<(), CouncilError> {
        let security = self.security_state().await;
        let metrics = self.metrics().borrow().clone();
        if members.iter().any(|id| {
            metrics
                .membership_config
                .membership()
                .get_node(id)
                .is_some_and(|node| security.crl.retired_nodes.contains_key(&node.name))
        }) {
            return Err(CouncilError::WriteFailed("node identity is retired".into()));
        }
        Ok(())
    }

    /// Remove a learner from the membership entirely. The node must not be
    /// a voter; demote it first via `change_membership`.
    pub async fn remove_learner(&self, id: u64) -> Result<(), CouncilError> {
        let _guard = self.guard_membership_change().await?;
        self.raft
            .change_membership(ChangeMembers::RemoveNodes(BTreeSet::from([id])), false)
            .await
            .map_err(|e| CouncilError::WriteFailed(e.to_string()))?;
        Ok(())
    }

    /// Shut down this Raft node.
    pub async fn shutdown(&self) -> Result<(), CouncilError> {
        self.raft
            .shutdown()
            .await
            .map_err(|e| CouncilError::Fatal(e.to_string()))?;
        Ok(())
    }

    /// Access the underlying openraft handle (for tests).
    pub fn raft(&self) -> &Raft<TypeConfig> {
        &self.raft
    }

    /// Returns the wrapping IKM for unwrapping CA private keys.
    pub fn wrapping_ikm(&self) -> Option<&[u8; 32]> {
        self.wrapping_ikm.as_ref()
    }

    /// Read the current security state from the **local** state machine.
    ///
    /// This is a follower-local read: it reflects everything this node has
    /// applied, which during a leadership transition can lag the committed
    /// state by a replication round. Fine for advisory uses (the CRL refresh
    /// ticker, fast-fail pre-checks whose authoritative decision goes through
    /// Raft anyway). For a read that *is* the security decision, use
    /// [`Self::security_state_linearizable`].
    ///
    /// A node with no Raft seat has nothing applied; it gets the leader's view
    /// instead, once it has fetched one (#1477).
    ///
    /// It hands back the replicated state behind an `Arc`, without copying
    /// it (#2436): a reader that drops it before the next security write
    /// costs nothing, and one that keeps it makes that write copy once.
    pub async fn security_state(&self) -> std::sync::Arc<crate::sesame::types::SecurityState> {
        let local = self.local_security_state().await;
        if local.is_initialised() {
            return local;
        }
        match self.leader_security_view.read().await.as_ref() {
            Some(view) => std::sync::Arc::new(view.security.clone()),
            None => local,
        }
    }

    /// This node's own replica of the security state, without copying it.
    async fn local_security_state(&self) -> std::sync::Arc<crate::sesame::types::SecurityState> {
        self.state_machine
            .read_desired(|state| state.security_state.to_arc())
            .await
    }

    /// Whether this node's own replica holds the security state. A node with
    /// no Raft seat doesn't, and fetches the leader's view (#1477).
    pub async fn holds_security_state(&self) -> bool {
        self.state_machine
            .read_desired(|state| state.security_state.is_initialised())
            .await
    }

    /// Keep the leader's view of the security state and permission blocks,
    /// for a node whose replica holds none (#1477, #2538). Ignored once the
    /// replica holds its own.
    pub async fn adopt_leader_security_view(
        &self,
        view: crate::sesame::security_view::SecurityView,
    ) {
        // The view's ACME state feeds the ingress the way an applied entry
        // does on a voter, so the node answers the leader's challenges and
        // serves its certificates (#2751).
        // `None` means the node's copy is current.
        if !self.holds_security_state().await
            && let Some(acme) = &view.acme
        {
            self.state_machine
                .publish_leader_acme(std::sync::Arc::new(acme.clone()));
        }
        *self.leader_security_view.write().await = Some(view);
        self.leader_view_adopted
            .send_replace(std::time::Instant::now());
    }

    /// How long this node has been out of touch with the council, once that
    /// is long enough that its token list may be missing tokens created
    /// since (#2822). `None` while it's in touch.
    ///
    /// A node with a Raft seat is in touch while a leader's AppendEntries
    /// keeps arriving, or, as the leader, while a quorum keeps answering it;
    /// either within [`council_contact_window`]. A node with no Raft seat is
    /// in touch while it keeps fetching the leader's view, within
    /// [`LEADER_VIEW_STALE_AFTER`].
    ///
    /// It only ever turns a refusal into a different refusal: the auth
    /// middleware still accepts a token its list holds, cut off or not, and
    /// still refuses one it doesn't.
    ///
    /// It takes no lock the state machine holds while it applies, so a
    /// stream of unknown bearers never queues behind a long apply or a
    /// snapshot. Whether the node's tokens come from its own replica is read
    /// from the replica's published token list, a `watch`.
    pub fn out_of_touch_for(&self) -> Option<std::time::Duration> {
        let replica_holds_tokens = !self.state_machine.api_token_updates().borrow().is_empty();
        if !replica_holds_tokens {
            let adopted = *self.leader_view_adopted.borrow();
            return out_of_touch(adopted.elapsed(), LEADER_VIEW_STALE_AFTER);
        }
        let window = council_contact_window(Duration::from_millis(
            self.raft.config().election_timeout_max,
        ));
        // Copy the fields out of the borrow in one statement and drop it.
        let (id, leader, quorum_ack) = {
            let metrics = self.metrics();
            let metrics = metrics.borrow();
            (
                metrics.id,
                metrics.current_leader,
                metrics.millis_since_quorum_ack,
            )
        };
        let silent_for = if leader == Some(id) {
            Duration::from_millis(quorum_ack?)
        } else {
            self.leader_contact.silent_for()
        };
        out_of_touch(silent_for, window)
    }

    /// Test hook: pretend the leader's view was last adopted `by` ago.
    #[cfg(test)]
    pub(crate) fn backdate_leader_view(&self, by: std::time::Duration) {
        let now = std::time::Instant::now();
        self.leader_view_adopted
            .send_replace(now.checked_sub(by).unwrap_or(now));
    }

    /// The `[permission]` block for the token called `name`, copied out of
    /// this node's replica. A node with no Raft seat reads the leader's
    /// view instead, once it has one, so it enforces blocks as a voter
    /// does (#2538).
    pub async fn permission(&self, name: &str) -> Option<crate::config::PermissionSpec> {
        if !self.holds_security_state().await
            && let Some(view) = self.leader_security_view.read().await.as_ref()
        {
            return view.permissions.get(name).cloned();
        }
        self.state_machine
            .read_desired(|state| state.permissions.get(name).cloned())
            .await
    }

    /// Every `[permission]` block, copied out of this node's replica, or of
    /// the leader's view on a node with no Raft seat (#2538).
    pub async fn permissions(
        &self,
    ) -> std::collections::BTreeMap<String, crate::config::PermissionSpec> {
        if !self.holds_security_state().await
            && let Some(view) = self.leader_security_view.read().await.as_ref()
        {
            return view.permissions.clone();
        }
        self.state_machine
            .read_desired(|state| state.permissions.clone())
            .await
    }

    /// The API token stored under `token_hash` in this node's replica,
    /// waiting up to `within` for the replica to apply it. `None` when it
    /// hasn't by then, which on a follower only means it's still lagging.
    pub async fn applied_api_token(
        &self,
        token_hash: &[u8],
        within: std::time::Duration,
    ) -> Option<crate::sesame::types::ApiToken> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let token = self
                .state_machine
                .read_desired(|state| {
                    state
                        .security_state
                        .api_tokens
                        .iter()
                        .find(|token| token.token_hash == token_hash)
                        .cloned()
                })
                .await;
            if token.is_some() || tokio::time::Instant::now() >= deadline {
                return token;
            }
            tokio::time::sleep(API_TOKEN_POLL).await;
        }
    }

    /// Every API token this node's replica has applied, copied out.
    ///
    /// A node with no Raft seat gets the tokens in the leader's view (#1477).
    pub async fn api_tokens(&self) -> Vec<crate::sesame::types::ApiToken> {
        let local = self
            .state_machine
            .read_desired(|state| {
                state
                    .security_state
                    .is_initialised()
                    .then(|| state.security_state.api_tokens.clone())
            })
            .await;
        match local {
            Some(tokens) => tokens,
            None => self
                .leader_security_view
                .read()
                .await
                .as_ref()
                .map(|view| view.security.api_tokens.clone())
                .unwrap_or_default(),
        }
    }

    /// Whether this node's replica holds no token called `name`, waiting up
    /// to `within` for it to apply the removal. `false` means it still held
    /// one at the deadline, which on a follower only means it's lagging.
    pub async fn api_token_removal_applied(&self, name: &str, within: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let removed = self
                .state_machine
                .read_desired(|state| {
                    !state
                        .security_state
                        .api_tokens
                        .iter()
                        .any(|token| token.name == name)
                })
                .await;
            if removed || tokio::time::Instant::now() >= deadline {
                return removed;
            }
            tokio::time::sleep(API_TOKEN_POLL).await;
        }
    }

    /// How many voters the council grows to, if the cluster was created
    /// with a size. Borrows the state rather than cloning it, so the
    /// reconciler can ask on every tick.
    pub async fn council_size(&self) -> Option<crate::council::CouncilSize> {
        self.state_machine
            .read_desired(|state| state.council_size)
            .await
    }

    /// Whether an operator has permanently retired this node identity.
    /// Cheap enough to call on every request: it borrows, never clones.
    pub async fn is_node_retired(&self, node_id: &str) -> bool {
        self.state_machine
            .read_desired(|state| state.security_state.crl.retired_nodes.contains_key(node_id))
            .await
    }

    /// What a repeated producer retirement of `execution` would answer,
    /// read from this node's applied state instead of committing a no-op
    /// entry (#1440). See [`DesiredState::committed_producer_release`].
    /// Current only after a linearizable read, such as
    /// [`Self::security_state_linearizable`], on the leader.
    pub async fn committed_producer_release(
        &self,
        node_id: &str,
        execution: &crate::grill::RuntimeExecution,
    ) -> Option<bool> {
        self.state_machine
            .read_desired(|state| state.committed_producer_release(node_id, execution))
            .await
    }

    /// Read the security state only if this node can prove the read is current.
    ///
    /// `ensure_linearizable` confirms with a quorum that this node is still
    /// the leader and has applied everything committed, so a `RevokeCertificate`
    /// or token change that committed elsewhere can't be missed. It fails on a
    /// follower (and on a leader that has been deposed and doesn't know it yet),
    /// which is the point: a node that cannot prove freshness returns an error
    /// rather than a stale answer it presents as authoritative (O7).
    pub async fn security_state_linearizable(
        &self,
    ) -> Result<std::sync::Arc<crate::sesame::types::SecurityState>, CouncilError> {
        #[cfg(test)]
        self.hang_if_asked().await;
        if let Some(error) = self.fenced_error() {
            return Err(error);
        }
        self.raft
            .ensure_linearizable()
            .await
            .map_err(|e| CouncilError::ReadFailed(e.to_string()))?;
        Ok(self.local_security_state().await)
    }

    /// [`Self::security_state_linearizable`], but a leader gets `within` to
    /// prove it leads, as [`Self::confirm_leadership`] does.
    ///
    /// One leadership round gives each follower a single heartbeat interval
    /// to answer, so on a loaded host a settled leader can fail it and refuse
    /// a read it should serve (#1009). A follower, or a node that names no
    /// leader, fails at once.
    pub async fn security_state_confirmed(
        &self,
        within: std::time::Duration,
    ) -> Result<std::sync::Arc<crate::sesame::types::SecurityState>, CouncilError> {
        #[cfg(test)]
        self.hang_if_asked().await;
        if let Some(error) = self.fenced_error() {
            return Err(error);
        }
        if !self.confirm_leadership(within).await {
            return Err(CouncilError::ReadFailed(
                "this node can't prove it leads the council".into(),
            ));
        }
        Ok(self.local_security_state().await)
    }

    /// The desired state, confirmed fresh with a quorum first, as
    /// [`Self::security_state_linearizable`] does. Fails on a follower and
    /// on a leader that has been deposed and doesn't know it yet. The
    /// council backup exports this, so a stale leader never ships old state.
    pub async fn desired_state_linearizable(&self) -> Result<DesiredState, CouncilError> {
        if let Some(error) = self.fenced_error() {
            return Err(error);
        }
        self.raft
            .ensure_linearizable()
            .await
            .map_err(|e| CouncilError::ReadFailed(e.to_string()))?;
        Ok(self.state_machine.desired_state().await)
    }

    /// Read the current Pickle manifest catalogue from the state machine.
    /// Like [`Self::security_state`], it shares the replicated catalogue
    /// rather than copying it (#2436).
    pub async fn manifest_catalog(&self) -> std::sync::Arc<crate::pickle::types::ManifestCatalog> {
        self.state_machine
            .read_desired(|state| state.manifest_catalog.to_arc())
            .await
    }

    /// Sign a workload CSR with the Workload CA.
    ///
    /// This is a synchronous crypto operation — only `AllocateSerial`
    /// goes through Raft. The council unwraps the CA key in memory,
    /// validates the CSR, signs it, and optionally mints an OIDC JWT.
    pub async fn sign_workload_csr(
        &self,
        csr_der: &[u8],
        spiffe_uri: &SpiffeUri,
        usage: crate::sesame::identity::CertUsage,
        cluster_name: &str,
        node_id: &str,
        instance_id: &str,
    ) -> Result<CsrSignResult, CouncilError> {
        let ikm = self
            .wrapping_ikm
            .as_ref()
            .ok_or_else(|| CouncilError::SecurityError("no wrapping IKM available".to_string()))?;

        // O7: signing a workload certificate *is* the security decision, and
        // it reads CA material and the revocation list. A deposed leader
        // serving this from stale local state would mint certificates against
        // a CA or CRL the cluster has already moved past, so the read has to
        // prove it's current or fail.
        let security_state = self.security_state_confirmed(LEADER_CONFIRMATION).await?;

        // Get Workload CA
        let workload_ca = security_state
            .active_ca(CaRole::Workload)
            .ok_or_else(|| CouncilError::SecurityError("no Workload CA in state".to_string()))?;
        let root_ca = security_state
            .active_ca(CaRole::Root)
            .ok_or_else(|| CouncilError::SecurityError("no Root CA in state".to_string()))?;

        let workload_ca_cert_der = workload_ca.certificate_der.clone();
        let root_ca_cert_der = root_ca.certificate_der.clone();
        let ca_bundle_der = crate::sesame::trust::workload_ca_bundle(&security_state);

        // Unwrap CA private key
        let wrapped = workload_ca.private_key_wrapped.as_ref().ok_or_else(|| {
            CouncilError::SecurityError("Workload CA has no private key".to_string())
        })?;
        let wrap_info = crate::sesame::ca::intermediate_wrap_info(CaRole::Workload)
            .map_err(|e| CouncilError::SecurityError(e.to_string()))?;
        let ca_key_der = crate::sesame::crypto::unwrap_key(ikm, wrapped, &wrap_info)
            .map_err(|e| CouncilError::SecurityError(format!("failed to unwrap CA key: {e}")))?;

        // Reconstruct CA keypair
        let ca_key_pki = rustls::pki_types::PrivateKeyDer::try_from(ca_key_der)
            .map_err(|e| CouncilError::SecurityError(format!("invalid CA key DER: {e}")))?;
        let ca_keypair =
            rcgen::KeyPair::from_der_and_sign_algo(&ca_key_pki, &rcgen::PKCS_ECDSA_P256_SHA256)
                .map_err(|e| CouncilError::SecurityError(format!("invalid CA keypair: {e}")))?;

        // Rebuild the CA params from the REAL CA certificate, not from a
        // reconstructed DN string. The issuer distinguished name the signed
        // leaf carries must match the actual Workload CA's subject exactly —
        // image verification now checks issuer binding (IMG3), so a DN derived
        // from a caller-supplied `cluster_name` that differs from the CA's own
        // name would produce a leaf that fails the binding.
        // `issuer_params_from_der` reads the subject straight off the
        // certificate.
        let ca_params = crate::sesame::ca::issuer_params_from_der(&workload_ca_cert_der)
            .map_err(|e| CouncilError::SecurityError(format!("invalid CA cert DER: {e}")))?;

        // Allocate serial via Raft, reading the assigned value straight from the
        // write response so concurrent signings never derive the same serial.
        let serial = match self.write(RaftRequest::AllocateSerial).await? {
            crate::council::types::CouncilResponse::SerialAllocated { serial } => {
                SerialNumber(serial)
            }
            other => {
                return Err(CouncilError::SecurityError(format!(
                    "AllocateSerial returned unexpected response: {other:?}"
                )));
            }
        };
        let state_after = self.security_state().await;

        // Sign the CSR
        let cert_der = crate::sesame::identity::validate_and_sign_csr(
            csr_der,
            spiffe_uri,
            serial,
            usage,
            &ca_keypair,
            &ca_params,
            std::time::SystemTime::now(),
        )
        .map_err(|e| CouncilError::SecurityError(format!("CSR signing failed: {e}")))?;

        // Mint the OIDC JWTs if config is present: one for everyone else,
        // and one whose audience only the cluster API accepts, so a party
        // the first is handed to can't replay it as an API login.
        let jwt_tokens = if let Some(ref oidc_config) = state_after.oidc_signing_config {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let claims = crate::sesame::types::WorkloadJwtClaims {
                iss: oidc_config.issuer.clone(),
                sub: spiffe_uri.to_uri(),
                aud: vec![format!("spiffe://{cluster_name}")],
                exp: now + 3600,
                iat: now,
                namespace: spiffe_uri.namespace.clone(),
                app: spiffe_uri.name.clone(),
                cluster: cluster_name.to_string(),
                node: node_id.to_string(),
                instance: instance_id.to_string(),
            };
            let mint = |claims: &crate::sesame::types::WorkloadJwtClaims| {
                crate::sesame::oidc::mint_jwt(claims, oidc_config, ikm)
                    .map_err(|e| CouncilError::SecurityError(format!("JWT minting failed: {e}")))
            };
            let token = mint(&claims)?;
            let api_token = mint(&crate::sesame::types::WorkloadJwtClaims {
                aud: vec![crate::sesame::oidc::api_audience(cluster_name)],
                ..claims
            })?;
            Some((token, api_token))
        } else {
            None
        };
        let (jwt_token, api_jwt_token) = jwt_tokens.unzip();

        Ok(CsrSignResult {
            cert_der,
            workload_ca_cert_der,
            root_ca_cert_der,
            ca_bundle_der,
            jwt_token,
            api_jwt_token,
            serial,
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::config::app::AppSpec;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::meat::types::{AppId, NodeId, Placement, Resources, SchedulingDecision};

    use super::*;

    fn default_spec() -> AppSpec {
        toml::from_str(r#"image = "test:v1""#).unwrap()
    }

    fn node_info(id: u64) -> CouncilNodeInfo {
        CouncilNodeInfo::new(
            format!("127.0.0.1:{}", 9000 + id).parse().unwrap(),
            format!("node-{}", id),
        )
    }

    fn fast_config() -> CouncilConfig {
        CouncilConfig {
            heartbeat_interval_ms: 50,
            election_timeout_min_ms: 200,
            election_timeout_max_ms: 400,
            snapshot_threshold: 100,
            max_in_snapshot_log_to_keep: 50,
        }
    }

    /// Helper: spin up N council nodes connected via an in-memory router.
    async fn create_cluster(n: u64) -> (Vec<CouncilNode>, InMemoryRaftRouter) {
        let router = InMemoryRaftRouter::new();
        let mut nodes = Vec::new();

        for id in 1..=n {
            let network = InMemoryRaftNetworkFactory::new(id, router.clone());
            let log_store = MemLogStore::new();
            let sm = CouncilStateMachine::new();
            let node = CouncilNode::new(id, fast_config(), network, log_store, sm, None)
                .await
                .unwrap();
            router.register(id, &node).await;
            nodes.push(node);
        }

        (nodes, router)
    }

    /// Helper: initialise a cluster and wait for a leader.
    async fn init_cluster(nodes: &[CouncilNode]) {
        let mut members = BTreeMap::new();
        for (i, _) in nodes.iter().enumerate() {
            let id = (i + 1) as u64;
            members.insert(id, node_info(id));
        }
        // Initialise on node 1.
        nodes[0].initialize(members).await.unwrap();
    }

    #[tokio::test]
    async fn membership_changes_wait_for_node_fault_reversal() {
        use crate::smoker::{
            reservation::NodeFaultReservation,
            types::{FaultRequest, FaultType},
        };
        let (nodes, _router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader = find_leader(&nodes).await;
        let membership_log_id = *leader.metrics().borrow().membership_config.log_id();
        let reservation = NodeFaultReservation {
            sequence: 1,
            boot_id: "test-boot".into(),
            cleanup_after_unix_ms: 1,
            request: FaultRequest {
                author: None,
                workload: Default::default(),
                task_index: None,
                fault_type: FaultType::NodeKill {
                    kill_containers: false,
                },
                target_service: String::new(),
                namespace: None,
                target_instance: None,
                target_node: Some("node-a".into()),
                duration: Duration::from_secs(30),
                injected_by: "operator".into(),
                reason: None,
                include_leader: true,
                override_safety: true,
                acknowledged: true,
            },
        };
        let admitted = leader
            .write(RaftRequest::ReserveNodeFault {
                reservation: Box::new(reservation),
                membership_log_id,
                unavailable_voters: Default::default(),
            })
            .await
            .unwrap();
        assert!(matches!(admitted, CouncilResponse::Applied { .. }));
        let error = leader
            .change_membership([leader.raft_id].into())
            .await
            .expect_err("a reservation must fence membership changes too");
        assert!(error.to_string().contains("node fault"));
        assert_eq!(
            leader
                .metrics()
                .borrow()
                .membership_config
                .membership()
                .voter_ids()
                .count(),
            3
        );
        leader
            .write(RaftRequest::ReleaseNodeFault { sequence: 1 })
            .await
            .unwrap();
        leader
            .change_membership([leader.raft_id].into())
            .await
            .unwrap();
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn manifest_catalog_returns_the_replicated_catalog() {
        let (nodes, _router) = create_cluster(1).await;
        init_cluster(&nodes).await;
        // A fresh council has an empty catalogue; the accessor reads it from the
        // same replicated desired state as security_state().
        assert!(nodes[0].manifest_catalog().await.manifests.is_empty());
    }

    /// #2436: an accessor that returns one field of the desired state reads
    /// it under the lock; it never copies the whole state to drop the rest.
    #[tokio::test]
    async fn reading_one_field_never_copies_the_whole_desired_state() {
        let (mut nodes, router) = create_cluster(1).await;
        init_cluster(&nodes).await;
        wait_for_leader(&nodes, Duration::from_secs(5)).await;
        let network = InMemoryRaftNetworkFactory::new(2, router.clone());
        let learner = CouncilNode::new(
            2,
            fast_config(),
            network,
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(2, &learner).await;
        nodes.push(learner);
        let leader = &nodes[0];
        let before = leader.state_machine.full_clones();
        leader.security_state().await;
        leader.security_state_linearizable().await.unwrap();
        leader
            .security_state_confirmed(LEADER_CONFIRMATION)
            .await
            .unwrap();
        leader.manifest_catalog().await;
        leader.add_learner(2, node_info(2)).await.unwrap();
        assert_eq!(leader.state_machine.full_clones(), before);
    }

    /// #2375: `relish council status` says how many permanent identity
    /// tombstones the council holds, against the limit.
    #[tokio::test]
    async fn council_status_reports_how_full_the_retired_identity_list_is() {
        let (nodes, _router) = create_cluster(1).await;
        init_cluster(&nodes).await;
        wait_for_leader(&nodes, Duration::from_secs(5)).await;
        for (at, name) in ["gone-1", "gone-2", "gone-3"].into_iter().enumerate() {
            let membership_log_id = *nodes[0].metrics().borrow().membership_config.log_id();
            let response = nodes[0]
                .write(RaftRequest::DecommissionNode {
                    node_id: name.into(),
                    retired_by: "operator".into(),
                    reason: "scale-in".into(),
                    retired_at_unix_ms: at as u64 + 1,
                    membership_log_id,
                })
                .await
                .unwrap();
            assert!(
                matches!(response, CouncilResponse::NodeDecommissioned { .. }),
                "{response:?}"
            );
        }
        let metrics = nodes[0].metrics().borrow().clone();
        let status = crate::bun::agent::council_status(&nodes[0], &metrics).await;
        assert_eq!(
            status.retired_identities,
            Some(crate::cluster::retirement::RetiredIdentities {
                count: 3,
                limit: 65_536,
            })
        );
    }

    /// Wait for a leader to be elected (up to timeout).
    async fn wait_for_leader(nodes: &[CouncilNode], timeout: Duration) -> Option<u64> {
        let start = tokio::time::Instant::now();
        loop {
            for node in nodes {
                if let Some(leader) = node.current_leader().await {
                    return Some(leader);
                }
            }
            if start.elapsed() > timeout {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Wait for a leader from a set of node references, optionally
    /// excluding a specific node ID (e.g., a shut-down leader).
    async fn wait_for_leader_refs(
        nodes: &[&CouncilNode],
        timeout: Duration,
        exclude: Option<u64>,
    ) -> Option<u64> {
        let start = tokio::time::Instant::now();
        loop {
            for node in nodes {
                if let Some(leader) = node.current_leader().await
                    && exclude.is_none_or(|ex| leader != ex)
                {
                    return Some(leader);
                }
            }
            if start.elapsed() > timeout {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Find the leader node from the cluster.
    async fn find_leader(nodes: &[CouncilNode]) -> &CouncilNode {
        let leader_id = wait_for_leader(nodes, Duration::from_secs(5))
            .await
            .expect("no leader elected within timeout");
        &nodes[(leader_id - 1) as usize]
    }

    async fn wait_for_all_states(
        nodes: &[CouncilNode],
        timeout: Duration,
        predicate: impl Fn(&DesiredState) -> bool,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let mut all_match = true;
            for node in nodes {
                if !predicate(&node.desired_state().await) {
                    all_match = false;
                    break;
                }
            }
            if all_match {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn write_admission_fixture(
        council: &crate::council::CouncilNode,
        mut request: crate::council::RaftRequest,
    ) -> Result<crate::council::CouncilResponse, crate::council::CouncilError> {
        let previous = council.desired_state().await.last_applied_log;
        if let crate::council::RaftRequest::SchedulingDecision(decision) = &request {
            request = crate::council::RaftRequest::SchedulingDecisions {
                expected_log_id: previous,
                decisions: vec![decision.clone()],
            }
        }
        council.write(request).await
    }
    // -----------------------------------------------------------------------
    // Bootstrap tests
    // -----------------------------------------------------------------------

    /// #3409: a launch waiting for a namespace's key looks again every
    /// 250 ms, and each look asks for a refresh. The node lets one request
    /// through a second, whoever asks.
    #[tokio::test]
    async fn many_requests_within_a_second_ask_for_one_security_refresh() {
        let (nodes, _router) = create_cluster(1).await;
        let node = &nodes[0];
        let start = std::time::Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);

        let asked: Vec<bool> = [0, 250, 500, 750, 999]
            .into_iter()
            .map(|ms| node.request_security_refresh_at(at(ms)))
            .collect();
        assert_eq!(asked, [true, false, false, false, false]);
        // The one request is there for the refresh loop to find.
        tokio::time::timeout(
            Duration::from_secs(5),
            node.security_refresh_wanted().notified(),
        )
        .await
        .expect("the first request woke the refresh");

        assert!(node.request_security_refresh_at(at(1000)), "a second later");
        assert!(!node.request_security_refresh_at(at(1250)));
        assert!(node.request_security_refresh_at(at(2000)));
    }

    #[tokio::test]
    async fn single_node_becomes_leader() {
        let (nodes, _router) = create_cluster(1).await;
        init_cluster(&nodes).await;

        let leader = wait_for_leader(&nodes, Duration::from_secs(5)).await;
        assert_eq!(leader, Some(1));

        // Can write immediately.
        let resp = nodes[0].write(RaftRequest::Noop).await.unwrap();
        assert!(matches!(resp, CouncilResponse::Applied { .. }));
    }

    /// #2370: an entry too large for any AppendEntries frame could never
    /// replicate, and every commit after it would wait behind it.
    #[tokio::test]
    async fn a_write_too_large_to_replicate_is_refused_before_it_reaches_the_log() {
        let (nodes, _router) = create_cluster(1).await;
        init_cluster(&nodes).await;
        wait_for_leader(&nodes, Duration::from_secs(5)).await;
        nodes[0].write(RaftRequest::Noop).await.unwrap();
        let before = nodes[0].metrics().borrow().last_log_index;

        let result = nodes[0]
            .write(RaftRequest::ConfigSet {
                key: "huge".into(),
                value: "x".repeat(crate::council::types::MAX_ENTRY_BYTES),
            })
            .await;
        assert!(
            matches!(result, Err(CouncilError::EntryTooLarge { .. })),
            "an oversized write was not refused: {result:?}"
        );
        assert_eq!(nodes[0].metrics().borrow().last_log_index, before);
        assert!(!nodes[0].desired_state().await.config.contains_key("huge"));
    }

    #[tokio::test]
    async fn applied_api_token_finds_a_committed_token_and_gives_up_on_a_missing_one() {
        let (nodes, _router) = create_cluster(1).await;
        init_cluster(&nodes).await;
        wait_for_leader(&nodes, Duration::from_secs(5)).await;
        let created = crate::sesame::token::create_token(
            "ci",
            crate::sesame::types::ApiRole::Deployer,
            Default::default(),
            None,
        )
        .unwrap();

        let started = tokio::time::Instant::now();
        let missing = nodes[0]
            .applied_api_token(&created.token.token_hash, Duration::from_millis(60))
            .await;
        assert!(missing.is_none());
        assert!(started.elapsed() >= Duration::from_millis(60));

        nodes[0]
            .write(RaftRequest::CreateApiToken(created.token.clone()))
            .await
            .unwrap();
        let found = nodes[0]
            .applied_api_token(&created.token.token_hash, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(found.name, "ci");
    }

    #[tokio::test]
    async fn api_tokens_reads_the_applied_tokens() {
        let (nodes, _router) = create_cluster(1).await;
        init_cluster(&nodes).await;
        wait_for_leader(&nodes, Duration::from_secs(5)).await;
        assert!(nodes[0].api_tokens().await.is_empty());
        let created = crate::sesame::token::create_token(
            "ci",
            crate::sesame::types::ApiRole::Deployer,
            Default::default(),
            None,
        )
        .unwrap();
        nodes[0]
            .write(RaftRequest::CreateApiToken(created.token.clone()))
            .await
            .unwrap();
        assert_eq!(nodes[0].api_tokens().await, vec![created.token]);
    }

    #[tokio::test]
    async fn api_token_removal_gives_up_on_a_token_still_there_and_sees_one_gone() {
        let (nodes, _router) = create_cluster(1).await;
        init_cluster(&nodes).await;
        wait_for_leader(&nodes, Duration::from_secs(5)).await;
        let created = crate::sesame::token::create_token(
            "ci",
            crate::sesame::types::ApiRole::Deployer,
            Default::default(),
            None,
        )
        .unwrap();
        nodes[0]
            .write(RaftRequest::CreateApiToken(created.token))
            .await
            .unwrap();

        let started = tokio::time::Instant::now();
        assert!(
            !nodes[0]
                .api_token_removal_applied("ci", Duration::from_millis(60))
                .await
        );
        assert!(started.elapsed() >= Duration::from_millis(60));

        nodes[0]
            .write(RaftRequest::RevokeApiToken {
                name: "ci".into(),
                now_unix_ms: 0,
            })
            .await
            .unwrap();
        assert!(
            nodes[0]
                .api_token_removal_applied("ci", Duration::ZERO)
                .await
        );
    }

    #[tokio::test]
    async fn single_node_grows_to_three() {
        let (mut nodes, router) = create_cluster(1).await;
        init_cluster(&nodes[..1]).await;
        wait_for_leader(&nodes[..1], Duration::from_secs(5)).await;

        // Write an entry before growth.
        nodes[0]
            .write(RaftRequest::AppSpec {
                app_id: AppId::new("web", "prod"),
                spec: Box::new(default_spec()),
            })
            .await
            .unwrap();

        // Create and add nodes 2 and 3.
        for id in 2..=3u64 {
            let network = InMemoryRaftNetworkFactory::new(id, router.clone());
            let node = CouncilNode::new(
                id,
                fast_config(),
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

        // Add as learners, then change membership.
        let leader = &nodes[0];
        leader.add_learner(2, node_info(2)).await.unwrap();
        leader.add_learner(3, node_info(3)).await.unwrap();
        leader
            .change_membership(BTreeSet::from([1, 2, 3]))
            .await
            .unwrap();

        assert!(
            wait_for_all_states(&nodes, Duration::from_secs(3), |state| state
                .apps
                .contains_key(&AppId::new("web", "prod")))
            .await,
            "pre-growth entry did not replicate"
        );

        // All three nodes should have the pre-growth entry.
        for node in &nodes {
            let state = node.desired_state().await;
            assert!(
                state.apps.contains_key(&AppId::new("web", "prod")),
                "node missing pre-growth entry"
            );
        }
    }

    #[tokio::test]
    async fn single_node_write_before_growth() {
        let (mut nodes, router) = create_cluster(1).await;
        init_cluster(&nodes[..1]).await;
        wait_for_leader(&nodes[..1], Duration::from_secs(5)).await;

        // Write config before any other node exists.
        nodes[0]
            .write(RaftRequest::ConfigSet {
                key: "region".to_string(),
                value: "us-east".to_string(),
            })
            .await
            .unwrap();

        // Grow to 3.
        for id in 2..=3u64 {
            let network = InMemoryRaftNetworkFactory::new(id, router.clone());
            let node = CouncilNode::new(
                id,
                fast_config(),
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
        nodes[0].add_learner(2, node_info(2)).await.unwrap();
        nodes[0].add_learner(3, node_info(3)).await.unwrap();
        nodes[0]
            .change_membership(BTreeSet::from([1, 2, 3]))
            .await
            .unwrap();
        assert!(
            wait_for_all_states(&nodes, Duration::from_secs(3), |state| {
                state.config.get("region").map(String::as_str) == Some("us-east")
            })
            .await,
            "configuration did not replicate after cluster growth"
        );

        for node in &nodes {
            let state = node.desired_state().await;
            assert_eq!(
                state.config.get("region").map(String::as_str),
                Some("us-east")
            );
        }
    }

    // -----------------------------------------------------------------------
    // is_leader and metrics tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn is_leader_returns_true_for_leader() {
        let (nodes, _router) = create_cluster(3).await;
        init_cluster(&nodes).await;

        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        let leader = &nodes[(leader_id - 1) as usize];
        assert!(leader.is_leader().await);

        // A follower should not be leader.
        let follower_idx = if leader_id == 1 { 1 } else { 0 };
        assert!(!nodes[follower_idx].is_leader().await);
    }

    #[tokio::test]
    async fn settled_leader_confirms_after_its_quorum_misses_a_heartbeat_round() {
        let (nodes, router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        // The followers must not depose the leader while it can't reach
        // them: this models slow heartbeats, not a lost leader (#1009).
        for node in &nodes {
            node.hold_elections_until(std::time::Instant::now() + Duration::from_secs(30));
        }
        let leader = &nodes[(leader_id - 1) as usize];
        for follower in (1..=3).filter(|id| *id != leader_id) {
            router.partition(leader_id, follower).await;
        }
        // One confirmation round can't reach a quorum.
        assert!(!leader.is_leader().await);

        let healer = router.clone();
        let heal = async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            healer.heal().await;
        };
        let (confirmed, ()) = tokio::join!(leader.confirm_leadership(Duration::from_secs(5)), heal);
        assert!(confirmed, "a settled leader gave up after one missed round");
    }

    #[tokio::test]
    async fn settled_leader_serves_security_state_after_its_quorum_misses_a_heartbeat_round() {
        let (nodes, router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        // Slow heartbeats, not a lost leader: the followers must not depose
        // it while it can't reach them (#1009).
        for node in &nodes {
            node.hold_elections_until(std::time::Instant::now() + Duration::from_secs(30));
        }
        let leader = &nodes[(leader_id - 1) as usize];
        for follower in (1..=3).filter(|id| *id != leader_id) {
            router.partition(leader_id, follower).await;
        }
        // One confirmation round can't reach a quorum, so the single-round
        // read the registry routes used to make answers 503.
        assert!(leader.security_state_linearizable().await.is_err());

        let healer = router.clone();
        let heal = async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            healer.heal().await;
        };
        let (read, ()) = tokio::join!(
            leader.security_state_confirmed(Duration::from_secs(5)),
            heal
        );
        assert!(
            read.is_ok(),
            "a settled leader refused a security read after one missed round"
        );

        let follower = &nodes[if leader_id == 1 { 1 } else { 0 }];
        let started = std::time::Instant::now();
        assert!(
            follower
                .security_state_confirmed(Duration::from_secs(5))
                .await
                .is_err()
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    // #1441: every request a loaded leader serves asks it to confirm it
    // leads. Each used to run its own proof, a heartbeat to every follower,
    // in parallel and every heartbeat interval, multiplying heartbeat traffic
    // just when the followers were slow to answer it.
    #[tokio::test]
    async fn concurrent_confirmations_share_one_proof_at_a_time() {
        use std::sync::atomic::Ordering;

        let (nodes, router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        for node in &nodes {
            node.hold_elections_until(std::time::Instant::now() + Duration::from_secs(30));
        }
        let leader = &nodes[(leader_id - 1) as usize];
        // Requests that share a proof all get its answer.
        let answers = futures_util::future::join_all(
            (0..50).map(|_| leader.confirm_leadership(Duration::from_secs(5))),
        )
        .await;
        assert!(answers.iter().all(|confirmed| *confirmed));

        for follower in (1..=3).filter(|id| *id != leader_id) {
            router.partition(leader_id, follower).await;
        }
        let window = Duration::from_millis(600);

        // How many proofs one request runs while the followers can't answer.
        let before = leader.leadership_proofs.load(Ordering::SeqCst);
        assert!(!leader.confirm_leadership(window).await);
        let alone = leader.leadership_proofs.load(Ordering::SeqCst) - before;

        // Fifty requests at once.
        let before = leader.leadership_proofs.load(Ordering::SeqCst);
        let confirmations = (0..50).map(|_| leader.confirm_leadership(window));
        let answers = futures_util::future::join_all(confirmations).await;
        let together = leader.leadership_proofs.load(Ordering::SeqCst) - before;
        assert!(answers.iter().all(|confirmed| !confirmed));
        assert_eq!(
            leader.proofs_in_flight.1.load(Ordering::SeqCst),
            1,
            "two leadership proofs ran at once"
        );
        // A failed proof ends at once and each request sleeps its own retry
        // pause, so requests that wake just after a round start the next:
        // fifty run a few times as many as one. Unshared, they ran fifty
        // times as many.
        assert!(
            together <= 10 * alone,
            "fifty requests ran {together} proofs; one alone ran {alone}"
        );
    }

    #[tokio::test]
    async fn follower_does_not_wait_to_confirm_leadership() {
        let (nodes, _router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        let follower = &nodes[if leader_id == 1 { 1 } else { 0 }];
        let started = std::time::Instant::now();
        assert!(!follower.confirm_leadership(Duration::from_secs(5)).await);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn metrics_reflects_leader_state() {
        let (nodes, _router) = create_cluster(3).await;
        init_cluster(&nodes).await;

        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        let leader = &nodes[(leader_id - 1) as usize];

        let metrics = leader.metrics().borrow().clone();
        assert_eq!(metrics.current_leader, Some(leader_id));
        assert_eq!(metrics.id, leader_id);
    }

    // -----------------------------------------------------------------------
    // Leader election tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn leader_election_three_node_cluster() {
        let (nodes, _router) = create_cluster(3).await;
        init_cluster(&nodes).await;

        let leader = wait_for_leader(&nodes, Duration::from_secs(5)).await;
        assert!(leader.is_some(), "expected a leader within 5s");
    }

    #[tokio::test]
    async fn leader_election_five_node_cluster() {
        let (nodes, _router) = create_cluster(5).await;
        init_cluster(&nodes).await;

        let leader = wait_for_leader(&nodes, Duration::from_secs(5)).await;
        assert!(leader.is_some(), "expected a leader within 5s");
    }

    // -----------------------------------------------------------------------
    // Replication tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn log_replication_app_spec() {
        let (nodes, _router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader = find_leader(&nodes).await;

        let app_id = AppId::new("api", "staging");
        leader
            .write(RaftRequest::AppSpec {
                app_id: app_id.clone(),
                spec: Box::new(default_spec()),
            })
            .await
            .unwrap();

        assert!(
            wait_for_all_states(&nodes, Duration::from_secs(3), |state| {
                state.apps.contains_key(&app_id)
            })
            .await,
            "app did not replicate"
        );

        for node in &nodes {
            let state = node.desired_state().await;
            assert!(
                state.apps.contains_key(&app_id),
                "app not replicated to all nodes"
            );
        }
    }

    #[tokio::test]
    async fn log_replication_scheduling_decision() {
        let (nodes, _router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader = find_leader(&nodes).await;

        let app_id = AppId::new("web", "prod");
        let decision = SchedulingDecision {
            app_id: app_id.clone(),
            placements: vec![Placement {
                node_id: NodeId::new("node-1"),
                resources: Resources::new(500, 256 * 1024 * 1024, 0),
                ordinal: 0,
            }],
        };
        write_admission_fixture(leader, RaftRequest::SchedulingDecision(decision))
            .await
            .unwrap();

        assert!(
            wait_for_all_states(&nodes, Duration::from_secs(3), |state| {
                state.scheduling.contains_key(&app_id)
            })
            .await,
            "scheduling decision did not replicate"
        );

        for node in &nodes {
            let state = node.desired_state().await;
            assert!(state.scheduling.contains_key(&app_id));
        }
    }

    // -----------------------------------------------------------------------
    // Failover tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn leader_failover() {
        let (nodes, _router) = create_cluster(5).await;
        init_cluster(&nodes).await;

        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();

        // Shut down the leader.
        nodes[(leader_id - 1) as usize].shutdown().await.unwrap();

        // Wait for a new leader, excluding the shut-down node.
        let remaining: Vec<&CouncilNode> = nodes
            .iter()
            .enumerate()
            .filter(|(i, _)| (*i as u64 + 1) != leader_id)
            .map(|(_, n)| n)
            .collect();

        let new_leader =
            wait_for_leader_refs(&remaining, Duration::from_secs(5), Some(leader_id)).await;
        assert!(new_leader.is_some(), "no new leader after failover");
        assert_ne!(new_leader.unwrap(), leader_id);
    }

    #[tokio::test]
    async fn leader_failover_preserves_state() {
        let (nodes, _router) = create_cluster(5).await;
        init_cluster(&nodes).await;

        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        let leader = &nodes[(leader_id - 1) as usize];

        // Write entries.
        leader
            .write(RaftRequest::AppSpec {
                app_id: AppId::new("web", "prod"),
                spec: Box::new(default_spec()),
            })
            .await
            .unwrap();
        leader
            .write(RaftRequest::ConfigSet {
                key: "env".to_string(),
                value: "production".to_string(),
            })
            .await
            .unwrap();

        assert!(
            wait_for_all_states(&nodes, Duration::from_secs(3), |state| {
                state.apps.contains_key(&AppId::new("web", "prod"))
                    && state.config.get("env").map(String::as_str) == Some("production")
            })
            .await,
            "state did not replicate before failover"
        );

        // Kill the leader.
        leader.shutdown().await.unwrap();

        // Wait for a new leader.
        let remaining: Vec<&CouncilNode> = nodes
            .iter()
            .enumerate()
            .filter(|(i, _)| (*i as u64 + 1) != leader_id)
            .map(|(_, n)| n)
            .collect();

        let new_leader_id =
            wait_for_leader_refs(&remaining, Duration::from_secs(5), Some(leader_id))
                .await
                .expect("no new leader");
        let new_leader = &nodes[(new_leader_id - 1) as usize];

        let state = new_leader.desired_state().await;
        assert!(state.apps.contains_key(&AppId::new("web", "prod")));
        assert_eq!(
            state.config.get("env").map(String::as_str),
            Some("production")
        );
    }

    #[tokio::test]
    async fn join_token_issuance_fails_closed_on_a_follower_and_survives_failover() {
        let (nodes, _router) = create_cluster(3).await;
        init_cluster(&nodes).await;

        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        let leader = &nodes[(leader_id - 1) as usize];
        let (_, before_failover) = crate::sesame::join::create_join_token(
            crate::sesame::join::DEFAULT_JOIN_TOKEN_TTL,
            "node-99",
        )
        .unwrap();
        let before_hash = before_failover.token_hash;
        leader
            .write(RaftRequest::CreateJoinToken(before_failover))
            .await
            .unwrap();
        assert!(
            wait_for_all_states(&nodes, Duration::from_secs(3), |state| {
                state
                    .security_state
                    .join_tokens
                    .iter()
                    .any(|token| token.token_hash == before_hash)
            })
            .await
        );

        let follower_idx = nodes
            .iter()
            .enumerate()
            .find(|(index, _)| *index as u64 + 1 != leader_id)
            .map(|(index, _)| index)
            .unwrap();
        let (_, refused) = crate::sesame::join::create_join_token(
            crate::sesame::join::DEFAULT_JOIN_TOKEN_TTL,
            "node-99",
        )
        .unwrap();
        let refused_hash = refused.token_hash;
        assert!(matches!(
            nodes[follower_idx]
                .write(RaftRequest::CreateJoinToken(refused))
                .await,
            Err(CouncilError::ForwardToLeader { .. })
        ));
        for node in &nodes {
            assert!(
                node.security_state()
                    .await
                    .join_tokens
                    .iter()
                    .all(|token| token.token_hash != refused_hash),
                "a follower must not commit the token it refused"
            );
        }

        leader.shutdown().await.unwrap();
        let remaining: Vec<&CouncilNode> = nodes
            .iter()
            .enumerate()
            .filter(|(index, _)| *index as u64 + 1 != leader_id)
            .map(|(_, node)| node)
            .collect();
        let new_leader_id =
            wait_for_leader_refs(&remaining, Duration::from_secs(5), Some(leader_id))
                .await
                .expect("no new leader");
        let new_leader = &nodes[(new_leader_id - 1) as usize];

        let (_, after_failover) = crate::sesame::join::create_join_token(
            crate::sesame::join::DEFAULT_JOIN_TOKEN_TTL,
            "node-99",
        )
        .unwrap();
        let after_hash = after_failover.token_hash;
        new_leader
            .write(RaftRequest::CreateJoinToken(after_failover))
            .await
            .unwrap();
        let state = new_leader.security_state().await;
        assert!(
            state
                .join_tokens
                .iter()
                .any(|token| token.token_hash == before_hash)
        );
        assert!(
            state
                .join_tokens
                .iter()
                .any(|token| token.token_hash == after_hash)
        );
        assert!(
            state
                .join_tokens
                .iter()
                .all(|token| token.token_hash != refused_hash)
        );
    }

    #[tokio::test]
    async fn membership_changes_compose_add_then_evict() {
        // The self-healing reconciler's sequence: add a learner, promote it
        // via joint consensus, then evict a voter without leaving it behind
        // as a learner. Each step must compose with the previous one.
        let (mut nodes, router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();

        // Bring up node 4 and walk it in: learner first, then voter.
        let network = InMemoryRaftNetworkFactory::new(4, router.clone());
        let node4 = CouncilNode::new(
            4,
            fast_config(),
            network,
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(4, &node4).await;
        nodes.push(node4);

        let leader = &nodes[(leader_id - 1) as usize];
        leader.add_learner(4, node_info(4)).await.unwrap();
        leader
            .change_membership(BTreeSet::from([1, 2, 3, 4]))
            .await
            .unwrap();

        // Evict a non-leader voter entirely.
        let victim = if leader_id == 3 { 2 } else { 3 };
        let mut remaining = BTreeSet::from([1, 2, 3, 4]);
        remaining.remove(&victim);
        leader
            .change_membership_evicting(remaining.clone())
            .await
            .unwrap();

        let metrics = leader.metrics().borrow().clone();
        let membership = metrics.membership_config.membership().clone();
        let voters: BTreeSet<u64> = membership.voter_ids().collect();
        let all: BTreeSet<u64> = membership.nodes().map(|(id, _)| *id).collect();
        assert_eq!(voters, remaining);
        assert!(
            !all.contains(&victim),
            "evicted voter must not linger as a learner: {all:?}"
        );

        // The council still commits after the whole dance.
        let resp = leader.write(RaftRequest::Noop).await.unwrap();
        assert!(matches!(resp, CouncilResponse::Applied { .. }));
    }

    #[tokio::test]
    async fn remove_learner_drops_it_from_membership() {
        let (mut nodes, router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();

        let network = InMemoryRaftNetworkFactory::new(4, router.clone());
        let node4 = CouncilNode::new(
            4,
            fast_config(),
            network,
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(4, &node4).await;
        nodes.push(node4);

        let leader = &nodes[(leader_id - 1) as usize];
        leader.add_learner(4, node_info(4)).await.unwrap();
        leader.remove_learner(4).await.unwrap();

        let metrics = leader.metrics().borrow().clone();
        let membership = metrics.membership_config.membership().clone();
        let all: BTreeSet<u64> = membership.nodes().map(|(id, _)| *id).collect();
        assert!(!all.contains(&4), "removed learner still present: {all:?}");
        // Voters are untouched.
        let voters: BTreeSet<u64> = membership.voter_ids().collect();
        assert_eq!(voters, BTreeSet::from([1, 2, 3]));
    }

    /// A one-voter council whose promotion of learner 2 committed its joint
    /// step after the caller had given up: the shape #673 left behind when the
    /// reconciler's five-second bound dropped `change_membership` mid-flight.
    async fn abandoned_promotion() -> (Vec<CouncilNode>, InMemoryRaftRouter) {
        let (mut nodes, router) = create_cluster(1).await;
        init_cluster(&nodes).await;
        wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        let network = InMemoryRaftNetworkFactory::new(2, router.clone());
        let node2 = CouncilNode::new(
            2,
            fast_config(),
            network,
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(2, &node2).await;
        nodes.push(node2);
        nodes[0].add_learner(2, node_info(2)).await.unwrap();

        // The joint config {[1], [1, 2]} needs node 2's acknowledgement, so
        // a partition holds it uncommitted past the caller's bound.
        router.partition(1, 2).await;
        let abandoned = tokio::time::timeout(
            Duration::from_millis(500),
            nodes[0].change_membership(BTreeSet::from([1, 2])),
        )
        .await;
        assert!(abandoned.is_err(), "the promotion should still be pending");
        router.heal().await;

        let committed_joint = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if nodes[0].unfinished_membership_change().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(committed_joint.is_ok(), "the joint step never committed");
        (nodes, router)
    }

    fn voter_configs(node: &CouncilNode) -> Vec<BTreeSet<u64>> {
        node.metrics()
            .borrow()
            .membership_config
            .membership()
            .get_joint_config()
            .clone()
    }

    #[tokio::test]
    async fn an_abandoned_promotion_stays_joint_until_finished() {
        let (nodes, _router) = abandoned_promotion().await;
        // Nothing in openraft proposes the uniform step on its own: the
        // council would sit in the joint config, and the reconciler's
        // change-in-flight gate would hold every later change, forever.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            voter_configs(&nodes[0]),
            vec![BTreeSet::from([1]), BTreeSet::from([1, 2])]
        );

        assert!(nodes[0].finish_membership_change().await.unwrap());
        assert_eq!(voter_configs(&nodes[0]), vec![BTreeSet::from([1, 2])]);
        assert_eq!(nodes[0].unfinished_membership_change(), None);
    }

    #[tokio::test]
    async fn finishing_a_uniform_membership_proposes_nothing() {
        let (nodes, _router) = create_cluster(1).await;
        init_cluster(&nodes).await;
        wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        let before = nodes[0].metrics().borrow().last_log_index;
        assert_eq!(nodes[0].unfinished_membership_change(), None);
        assert!(!nodes[0].finish_membership_change().await.unwrap());
        assert_eq!(nodes[0].metrics().borrow().last_log_index, before);
    }

    #[tokio::test]
    async fn adding_a_learner_does_not_wait_for_a_slow_learner_to_catch_up() {
        // #779: on a slow disk, catching a new learner up takes as long as
        // its log gap needs, and the reconciler's bounded operation dropped
        // the wait. Adding the learner is one commit by the existing voters;
        // the catch-up carries on afterwards, and promotion waits for it.
        // No snapshot: the learner must replay the whole log gap. openraft's
        // blocking add waits until the learner trails by at most its
        // `replication_lag_threshold` (5,000 entries), so a gap of 8,000 on
        // a disk that takes half a millisecond per entry holds it for 1.5 s.
        let config = CouncilConfig {
            snapshot_threshold: 10_000,
            ..fast_config()
        };
        let router = InMemoryRaftRouter::new();
        let mut nodes = Vec::new();
        for id in 1..=2 {
            let log_store = MemLogStore::new();
            if id == 2 {
                log_store.slow_entry_writes(Duration::from_micros(500));
            }
            let node = CouncilNode::new(
                id,
                config.clone(),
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
        init_cluster(&nodes[..1]).await;
        wait_for_leader(&nodes[..1], Duration::from_secs(5))
            .await
            .unwrap();
        for _ in 0..8_000 {
            nodes[0].write(RaftRequest::Noop).await.unwrap();
        }

        tokio::time::timeout(
            Duration::from_millis(500),
            nodes[0].add_learner(2, node_info(2)),
        )
        .await
        .expect("adding the learner waited for its catch-up")
        .unwrap();
        let membership = nodes[0].metrics().borrow().membership_config.clone();
        assert!(membership.membership().get_node(&2).is_some());
        assert!(!membership.membership().voter_ids().any(|id| id == 2));

        // Replication carries on in the background until the learner holds
        // the leader's log.
        let mut metrics = nodes[0].metrics();
        let last = nodes[0].metrics().borrow().last_log_index;
        tokio::time::timeout(
            Duration::from_secs(30),
            metrics.wait_for(|m| {
                m.replication
                    .as_ref()
                    .and_then(|r| r.get(&2).copied().flatten())
                    .map(|log_id| log_id.index)
                    >= last
            }),
        )
        .await
        .expect("the learner never caught up")
        .unwrap();
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn write_on_follower_returns_forward_error() {
        let (nodes, _router) = create_cluster(3).await;
        init_cluster(&nodes).await;

        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();

        // Pick a follower.
        let follower_idx = if leader_id == 1 { 1 } else { 0 };
        let follower = &nodes[follower_idx];

        let result = follower.write(RaftRequest::Noop).await;
        assert!(
            matches!(result, Err(CouncilError::ForwardToLeader { .. })),
            "expected ForwardToLeader, got {:?}",
            result
        );
        // The message names the leader as operators know it, not by its
        // internal Raft id ("leader is node Some(5870141345109727948)").
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("not the leader (the leader is node-{leader_id})")
        );
    }

    /// A leader that lost its quorum after confirming it leads used to wait
    /// in `client_write` until a new term reached it, so a handler or loop
    /// behind it hung for the whole partition. The write now gives up at
    /// [`WRITE_TIMEOUT`] and says its outcome is unknown.
    #[tokio::test(start_paused = true)]
    async fn a_write_without_quorum_gives_up_at_the_write_timeout() {
        let (nodes, router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        for node in &nodes {
            node.hold_elections_until(std::time::Instant::now() + Duration::from_secs(60));
        }
        let leader = &nodes[(leader_id - 1) as usize];
        for follower in (1..=3).filter(|id| *id != leader_id) {
            router.partition(leader_id, follower).await;
        }
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(WRITE_TIMEOUT * 3, leader.write(RaftRequest::Noop))
            .await
            .expect("a write without quorum never returned");
        assert!(
            matches!(result, Err(CouncilError::WriteTimedOut { .. })),
            "expected WriteTimedOut, got {result:?}"
        );
        assert!(started.elapsed() >= WRITE_TIMEOUT);
        assert!(
            result.unwrap_err().to_string().contains("outcome unknown"),
            "the caller must know the write may still commit"
        );
    }

    #[test]
    fn forward_error_without_a_known_leader_says_so() {
        let error = CouncilError::ForwardToLeader { leader: None };
        assert_eq!(error.to_string(), "not the leader, and no leader is known");
    }

    // -----------------------------------------------------------------------
    // Partition test
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn partition_majority_continues_minority_cannot_write() {
        let (nodes, router) = create_cluster(5).await;
        init_cluster(&nodes).await;

        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();

        // Write before partition.
        let leader = &nodes[(leader_id - 1) as usize];
        leader
            .write(RaftRequest::ConfigSet {
                key: "before".to_string(),
                value: "partition".to_string(),
            })
            .await
            .unwrap();

        assert!(
            wait_for_all_states(&nodes, Duration::from_secs(3), |state| {
                state.config.get("before").map(String::as_str) == Some("partition")
            })
            .await,
            "pre-partition write did not replicate"
        );

        // Partition: isolate nodes 4 and 5 from nodes 1, 2, 3.
        // Also partition minority nodes from each other for cleaner test.
        let minority = [4u64, 5];
        let majority = [1u64, 2, 3];
        for &m in &minority {
            for &j in &majority {
                router.partition(m, j).await;
            }
        }

        // Wait for the majority to stabilise and elect a leader.
        // The majority leader must be one of {1, 2, 3}.
        let majority_nodes: Vec<&CouncilNode> = majority
            .iter()
            .map(|&id| &nodes[(id - 1) as usize])
            .collect();

        // If the old leader was in the minority, the majority needs
        // to elect a new one; exclude minority IDs.
        let majority_leader = wait_for_leader_refs(&majority_nodes, Duration::from_secs(10), None)
            .await
            .expect("majority should elect a leader");
        assert!(
            majority.contains(&majority_leader),
            "leader should be in the majority partition"
        );

        let ml = &nodes[(majority_leader - 1) as usize];
        ml.write(RaftRequest::ConfigSet {
            key: "after".to_string(),
            value: "partition".to_string(),
        })
        .await
        .unwrap();

        // The minority should not have the majority's post-partition write.
        let minority_state = nodes[3].desired_state().await;
        assert!(
            !minority_state.config.contains_key("after"),
            "minority should not have post-partition writes"
        );

        // Heal and verify convergence.
        router.heal().await;
        assert!(
            wait_for_all_states(&nodes, Duration::from_secs(5), |state| {
                state.config.get("before").map(String::as_str) == Some("partition")
                    && state.config.get("after").map(String::as_str) == Some("partition")
            })
            .await,
            "minority did not catch up after the partition healed"
        );

        for (i, node) in nodes.iter().enumerate() {
            let state = node.desired_state().await;
            assert_eq!(
                state.config.get("before").map(String::as_str),
                Some("partition"),
                "node {} missing 'before' key after heal",
                i + 1
            );
            assert_eq!(
                state.config.get("after").map(String::as_str),
                Some("partition"),
                "node {} missing 'after' key after heal",
                i + 1
            );
        }
    }

    #[tokio::test]
    async fn isolated_member_misses_writes_until_healed() {
        let (nodes, router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .expect("leader should be elected");

        // Cut node 3 off from nodes 1 and 2 in both directions.
        for majority in [1u64, 2] {
            router.partition(3, majority).await;
        }

        // The majority keeps, or re-elects, a leader of its own.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let majority_leader = loop {
            let mut found = None;
            for node in &nodes[..2] {
                if let Some(leader) = node.current_leader().await
                    && leader != 3
                {
                    found = Some(leader);
                }
            }
            if let Some(leader) = found
                && nodes[(leader - 1) as usize]
                    .write(RaftRequest::ConfigSet {
                        key: "during_isolation".to_string(),
                        value: "committed".to_string(),
                    })
                    .await
                    .is_ok()
            {
                break leader;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the majority never accepted a write"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_ne!(majority_leader, 3);

        assert!(
            wait_for_all_states(&nodes[..2], Duration::from_secs(5), |state| {
                state.config.contains_key("during_isolation")
            })
            .await,
            "the majority did not apply its own write"
        );
        assert!(
            !nodes[2]
                .desired_state()
                .await
                .config
                .contains_key("during_isolation"),
            "the isolated node received a write through the partition"
        );

        router.heal().await;
        assert!(
            wait_for_all_states(&nodes, Duration::from_secs(10), |state| {
                state.config.get("during_isolation").map(String::as_str) == Some("committed")
            })
            .await,
            "the isolated node did not catch up after the partition healed"
        );
    }

    // -----------------------------------------------------------------------
    // CSR signing test
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn sign_workload_csr_on_leader() {
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        use crate::sesame::types::{SpiffeUri, WorkloadType};

        // Create a single-node council WITH a wrapping IKM
        let wrapping_ikm = b"test-wrapping-material-32bytes!!";
        let router = InMemoryRaftRouter::new();
        let network = InMemoryRaftNetworkFactory::new(1, router.clone());
        let node = CouncilNode::new(
            1,
            fast_config(),
            network,
            MemLogStore::new(),
            CouncilStateMachine::new(),
            Some(*wrapping_ikm),
        )
        .await
        .unwrap();
        router.register(1, &node).await;

        let members = BTreeMap::from([(1, node_info(1))]);
        node.initialize(members).await.unwrap();
        assert_eq!(
            wait_for_leader(std::slice::from_ref(&node), Duration::from_secs(5)).await,
            Some(1),
            "single-node council did not elect itself"
        );

        // Bootstrap SecurityState with a CA hierarchy
        let hierarchy =
            crate::sesame::ca::generate_ca_hierarchy("test-cluster", wrapping_ikm).unwrap();
        let oidc_config = crate::sesame::oidc::generate_oidc_keypair(
            "https://test.reliaburger.dev",
            wrapping_ikm,
        )
        .unwrap();
        let security_state = crate::sesame::types::SecurityState {
            certificate_authorities: vec![
                crate::sesame::types::CertificateAuthority {
                    private_key_wrapped: None,
                    ..hierarchy.root.ca
                },
                hierarchy.node.ca,
                hierarchy.workload.ca,
                hierarchy.ingress.ca,
            ],
            age_keypairs: vec![],
            api_tokens: vec![],
            join_tokens: vec![],
            next_serial: 10,
            oidc_signing_config: Some(oidc_config),
            retiring_oidc_keys: Vec::new(),
            crl: crate::sesame::types::Crl::default(),
            secret_seals: std::collections::BTreeMap::new(),
            node_leaves: std::collections::BTreeMap::new(),
            pending_intermediates: Vec::new(),
        };
        node.write(RaftRequest::SecurityStateInit(Box::new(security_state)))
            .await
            .unwrap();

        // Generate a CSR
        let spiffe_uri = SpiffeUri {
            trust_domain: "test-cluster".to_string(),
            namespace: "default".to_string(),
            workload_type: WorkloadType::App,
            name: "api".to_string(),
        };
        let (csr_der, _private_key) =
            crate::sesame::identity::create_workload_csr(&spiffe_uri).unwrap();

        // Sign it
        let result = node
            .sign_workload_csr(
                &csr_der,
                &spiffe_uri,
                crate::sesame::identity::CertUsage::Mtls,
                "test-cluster",
                "node-01",
                "api-0",
            )
            .await
            .unwrap();

        assert!(!result.cert_der.is_empty());
        assert!(!result.workload_ca_cert_der.is_empty());
        assert!(!result.root_ca_cert_der.is_empty());
        assert!(result.jwt_token.is_some());

        // Verify the signed cert chains to the Workload CA
        crate::sesame::cert::verify_signature(&result.cert_der, &result.workload_ca_cert_der)
            .unwrap();

        // Verify the JWT is valid
        let state = node.security_state().await;
        let oidc = state.oidc_signing_config.as_ref().unwrap();
        let claims =
            crate::sesame::oidc::verify_jwt(result.jwt_token.as_ref().unwrap(), oidc).unwrap();
        assert_eq!(claims.sub, "spiffe://test-cluster/ns/default/app/api");
        // Two tokens: the one the workload hands out, with the trust
        // domain's audience, and the one only the cluster API accepts.
        // Neither passes for the other.
        let token = result.jwt_token.as_deref().unwrap();
        let api_token = result.api_jwt_token.as_deref().unwrap();
        let federation = crate::sesame::oidc::JwtConstraints::for_config(oidc, "test-cluster");
        let api = crate::sesame::oidc::JwtConstraints::for_api(oidc, "test-cluster");
        let verify = |token: &str, constraints: &crate::sesame::oidc::JwtConstraints| {
            crate::sesame::oidc::verify_jwt_with_constraints(token, oidc, constraints)
        };
        assert!(verify(token, &federation).is_ok());
        assert!(verify(token, &api).is_err());
        let api_claims = verify(api_token, &api).unwrap();
        assert_eq!(api_claims.sub, claims.sub);
        assert!(verify(api_token, &federation).is_err());
    }

    // -----------------------------------------------------------------------
    // Leadership handover (#755)
    // -----------------------------------------------------------------------

    /// The highest term at which `id` was seen leading, sampled from `nodes`.
    fn leading_term(nodes: &[CouncilNode], id: u64) -> Option<u64> {
        nodes
            .iter()
            .map(|node| node.raft().metrics().borrow().clone())
            .filter(|metrics| metrics.current_leader == Some(id))
            .map(|metrics| metrics.current_term)
            .max()
    }

    /// The scenario #646 hit: the leader holds an entry one follower lacks,
    /// that follower's campaign deposes it, and the election that follows
    /// favours the longest log, which is the old leader's. Holding the old
    /// leader's elections leaves the other up-to-date follower as the only
    /// voter that can win.
    #[tokio::test]
    async fn a_deposed_leader_holding_its_elections_does_not_win_back_leadership() {
        let (nodes, router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        let leader = &nodes[(leader_id - 1) as usize];
        let lagging = (1..=3).find(|id| *id != leader_id).unwrap();
        let successor = (1..=3)
            .find(|id| *id != leader_id && *id != lagging)
            .unwrap();
        leader.write(RaftRequest::Noop).await.unwrap();

        // The lagging follower misses the next entry and campaigns while cut
        // off from the leader, so it carries a higher term and a shorter log.
        router.partition(leader_id, lagging).await;
        leader.write(RaftRequest::Noop).await.unwrap();
        let term_before = leader.raft().metrics().borrow().current_term;
        leader.hold_elections_until(std::time::Instant::now() + Duration::from_secs(30));
        assert!(leader.elections_held());
        nodes[(lagging - 1) as usize]
            .raft()
            .trigger()
            .elect()
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Healing lets the leader meet the higher term, which deposes it.
        router.heal().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let regained = leading_term(&nodes, leader_id).is_some_and(|term| term > term_before);
            assert!(!regained, "the deposed leader won leadership back");
            if nodes
                .iter()
                .all(|node| node.raft().metrics().borrow().current_leader == Some(successor))
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "leadership never reached the up-to-date follower"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Someone else leads, so the old leader may campaign again.
        tokio::time::timeout(Duration::from_secs(5), async {
            while leader.elections_held() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the hold outlived the handover");
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn an_election_hold_ends_at_its_deadline_when_nobody_takes_over() {
        let (nodes, _router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        let leader = &nodes[(leader_id - 1) as usize];

        // A short hold ends on its own. The bound only catches a hold that
        // never ends; it isn't the deadline under test (#2801).
        leader.hold_elections_until(std::time::Instant::now() + Duration::from_millis(100));
        assert!(leader.elections_held());
        tokio::time::timeout(Duration::from_secs(30), async {
            while leader.elections_held() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the hold outlived its deadline");

        // A later hold extends the deadline; an earlier one doesn't cut it.
        // The 30 s hold leaves a stalled host no way to reach its deadline
        // before the check, and the 1 ms one has long passed by then.
        leader.hold_elections_until(std::time::Instant::now() + Duration::from_secs(30));
        leader.hold_elections_until(std::time::Instant::now() + Duration::from_millis(1));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            leader.elections_held(),
            "an earlier deadline cut the hold short"
        );
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn campaigning_against_a_held_leader_moves_leadership_off_it() {
        let (nodes, _router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        let leader = &nodes[(leader_id - 1) as usize];
        leader.write(RaftRequest::Noop).await.unwrap();
        let term_before = leader.raft().metrics().borrow().current_term;
        let candidate_id = (1..=3).find(|id| *id != leader_id).unwrap();
        let candidate = &nodes[(candidate_id - 1) as usize];

        leader.hold_elections_until(std::time::Instant::now() + Duration::from_secs(30));
        let new_leader = candidate
            .campaign_until_leadership_moves(
                Some(leader_id),
                std::time::Instant::now() + Duration::from_secs(10),
            )
            .await
            .unwrap();
        assert_ne!(new_leader, leader_id);
        assert!(
            leading_term(&nodes, leader_id).is_none_or(|term| term <= term_before),
            "the old leader won leadership back"
        );
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_campaign_that_cannot_move_leadership_gives_up_at_its_deadline() {
        let (nodes, router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        let candidate_id = (1..=3).find(|id| *id != leader_id).unwrap();
        // Cut off from both peers, the candidate can never win.
        for peer in (1..=3).filter(|id| *id != candidate_id) {
            router.partition(candidate_id, peer).await;
        }
        let error = nodes[(candidate_id - 1) as usize]
            .campaign_until_leadership_moves(
                Some(leader_id),
                std::time::Instant::now() + Duration::from_millis(800),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, CouncilError::HandoverTimedOut { .. }),
            "{error:?}"
        );
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
    }

    /// #2822: a follower cut off from both peers stops hearing the leader's
    /// heartbeats, and after two election timeouts says it's out of touch,
    /// so the API can say why it doesn't know a new token. The leader, still
    /// answered by the other follower, stays in touch.
    #[tokio::test]
    async fn a_follower_cut_off_from_the_council_says_it_is_out_of_touch() {
        let (nodes, router) = create_cluster(3).await;
        init_cluster(&nodes).await;
        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        let leader = &nodes[(leader_id - 1) as usize];
        let created = crate::sesame::token::create_token(
            "operator",
            crate::sesame::types::ApiRole::Admin,
            Default::default(),
            None,
        )
        .unwrap();
        leader
            .write(RaftRequest::CreateApiToken(created.token))
            .await
            .unwrap();
        let follower_id = (1..=3).find(|id| *id != leader_id).unwrap();
        let follower = &nodes[(follower_id - 1) as usize];
        tokio::time::timeout(Duration::from_secs(5), async {
            while !follower.holds_security_state().await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the follower never applied the token");
        assert_eq!(follower.out_of_touch_for(), None);
        assert_eq!(leader.out_of_touch_for(), None);

        for peer in (1..=3).filter(|id| *id != follower_id) {
            router.partition(follower_id, peer).await;
        }
        let window =
            council_contact_window(Duration::from_millis(fast_config().election_timeout_max_ms));
        let silence = tokio::time::timeout(window * 4, async {
            loop {
                if let Some(silence) = follower.out_of_touch_for() {
                    return silence;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the cut-off follower never said it was out of touch");
        assert!(silence > window, "{silence:?}");
        assert_eq!(leader.out_of_touch_for(), None);
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
    }

    /// A council of `n` whose log stores the caller keeps, so a node can be
    /// restarted on its own log (#1524).
    async fn create_cluster_keeping_stores(
        n: u64,
    ) -> (Vec<CouncilNode>, Vec<MemLogStore>, InMemoryRaftRouter) {
        let router = InMemoryRaftRouter::new();
        let mut nodes = Vec::new();
        let mut stores = Vec::new();
        for id in 1..=n {
            let store = MemLogStore::new();
            let node = CouncilNode::new(
                id,
                fast_config(),
                InMemoryRaftNetworkFactory::new(id, router.clone()),
                store.clone(),
                CouncilStateMachine::new(),
                None,
            )
            .await
            .unwrap();
            router.register(id, &node).await;
            nodes.push(node);
            stores.push(store);
        }
        (nodes, stores, router)
    }

    async fn restart(id: u64, store: &MemLogStore, router: &InMemoryRaftRouter) -> CouncilNode {
        CouncilNode::new(
            id,
            fast_config(),
            InMemoryRaftNetworkFactory::new(id, router.clone()),
            store.clone(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap()
    }

    async fn wait_for_release(node: &CouncilNode, within: Duration) -> bool {
        tokio::time::timeout(within, async {
            while node.elections_held_on_return() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .is_ok()
    }

    #[tokio::test]
    async fn a_fresh_node_holds_no_elections() {
        let (nodes, _router) = create_cluster(1).await;
        assert!(!nodes[0].elections_held_on_return());
        nodes[0].shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_restarted_voter_holds_its_elections_until_the_leader_replicates_to_it() {
        let (mut nodes, stores, router) = create_cluster_keeping_stores(3).await;
        init_cluster(&nodes).await;
        let leader_id = wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        nodes[(leader_id - 1) as usize]
            .write(RaftRequest::Noop)
            .await
            .unwrap();
        let follower = (1..=3).find(|id| *id != leader_id).unwrap();
        let index = (follower - 1) as usize;
        nodes[index].shutdown().await.unwrap();

        let returned = restart(follower, &stores[index], &router).await;
        assert!(
            returned.elections_held_on_return(),
            "a voter back on its old log campaigns before it hears from the leader"
        );
        router.register(follower, &returned).await;
        assert!(
            wait_for_release(&returned, Duration::from_secs(2)).await,
            "the leader's replication didn't end the hold"
        );
        assert!(returned.leader_contact().heard());
        assert_eq!(
            nodes[(leader_id - 1) as usize].current_leader().await,
            Some(leader_id)
        );
        nodes[index] = returned;
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn gossip_naming_a_live_leader_holds_a_returning_voter_until_the_cap() {
        let (nodes, stores, router) = create_cluster_keeping_stores(3).await;
        init_cluster(&nodes).await;
        wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        nodes[0].write(RaftRequest::Noop).await.ok();
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
        // Back alone: no leader replicates to it, and gossip still names one.
        let alone = InMemoryRaftRouter::new();
        let returned = restart(1, &stores[0], &alone).await;
        returned.report_gossip_leader(true);
        let timeout = Duration::from_millis(fast_config().election_timeout_max_ms);
        tokio::time::sleep(crate::council::return_hold::return_hold_grace(timeout) * 2).await;
        assert!(
            returned.elections_held_on_return(),
            "the hold ended while gossip named a live leader"
        );
        assert!(
            wait_for_release(
                &returned,
                crate::council::return_hold::return_hold_cap(timeout)
            )
            .await,
            "the hold outlived its cap"
        );
        returned.shutdown().await.unwrap();
        drop(router);
    }

    #[tokio::test]
    async fn a_whole_council_restart_commits_again() {
        let (nodes, stores, _router) = create_cluster_keeping_stores(3).await;
        init_cluster(&nodes).await;
        wait_for_leader(&nodes, Duration::from_secs(5))
            .await
            .unwrap();
        for node in &nodes {
            node.shutdown().await.unwrap();
        }
        let router = InMemoryRaftRouter::new();
        let mut restarted = Vec::new();
        for (index, store) in stores.iter().enumerate() {
            let node = restart(index as u64 + 1, store, &router).await;
            router.register(index as u64 + 1, &node).await;
            restarted.push(node);
        }
        assert!(restarted.iter().all(CouncilNode::elections_held_on_return));
        // openraft brings the old leader back at its old term, so the
        // others hear from it; gossip names no live leader, so the grace
        // ends the leader's own hold.
        let timeout = Duration::from_millis(fast_config().election_timeout_max_ms);
        let within =
            crate::council::return_hold::return_hold_grace(timeout) + Duration::from_secs(5);
        let leader = wait_for_leader(&restarted, within)
            .await
            .expect("no leader after a whole-council restart");
        tokio::time::timeout(
            within,
            restarted[(leader - 1) as usize].write(RaftRequest::Noop),
        )
        .await
        .expect("no write committed after a whole-council restart")
        .unwrap();
        for node in &restarted {
            assert!(
                wait_for_release(node, within).await,
                "node {} still holds its elections",
                node.raft_id
            );
        }
        for node in &restarted {
            node.shutdown().await.unwrap();
        }
    }
}
