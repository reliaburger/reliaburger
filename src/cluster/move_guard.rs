//! The node's half of a move (#657), in its placement reconciler.
//!
//! Every placement poll passes through [`MoveGuard::admit`] before the
//! reconciler acts on it. The guard writes the fences the leader's moves
//! ask for, durably, and only then strips from the assignment every
//! replica the node's fence no longer lets it run. The reconciler then
//! does what it always does: a replica missing from its app's ordinals is
//! scaled in, and an app left with none retires. Once a pass has run, the
//! guard tells the leader what it sees ([`MoveGuard::reports`]).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::bun::agent::InstanceStatus;
use crate::cluster::orchestrate::NodeAssignments;
use crate::grill::InstanceIdentity;
use crate::meat::NodeId;
use crate::moves::MovePhase;
use crate::moves::fence::{self, Binding, MoveFence};
use crate::moves::node::{self, MoveOrder, MoveReport, NodeMoves, Observed};
use crate::moves::types::Replica;

/// The most one stale answer adds to the time a node has been hearing its
/// council: two polls' worth, so an answer that comes a little late still
/// counts in full, and a stall counts for next to nothing (#3448).
const STALE_GAP_CAP: std::time::Duration =
    crate::cluster::orchestrate::RECONCILE_INTERVAL.saturating_mul(2);

/// Answers in a row that named one council the fence has left.
#[derive(Debug)]
struct StaleRun {
    council: String,
    /// When the last one arrived, on
    /// [`boot_clock_ns`](crate::onion::lease::boot_clock_ns).
    last_ns: u64,
    /// How long the node has been hearing them: the gaps between them, each
    /// at most [`STALE_GAP_CAP`].
    heard: std::time::Duration,
}

/// The node's fence, and where it lives.
#[derive(Default)]
pub struct MoveGuard {
    /// Moves whose managed volumes this node, as their target, holds a
    /// durable, verified copy of.
    imported: std::collections::BTreeSet<crate::moves::MoveId>,
    /// Imports in flight, one task per move, with how far each has got.
    imports: std::collections::HashMap<crate::moves::MoveId, ImportTask>,
    progress: std::collections::HashMap<crate::moves::MoveId, Arc<ImportProgress>>,
    /// Each import's stop flag. A blocking import can't be aborted, so a
    /// cancelled move sets this and clears its staging only once the
    /// import has stopped (#657 step 2 review round 2, R2S-3).
    stops: std::collections::HashMap<crate::moves::MoveId, Arc<AtomicBool>>,
    /// Moves whose volumes this node has made live (switched in, or a
    /// failover's cut activated) since it started: until then, the standby
    /// cut handler takes no cut of their apps. A later pass whose check of
    /// such a copy fails keeps its replica (#3359). In memory only, so a
    /// restarted Bun checks afresh and a failing check leaves the replica
    /// out again (#3398).
    made_live: std::collections::BTreeSet<crate::moves::MoveId>,
    /// Moves this node can't carry the volumes of, and why, found before
    /// the source stops the replica ([`MoveGuard::vet`]).
    refusals: std::collections::BTreeMap<crate::moves::MoveId, String>,
    /// Restores whose restored copy this node, as their target, has
    /// switched in at the live path (#3265 review).
    switched: std::collections::BTreeSet<crate::moves::MoveId>,
    /// Restores whose archive this node, as their target, can't unpack and
    /// never will: the archive reader's code, and why (#2115).
    restore_failures: std::collections::BTreeMap<crate::moves::MoveId, (String, String)>,
    /// The node's managed volumes directory, once the agent has said.
    volumes_dir: Option<PathBuf>,
    /// `None` for an ephemeral test node with no state directory: its fence
    /// lives in memory only.
    path: Option<PathBuf>,
    fence: MoveFence,
    /// The volumes this node set aside as a source, and when; saved at
    /// `tombstones_path` when the node has a state directory.
    tombstones: crate::moves::tombstones::TombstoneLedger,
    tombstones_path: Option<PathBuf>,
    /// When this node last counted time against its tombstones, and last
    /// saved the ledger for that alone (monotonic).
    tombstone_tick: Option<std::time::Instant>,
    tombstones_saved: Option<std::time::Instant>,
    /// The node whose fence problems `relish wtf` hears of, once set.
    node: Option<String>,
    /// The stale answers since the last one the fence could follow.
    stale: Option<StaleRun>,
}

impl MoveGuard {
    /// Load the fence from the node's state directory. An unreadable fence
    /// is an error: reading it as empty could start a replica the node gave
    /// up. Blocking I/O.
    pub fn load(state_dir: Option<&std::path::Path>) -> std::io::Result<Self> {
        let path = state_dir.map(fence::path);
        let fence = match &path {
            Some(path) => fence::load(path)?,
            None => MoveFence::default(),
        };
        let tombstones_path = state_dir.map(crate::moves::tombstones::path);
        // An unreadable ledger only means old tombstones wait for an
        // operator: nothing runs or is lost because of it, so the node
        // starts.
        let tombstones = match &tombstones_path {
            Some(path) => crate::moves::tombstones::load(path).unwrap_or_else(|error| {
                crate::diag!(
                    "moves: can't read the tombstone ledger {}: {error}; old tombstones stay \
                     until `relish volumes delete`",
                    path.display()
                );
                Default::default()
            }),
            None => Default::default(),
        };
        Ok(Self {
            path,
            fence,
            tombstones,
            tombstones_path,
            ..Self::default()
        })
    }

    /// Record this guard's fence problems under `node`, for the
    /// diagnostics `relish wtf` reads.
    pub fn reporting_as(mut self, node: &str) -> Self {
        self.node = Some(node.to_string());
        crate::moves::tombstones::record_held(node, &self.tombstones);
        self
    }

    fn record_problem(&self, problem: Option<fence::FenceProblem>) {
        if let Some(node) = &self.node {
            fence::record_problem(node, problem, unix_now());
        }
    }

    /// The fence as it stands.
    pub fn fence(&self) -> &MoveFence {
        &self.fence
    }

    /// Count an answer that named `council`, which the fence has left, and
    /// say how long the node has been hearing that council now. Another
    /// council starts from nothing.
    ///
    /// The clock runs through a suspend, as the writer lease's does, so a
    /// suspend looks like any other stall and adds one capped gap.
    fn hear_stale(&mut self, council: &str, now_ns: u64) -> std::time::Duration {
        let heard = match &self.stale {
            Some(run) if run.council == council => {
                let gap = std::time::Duration::from_nanos(now_ns.saturating_sub(run.last_ns));
                run.heard + gap.min(STALE_GAP_CAP)
            }
            _ => std::time::Duration::ZERO,
        };
        self.stale = Some(StaleRun {
            council: council.to_string(),
            last_ns: now_ns,
            heard,
        });
        heard
    }

    /// Write the fences the assignment's moves ask for, then strip what the
    /// fence no longer lets this node run. An error leaves the assignment
    /// untouched and must stop the pass: the node can't act on a move it
    /// couldn't fence.
    pub async fn admit(&mut self, assignments: &mut NodeAssignments) -> std::io::Result<()> {
        self.admit_at(assignments, crate::onion::lease::boot_clock_ns())
            .await
    }

    /// [`admit`](Self::admit), for an answer that arrived at `now_ns` on
    /// [`boot_clock_ns`](crate::onion::lease::boot_clock_ns).
    async fn admit_at(
        &mut self,
        assignments: &mut NodeAssignments,
        now_ns: u64,
    ) -> std::io::Result<()> {
        let mut next = self.fence.clone();
        let mut binding = if assignments.move_generation.is_empty() {
            Binding::Same
        } else {
            next.bind(&assignments.move_generation)
        };
        if binding == Binding::Stale {
            let heard = self.hear_stale(&assignments.move_generation, now_ns);
            // An earlier generation of the council the fence follows comes
            // only from a leader whose state lags, however long it lags:
            // following it could start a replica the fence gave up while
            // its target runs it. That stays stale for good.
            if !next.may_follow(&assignments.move_generation) {
                self.record_problem(Some(fence::FenceProblem::StaleCouncil));
                return Err(std::io::Error::other(format!(
                    "the answer names council {}, an earlier state of the council this node's \
                     move fence follows ({}); a leader whose state lags sent it, so the node \
                     waits for a fresh one",
                    assignments.move_generation,
                    next.generation().unwrap_or("-")
                )));
            }
            if heard < fence::STALE_REBIND_AFTER {
                self.record_problem(Some(fence::FenceProblem::StaleCouncil));
                return Err(std::io::Error::other(format!(
                    "the answer names council {}, which this node's move fence has already left; \
                     it came from older state, so the node waits for a fresh one (heard for {} s; \
                     after {} s it follows that council anyway)",
                    assignments.move_generation,
                    heard.as_secs(),
                    fence::STALE_REBIND_AFTER.as_secs()
                )));
            }
            // No lagging answer lasts this long: the cluster runs that
            // council now (#694's two recoveries at one epoch, say).
            crate::diag!(
                "moves: the answers have named council {}, which this node's move fence had \
                 left, for {} s; following it, and dropping the fence's entries",
                assignments.move_generation,
                heard.as_secs()
            );
            binding = Binding::Bound {
                dropped: next.rebind(&assignments.move_generation),
            };
        }
        self.stale = None;
        self.record_problem(None);
        match binding {
            Binding::Stale => {}
            Binding::Bound { dropped } if dropped > 0 => crate::diag!(
                "moves: this node's move fence belongs to another council (it was recovered or \
                 restored, or this data directory came from another cluster); dropping its \
                 {dropped} entries and following council {}",
                assignments.move_generation
            ),
            Binding::Same | Binding::Bound { .. } => {}
        }
        let rebound = binding != Binding::Same;
        let mut due = node::fences_due(&assignments.moves, &next);
        // A source that refused the move never stops for it (S2-1, S2-4):
        // the leader cancels it on the refusal.
        due.retain(|(replica, _)| {
            !assignments
                .moves
                .outgoing
                .iter()
                .any(|order| &order.replica == replica && self.refusals.contains_key(&order.id))
        });
        if rebound || !due.is_empty() {
            for (replica, epoch) in &due {
                next.retire(replica, *epoch);
            }
            if let Some(path) = self.path.clone() {
                let to_save = next.clone();
                tokio::task::spawn_blocking(move || fence::save(&path, &to_save))
                    .await
                    .map_err(std::io::Error::other)??;
            }
            for (replica, epoch) in &due {
                crate::diag!("moves: fenced {replica} at epoch {epoch}; it stops here");
            }
            self.fence = next;
        }
        strip_fenced(assignments, &self.fence);
        Ok(())
    }

    /// Check, before the source stops anything, that this node can carry
    /// each new move's volumes (#657 step 2 review, S2-1 and S2-4): a
    /// source serves only plain-directory volumes, and without node
    /// certificates only with its own development opt-in; a target can't
    /// import onto Btrfs. A move this node can't carry is refused: the
    /// source doesn't fence it, the target doesn't say it's ready, and the
    /// leader cancels it. Call it before [`MoveGuard::admit`].
    pub async fn vet(&mut self, links: &VolumeLinks<'_>, assignments: &NodeAssignments) {
        let moves = &assignments.moves;
        let listed: std::collections::BTreeSet<_> = moves
            .incoming
            .iter()
            .chain(&moves.outgoing)
            .map(|order| order.id)
            .collect();
        self.refusals.retain(|id, _| listed.contains(id));
        self.restore_failures.retain(|id, _| listed.contains(id));
        // A restore's target opens sealed archives: without the master key
        // it never can, and says so by its own code before the home stops
        // anything (#2115).
        for order in moves.incoming.iter().filter(|order| {
            order.restore.is_some()
                && matches!(order.phase, MovePhase::Requested | MovePhase::Prepared)
        }) {
            if crate::moves::restore::archive_seal(links.node_name).is_none() {
                self.fail_restore(
                    order.id,
                    crate::moves::restore::NO_MASTER_KEY,
                    "this node has no master key to open sealed archives with".to_string(),
                );
            }
        }
        let unvetted = |order: &&MoveOrder| {
            !order.volumes.is_empty()
                && matches!(order.phase, MovePhase::Requested | MovePhase::Prepared)
        };
        // A restore's source serves nothing: its data comes from an archive.
        let outgoing: Vec<MoveOrder> = moves
            .outgoing
            .iter()
            .filter(unvetted)
            .filter(|order| order.restore.is_none())
            .cloned()
            .collect();
        let incoming: Vec<MoveOrder> = moves
            .incoming
            .iter()
            .filter(unvetted)
            .filter(|order| order.phase == MovePhase::Requested)
            .cloned()
            .collect();
        if outgoing.is_empty() && incoming.is_empty() {
            return;
        }
        let Some(volumes_dir) = self.volumes_dir(links).await else {
            return;
        };
        let https = links.cluster_http.scheme() == "https";
        for order in outgoing {
            let reason = source_refusal(&volumes_dir, &order, https, links.policy).await;
            self.refuse(&order, reason);
        }
        for order in incoming {
            let reason = target_refusal(&volumes_dir, order.sized).await;
            self.refuse(&order, reason);
        }
    }

    fn fail_restore(&mut self, id: crate::moves::MoveId, code: &str, reason: String) {
        if self
            .restore_failures
            .insert(id, (code.to_string(), reason.clone()))
            .is_none()
        {
            crate::diag!("moves: this node can't restore {id} ({code}): {reason}");
        }
    }

    fn refuse(&mut self, order: &MoveOrder, reason: Option<String>) {
        match reason {
            Some(reason) => {
                if self.refusals.insert(order.id, reason.clone()).is_none() {
                    crate::diag!("moves: this node can't carry {}: {reason}", order.id);
                }
            }
            None => {
                self.refusals.remove(&order.id);
            }
        }
    }

    /// What this node tells the leader about its moves, from what its
    /// runtime reports once the pass has acted.
    pub fn reports(
        &self,
        node_name: &str,
        assignments: &NodeAssignments,
        statuses: &[InstanceStatus],
    ) -> Vec<MoveReport> {
        if assignments.moves.is_empty() {
            return Vec::new();
        }
        let observed = observed(statuses, &assignments.moves);
        // Say why a source holds back `Fenced` when its replica's instance
        // failed and the runtime can't confirm it exited: otherwise the move
        // just times out.
        for status in statuses {
            if status.state == "failed"
                && status.exit_code.is_none()
                && assignments
                    .moves
                    .outgoing
                    .iter()
                    .any(|order| order.replica.app.name == status.app_name)
            {
                crate::diag!(
                    "moves: {} failed and its exit isn't confirmed, so it may still run; this \
                     node won't report it stopped until the runtime does",
                    status.id
                );
            }
        }
        let placed = |replica: &Replica| {
            assignments.apps.iter().any(|app| {
                app.name == replica.app.name
                    && app.namespace == replica.app.namespace
                    && app.ordinals.contains(&replica.ordinal)
            })
        };
        let mut reports = node::reports(
            &NodeId(node_name.to_string()),
            &assignments.epochs,
            &assignments.moves,
            &self.fence,
            &observed,
            placed,
            // The target pulls the image when it starts the replica.
            // TODO(#657): pull it while the move is prepared, step 2. A
            // target that refused the move isn't ready for it.
            |replica| {
                !assignments.moves.incoming.iter().any(|order| {
                    &order.replica == replica
                        && (self.refusals.contains_key(&order.id)
                            || self.restore_failures.contains_key(&order.id))
                })
            },
            |id| self.imported.contains(&id),
        );
        for order in assignments
            .moves
            .incoming
            .iter()
            .chain(&assignments.moves.outgoing)
        {
            if let Some(reason) = self.refusals.get(&order.id)
                && !order.phase.activated()
                && !order.phase.is_finished()
            {
                reports.push(MoveReport::Refused {
                    id: order.id,
                    node: NodeId(node_name.to_string()),
                    reason: reason.clone(),
                });
            }
        }
        for order in &assignments.moves.incoming {
            if order.phase.past_activation() && self.switched.contains(&order.id) {
                reports.push(MoveReport::Switched {
                    id: order.id,
                    node: NodeId(node_name.to_string()),
                });
            }
            if let Some((code, reason)) = self.restore_failures.get(&order.id)
                && !order.phase.activated()
                && !order.phase.is_finished()
            {
                reports.push(MoveReport::RestoreFailed {
                    id: order.id,
                    node: NodeId(node_name.to_string()),
                    code: code.clone(),
                    reason: crate::moves::restore::clipped(reason),
                });
            }
        }
        for (id, progress) in &self.progress {
            reports.push(MoveReport::Importing {
                id: *id,
                node: NodeId(node_name.to_string()),
                bytes: progress.bytes.load(Ordering::Relaxed),
                entries: progress.entries.load(Ordering::Relaxed),
                started_at_unix_ms: progress.started_at_unix_ms,
            });
        }
        // A source says how far its hashing is, once a target has asked
        // for the manifests: until they're built the target can't write a
        // byte, and the leader must tell a large volume from a stuck one
        // (#3138).
        for order in &assignments.moves.outgoing {
            if order.phase == MovePhase::SourceFenced
                && let Some(counts) = crate::moves::serving::hashing(node_name, order.id)
            {
                reports.push(MoveReport::Hashing {
                    id: order.id,
                    node: NodeId(node_name.to_string()),
                    bytes: counts.bytes,
                    entries: counts.entries,
                    done: counts.done,
                    started_at_unix_ms: counts.started_at_unix_ms,
                });
            }
        }
        reports
    }
}

type ImportTask = tokio::task::JoinHandle<Result<(), ImportFailure>>;

/// How far one import has got: the import's blocking thread counts, and
/// the node's reports read.
#[derive(Default)]
struct ImportProgress {
    /// Bytes fetched and written. Shared on its own so a restore's archive
    /// reader can count into it (#2115).
    bytes: Arc<AtomicU64>,
    /// Files, directories and links made (#3176), shared the same way.
    entries: Arc<AtomicU64>,
    /// When this attempt started, in milliseconds since the Unix epoch: a
    /// retry starts from zero under a later one (#3175).
    started_at_unix_ms: u64,
}

/// Why an import didn't finish.
#[derive(Debug)]
enum ImportFailure {
    /// Worth another try on the next pass (the source didn't answer, a
    /// chunk failed its digest, the disk was briefly full).
    Retry(String),
    /// It can never succeed on this node: the target refuses the move, and
    /// the leader cancels it before activation (#657 step 3 review, T5).
    Refuse(String),
    /// A restore's archive can't be unpacked, and never will be: `code` is
    /// the archive reader's name for why (#2115).
    Archive { code: String, reason: String },
}

impl From<String> for ImportFailure {
    fn from(reason: String) -> Self {
        ImportFailure::Retry(reason)
    }
}

/// How often the tombstone ledger is saved for its ageing alone.
const TOMBSTONE_SAVE_EVERY: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// How long a target waits for a source to answer one ask for its
/// manifests. The source answers within seconds, with the manifests or with
/// "still hashing" (`202 Accepted`), and the target asks again.
const MANIFEST_ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How long a target waits for the manifests themselves, once the source
/// has started sending them.
const MANIFEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// How long a target waits before it asks again, after "still hashing". The
/// source has already held the ask for a couple of seconds; this only keeps
/// a source that answers at once from being asked in a tight loop.
const MANIFEST_ASK_AGAIN: std::time::Duration = std::time::Duration::from_millis(250);

/// The most bytes of manifests a target reads from a source.
const MAX_MANIFEST_BYTES: u64 = 256 * 1024 * 1024;

/// How a node reaches another to carry a volume.
pub struct VolumeLinks<'a> {
    /// The node's agent, for its volumes directory.
    pub cmd_tx: &'a tokio::sync::mpsc::Sender<crate::bun::agent::AgentCommand>,
    /// mTLS to other nodes.
    pub cluster_http: &'a crate::cluster::ClusterHttp,
    /// The node's service token.
    pub service_token: &'a Option<String>,
    /// Where every node's API is.
    pub directory: &'a tokio::sync::watch::Receiver<crate::mustard::directory::NodeDirectory>,
    /// This node's name.
    pub node_name: &'a str,
    /// This node's rule for serving volumes without node certificates.
    pub policy: crate::moves::serving::VolumeTransferPolicy,
}

impl MoveGuard {
    /// Carry the volumes of this node's moves (#657, step 2), after
    /// [`MoveGuard::admit`] and before the reconciler deploys anything:
    ///
    /// - as a target, import each move's volumes once its source has
    ///   fenced (in the background; a finished import is reported
    ///   `Imported`), and once the move has activated make the imported
    ///   copy the live volume. A replica whose copy can't be switched in is
    ///   left out of the assignment: it must never start on an empty volume;
    /// - as a source, once the move has activated, rename its old copy to a
    ///   labelled tombstone.
    pub async fn carry_volumes(
        &mut self,
        links: &VolumeLinks<'_>,
        assignments: &mut NodeAssignments,
    ) {
        // What this node serves its frozen volumes from: the moves the
        // leader says it's the source of (#657 step 2 review, S2-5).
        crate::moves::serving::record_outgoing(links.node_name, &assignments.moves.outgoing);
        // Which volumes still wait for a moved copy here: the volume layer
        // refuses to make those empty, and sets other staging aside (R2S-2).
        crate::moves::serving::record_switches_owed(
            links.node_name,
            crate::moves::serving::switches_owed_by(&assignments.moves.incoming),
        );
        if !self.tombstones.is_empty() {
            self.keep_tombstone_time(&assignments.moves.outgoing).await;
            if let Some(volumes_dir) = self.volumes_dir(links).await {
                let outgoing = assignments.moves.outgoing.clone();
                self.remove_due_tombstones(links, &volumes_dir, &outgoing)
                    .await;
            }
        }
        let carrying = assignments
            .moves
            .incoming
            .iter()
            .chain(&assignments.moves.outgoing)
            .any(|order| !order.volumes.is_empty());
        if !carrying {
            crate::moves::serving::record_not_live(links.node_name, Default::default());
            return;
        }
        let Some(volumes_dir) = self.volumes_dir(links).await else {
            return;
        };
        self.reap_imports().await;
        let incoming: Vec<_> = assignments
            .moves
            .incoming
            .iter()
            .filter(|order| !order.volumes.is_empty())
            .cloned()
            .collect();
        // Every app whose moved volume this node hasn't made live yet: the
        // standby cut handler takes no cut of it. Recorded before this pass
        // acts, so a cut asked for while it does is refused too.
        let app_of = |order: &MoveOrder| {
            (
                order.replica.app.namespace.clone(),
                order.replica.app.name.clone(),
            )
        };
        let mut not_live: std::collections::BTreeSet<(String, String)> = incoming
            .iter()
            .filter(|order| order.phase.past_activation() && !self.made_live.contains(&order.id))
            .map(app_of)
            .collect();
        crate::moves::serving::record_not_live(links.node_name, not_live.clone());
        // A replica this node has handed on again (an outgoing order past
        // activation) owes nothing for the move that brought it here: its
        // record of the copy would only refuse a later empty start of a
        // replica that lives elsewhere now (review of #3322, A).
        let handed_on: std::collections::BTreeSet<Replica> = assignments
            .moves
            .outgoing
            .iter()
            .filter(|order| order.phase.past_activation())
            .filter(|order| !came_back(order, &assignments.moves.incoming))
            .map(|order| order.replica.clone())
            .collect();
        let owes = |order: &MoveOrder| !handed_on.contains(&order.replica);
        for order in &incoming {
            match order.phase {
                MovePhase::SourceFenced
                    if !self.imported.contains(&order.id)
                        && !self.imports.contains_key(&order.id)
                        && !self.restore_failures.contains_key(&order.id) =>
                {
                    if order.restore.is_some() {
                        self.start_restore(links, &volumes_dir, order);
                    } else {
                        self.start_import(links, &volumes_dir, order);
                    }
                }
                MovePhase::Cancelled => {
                    if let Some(stop) = self.stops.get(&order.id) {
                        stop.store(true, Ordering::Relaxed);
                    }
                    // Clear only once the import has stopped; the order
                    // stays listed, so the next pass clears it (R2S-3).
                    if self
                        .imports
                        .get(&order.id)
                        .is_some_and(|task| !task.is_finished())
                    {
                        continue;
                    }
                    self.imports.remove(&order.id);
                    self.progress.remove(&order.id);
                    self.stops.remove(&order.id);
                    if let Err(reason) = clear_staging(&volumes_dir, order).await {
                        crate::diag!("moves: can't clear {}'s staged volumes: {reason}", order.id);
                    }
                }
                // A failover leaves no proof on this node before activation
                // (no staging, no receipt), so the record of the owed copy
                // starts from the first pass that lists the order. That
                // leaves no gap the leader opens: a failover is one council
                // entry, which places the replica here, at its new epoch, and
                // records the move at `ActivationAuthorised`, and `node_view`
                // lists the order to this node from then on, for as long as
                // the replica is placed here, until the record is forgotten
                // (it's kept while it's the replica's latest move) or the app
                // is deleted. An answer from a leader whose state is older
                // carries neither the placement nor the order. What's left is
                // a node whose disk was wiped after that pass and whose order
                // has since been forgotten: an ordinary lost disk. The
                // standby's received cuts aren't taken as proof either (review
                // of #3322, b): an app whose home was written off is started
                // afresh on a new volume, maybe on its standby, while the
                // standby keeps the old copy aside, and refusing an empty
                // volume wherever a whole cut is held would block that start.
                phase if phase.past_activation() && order.failover_cut.is_some() => {
                    let activated = match volume_sizes(assignments, order) {
                        Some(sizes) => {
                            activate_failover(&volumes_dir, order, sizes, owes(order)).await
                        }
                        None => Err("this pass doesn't carry the app's spec".to_string()),
                    };
                    if activated.is_ok() {
                        not_live.remove(&app_of(order));
                        self.made_live.insert(order.id);
                    }
                    // Made live by an earlier pass of this Bun: as for a
                    // switched-in copy below, a later failed check keeps
                    // the replica (#3359).
                    if let Err(reason) = activated
                        && !self.made_live.contains(&order.id)
                    {
                        crate::diag!(
                            "moves: {} can't start here yet: the standby's cut it failed over \
                             to isn't live ({reason})",
                            order.replica
                        );
                        strip_replica(assignments, &order.replica);
                    }
                }
                phase if phase.past_activation() => {
                    let switched = switch_in(&volumes_dir, order, owes(order)).await;
                    match switched {
                        // Made live by an earlier pass of this Bun: the
                        // replica may run on it, and a check that fails
                        // later doesn't undo that (#3359). Leaving it out
                        // would retire it, and take it out of the writer
                        // lease book for the pass.
                        Err(reason) if self.made_live.contains(&order.id) => {
                            crate::diag!(
                                "moves: {}'s moved volume is live here, but checking it again \
                                 failed ({reason}); it keeps running",
                                order.replica
                            );
                        }
                        Err(reason) => {
                            crate::diag!(
                                "moves: {} can't start here yet: its moved volume isn't in place ({reason})",
                                order.replica
                            );
                            strip_replica(assignments, &order.replica);
                        }
                        Ok(()) => {
                            not_live.remove(&app_of(order));
                            self.made_live.insert(order.id);
                            if order.restore.is_some() {
                                self.switched.insert(order.id);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        crate::moves::serving::record_not_live(links.node_name, not_live);
        let live: std::collections::BTreeSet<_> = incoming.iter().map(|order| order.id).collect();
        // A move the leader no longer lists (forgotten, or its app deleted)
        // owes this node nothing.
        self.made_live.retain(|id| live.contains(id));
        self.imported.retain(|id| live.contains(id));
        self.switched.retain(|id| live.contains(id));
        // An import whose move this node no longer hears of stops too.
        for (id, stop) in &self.stops {
            if !live.contains(id) {
                stop.store(true, Ordering::Relaxed);
            }
        }
        for order in assignments
            .moves
            .outgoing
            .iter()
            .filter(|order| !order.volumes.is_empty() && order.phase.past_activation())
            // The replica came back here by a later move: the copy at the
            // live path is that move's, not this one's to set aside (review
            // of #3344). The leader no longer lists such a move; this holds
            // against one whose state lags.
            .filter(|order| !came_back(order, &assignments.moves.incoming))
            // A restore in place has its source as its target: the copy at
            // the live path is the restored one (#2115).
            .filter(|order| {
                !(order.restore.is_some()
                    && order
                        .peer
                        .as_ref()
                        .is_some_and(|peer| peer.0 == links.node_name))
            })
        {
            match tombstone_source(&volumes_dir, order).await {
                Ok(()) => self.note_tombstones(order).await,
                Err(reason) => crate::diag!(
                    "moves: can't label {}'s old volume: {reason}",
                    order.replica
                ),
            }
        }
    }

    /// Note a move's tombstones in the ledger, durably, the first time this
    /// node sees them set aside.
    async fn note_tombstones(&mut self, order: &MoveOrder) {
        let mut changed = false;
        for volume in &order.volumes {
            let mut tombstone = crate::moves::tombstones::Tombstone::set_aside(
                order.replica.clone(),
                order.id,
                order.epoch,
                volume.clone(),
            );
            // `relish volumes` says when a tombstone goes, which depends on
            // what set it aside (#3353).
            tombstone.failover = order.failover_cut.is_some();
            changed |= self.tombstones.note(tombstone);
        }
        // A failover's old copy may hold the writes the failover lost: it's
        // kept until an operator removes it (#2114, decided question 8).
        if order.phase == MovePhase::Completed && order.failover_cut.is_none() {
            changed |= self.tombstones.complete(order.id);
        }
        if changed {
            self.save_tombstones().await;
        }
    }

    /// Start the day of each tombstone whose move the leader now lists as
    /// completed, and count the monotonic time since the last pass against
    /// those already started (#657 step 3 review, T1 and T2). Saved at most
    /// every [`TOMBSTONE_SAVE_EVERY`] for the ageing alone, so a restart
    /// loses at most that much of a tombstone's age (and only delays it).
    async fn keep_tombstone_time(&mut self, outgoing: &[MoveOrder]) {
        let now = std::time::Instant::now();
        let elapsed = self
            .tombstone_tick
            .map(|then| now.saturating_duration_since(then))
            .unwrap_or_default();
        self.tombstone_tick = Some(now);
        self.age_tombstones(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
        let mut changed = false;
        for order in outgoing
            .iter()
            .filter(|order| order.phase == MovePhase::Completed && order.failover_cut.is_none())
        {
            changed |= self.tombstones.complete(order.id);
        }
        let stale = self
            .tombstones_saved
            .is_none_or(|saved| now.saturating_duration_since(saved) >= TOMBSTONE_SAVE_EVERY);
        if changed || stale {
            self.save_tombstones().await;
            self.tombstones_saved = Some(now);
        }
    }

    /// Count `elapsed_ms` against every tombstone whose move completed.
    pub fn age_tombstones(&mut self, elapsed_ms: u64) {
        self.tombstones.age(elapsed_ms);
    }

    async fn save_tombstones(&self) {
        if let Some(node) = &self.node {
            crate::moves::tombstones::record_held(node, &self.tombstones);
        }
        let Some(path) = self.tombstones_path.clone() else {
            return;
        };
        let ledger = self.tombstones.clone();
        let saved =
            tokio::task::spawn_blocking(move || crate::moves::tombstones::save(&path, &ledger))
                .await;
        if !matches!(saved, Ok(Ok(()))) {
            crate::diag!("moves: can't save the tombstone ledger: {saved:?}");
        }
    }

    /// Remove the tombstones kept a day since their move completed,
    /// through the same path `relish volumes delete` takes (#2121): the
    /// agent refuses while an instance of the app runs here, and the next
    /// pass asks again. A move that never completed keeps its tombstones,
    /// and so does one the leader still lists as anything but completed.
    pub async fn remove_due_tombstones(
        &mut self,
        links: &VolumeLinks<'_>,
        volumes_dir: &Path,
        outgoing: &[MoveOrder],
    ) {
        let held = |id| {
            outgoing
                .iter()
                .any(|order| order.id == id && order.phase != MovePhase::Completed)
        };
        let due = self.tombstones.due(held);
        let mut changed = false;
        for tombstone in due {
            let mount = tombstone.mount_path();
            if !tombstone_on_disk(volumes_dir, &tombstone) {
                // Gone already: an operator removed it, or a removal
                // finished just before a crash.
                changed |= self.tombstones.forget(&tombstone);
                continue;
            }
            let (response, answer) = tokio::sync::oneshot::channel();
            let asked = links
                .cmd_tx
                .send(crate::bun::agent::AgentCommand::VolumeRemove {
                    namespace: tombstone.replica.app.namespace.clone(),
                    app_name: tombstone.replica.app.name.clone(),
                    path: mount.clone(),
                    node: links.node_name.to_string(),
                    response,
                })
                .await;
            if asked.is_err() {
                break;
            }
            match tokio::time::timeout(std::time::Duration::from_secs(60), answer).await {
                Ok(Ok(Ok(_))) => {
                    crate::diag!(
                        "moves: removed {}'s tombstone {mount}: its day passed",
                        tombstone.replica
                    );
                    changed |= self.tombstones.forget(&tombstone);
                }
                Ok(Ok(Err(error))) => crate::diag!(
                    "moves: can't remove {}'s tombstone {mount} yet: {error}",
                    tombstone.replica
                ),
                _ => {}
            }
        }
        if changed {
            self.save_tombstones().await;
        }
    }

    /// This node's volumes directory, asked of the agent once and kept.
    pub(crate) async fn volumes_dir(&mut self, links: &VolumeLinks<'_>) -> Option<PathBuf> {
        if self.volumes_dir.is_none() {
            let (response, answer) = tokio::sync::oneshot::channel();
            let asked = links
                .cmd_tx
                .send(crate::bun::agent::AgentCommand::VolumesDir { response })
                .await;
            if asked.is_ok() {
                self.volumes_dir = tokio::time::timeout(std::time::Duration::from_secs(5), answer)
                    .await
                    .ok()
                    .and_then(Result::ok);
            }
        }
        self.volumes_dir.clone()
    }

    async fn reap_imports(&mut self) {
        let done: Vec<_> = self
            .imports
            .iter()
            .filter(|(_, task)| task.is_finished())
            .map(|(id, _)| *id)
            .collect();
        for id in done {
            self.progress.remove(&id);
            self.stops.remove(&id);
            let Some(task) = self.imports.remove(&id) else {
                continue;
            };
            match task.await {
                Ok(Ok(())) => {
                    crate::diag!("moves: {id}'s volumes are here, verified and durable");
                    self.imported.insert(id);
                }
                Ok(Err(ImportFailure::Retry(reason))) => {
                    crate::diag!("moves: importing {id}'s volumes failed: {reason}; trying again")
                }
                Ok(Err(ImportFailure::Refuse(reason))) => {
                    crate::diag!("moves: this node can't take {id}'s volumes: {reason}");
                    self.refusals.insert(id, reason);
                }
                Ok(Err(ImportFailure::Archive { code, reason })) => {
                    self.fail_restore(id, &code, reason);
                }
                Err(error) => {
                    crate::diag!("moves: importing {id}'s volumes stopped: {error}; trying again")
                }
            }
        }
    }

    fn start_import(&mut self, links: &VolumeLinks<'_>, volumes_dir: &Path, order: &MoveOrder) {
        let Some(source) = order.peer.clone() else {
            return;
        };
        // Copy the source's address out of the directory in one statement.
        let address = links
            .directory
            .borrow()
            .endpoints
            .get(&source)
            .map(|endpoints| endpoints.api_address);
        let Some(address) = address else {
            crate::diag!(
                "moves: {source} has no known API address yet; importing {}'s volumes waits",
                order.id
            );
            return;
        };
        let base = links.cluster_http.url(&address.to_string(), "");
        // Bound to the source (#3273): the volume is only taken from the
        // node the leader named, not from any node the cluster CA signed,
        // whoever answers at that address.
        let client = match links.cluster_http.client_bound_to(&source.0) {
            Ok(client) => client,
            Err(error) => {
                crate::diag!(
                    "moves: no client bound to {source} for {}'s volumes: {error}",
                    order.id
                );
                return;
            }
        };
        let token = links.service_token.clone();
        let id = order.id;
        let order = order.clone();
        let volumes_dir = volumes_dir.to_path_buf();
        let progress = Arc::new(ImportProgress {
            started_at_unix_ms: crate::moves::serving::attempt_started_now(),
            ..ImportProgress::default()
        });
        let counted = progress.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let task = tokio::spawn(async move {
            import_volumes(client, token, base, volumes_dir, order, counted, stopped).await
        });
        self.imports.insert(id, task);
        self.progress.insert(id, progress);
        self.stops.insert(id, stop);
    }
}

impl MoveGuard {
    /// Unpack a restore's archives into staging beside each live volume, in
    /// the background (#2115).
    fn start_restore(&mut self, links: &VolumeLinks<'_>, volumes_dir: &Path, order: &MoveOrder) {
        let Some(seal) = crate::moves::restore::archive_seal(links.node_name) else {
            self.fail_restore(
                order.id,
                crate::moves::restore::NO_MASTER_KEY,
                "this node has no master key to open sealed archives with".to_string(),
            );
            return;
        };
        let id = order.id;
        let order = order.clone();
        let volumes_dir = volumes_dir.to_path_buf();
        let progress = Arc::new(ImportProgress {
            started_at_unix_ms: crate::moves::serving::attempt_started_now(),
            ..ImportProgress::default()
        });
        let counts = crate::grill::archive::RestoreCounts {
            bytes: progress.bytes.clone(),
            entries: progress.entries.clone(),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let task = tokio::spawn(async move {
            restore_volumes(volumes_dir, order, seal, counts, stopped).await
        });
        self.imports.insert(id, task);
        self.progress.insert(id, progress);
        self.stops.insert(id, stop);
    }
}

/// Unpack each of a restore's archives into the move's staging beside its
/// live volume, sync it, and write the move's receipt for it. A volume
/// whose receipt is already there for this move is done. The staging is
/// made as this node makes the volume, with the size the app's spec gives
/// it now, so the target's quota or image size applies to the restored
/// copy.
async fn restore_volumes(
    volumes_dir: PathBuf,
    order: MoveOrder,
    seal: Arc<crate::grill::archive::ArchiveSeal>,
    counts: crate::grill::archive::RestoreCounts,
    stop: Arc<AtomicBool>,
) -> Result<(), ImportFailure> {
    let Some(restore) = order.restore.clone() else {
        return Err(ImportFailure::Refuse("the move restores nothing".into()));
    };
    let archive_failure = |error: crate::grill::archive::ArchiveError| {
        if crate::moves::restore::worth_retrying(&error) {
            ImportFailure::Retry(error.to_string())
        } else {
            ImportFailure::Archive {
                code: error.code().to_string(),
                reason: error.to_string(),
            }
        }
    };
    // Never open a source the council shouldn't have stored (#3265 review).
    crate::moves::restore::check_source(&restore).map_err(|reason| ImportFailure::Archive {
        code: crate::moves::restore::INVALID_SOURCE.to_string(),
        reason,
    })?;
    let store =
        crate::grill::archive::ArchiveStore::from_url(&restore.from).map_err(archive_failure)?;
    for archive in &restore.archives {
        if stop.load(Ordering::Relaxed) {
            return Err("the restore was cancelled".to_string().into());
        }
        if !order.volumes.contains(&archive.volume) {
            return Err(ImportFailure::Refuse(format!(
                "the restore names volume {} the app doesn't have",
                archive.volume
            )));
        }
        let live = crate::grill::volume::managed_host_path(
            &volumes_dir,
            &order.replica.app.namespace,
            &order.replica.app.name,
            Path::new(&archive.volume),
        )
        .map_err(|error| error.to_string())?;
        let paths = crate::moves::volume::MovePaths::of(&live, order.id);
        let staging = {
            let paths = paths.clone();
            let volumes_dir = volumes_dir.clone();
            let volume = archive.volume.clone();
            let size = archive.size_bytes;
            let id = order.id;
            tokio::task::spawn_blocking(
                move || -> Result<Option<crate::grill::archive::Room>, ImportFailure> {
                    let done = crate::moves::volume::read_receipt(&paths.receipt)
                        .map_err(|error| error.to_string())?
                        .is_some_and(|receipt| receipt.move_id == id)
                        && paths.staged.is_dir();
                    if done {
                        return Ok(None);
                    }
                    // An earlier attempt's receipt-less staging is nothing:
                    // emptied, and filled again.
                    let backend = crate::grill::volume::VolumeManager::new(volumes_dir.clone())
                        .prepare_move_staging(&paths.staged, Path::new(&volume), size)
                        .map_err(|error| {
                            ImportFailure::Refuse(format!("staging {volume}: {error}"))
                        })?;
                    clear_staging_contents(&paths.staged).map_err(|error| error.to_string())?;
                    // Measured once the staging is made: a loop image is
                    // allocated in full, and holds the files itself.
                    Ok(Some(crate::grill::archive::Room {
                        free_bytes: free_bytes(&volumes_dir)?,
                        volume_size: size,
                        unpacks_here: backend != crate::grill::btrfs::VolumeBackend::LoopMount,
                    }))
                },
            )
            .await
            .map_err(|error| error.to_string())??
        };
        let Some(room) = staging else {
            continue;
        };
        let expect = crate::grill::archive::ArchiveVolume {
            namespace: order.replica.app.namespace.clone(),
            app: order.replica.app.name.clone(),
            volume_path: archive.volume.clone(),
        };
        let manifest = store
            .restore_into_staging(
                &archive.manifest,
                &seal,
                &paths.staged,
                &expect,
                room,
                counts.clone(),
            )
            .await
            .map_err(archive_failure)?;
        let receipt = crate::moves::volume::Receipt {
            move_id: order.id,
            epoch: order.epoch,
            manifest_digest: manifest.sha256.clone(),
            size_bytes: archive.size_bytes,
            owner: manifest.volume.owner,
        };
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            // Everything unpacked is on disk before the receipt vouches for it.
            sync_tree(&paths.staged)?;
            crate::moves::volume::write_receipt(&paths, &receipt).map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| error.to_string())??;
    }
    Ok(())
}

/// Remove everything inside a staging root, keeping the root (a subvolume
/// or a mountpoint). Blocking.
pub(crate) fn clear_staging_contents(staged: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(staged)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Sync every file and directory under `root`, children first. Blocking.
pub(crate) fn sync_tree(root: &Path) -> Result<(), String> {
    let mut dirs = vec![root.to_path_buf()];
    let mut order = Vec::new();
    while let Some(dir) = dirs.pop() {
        let entries =
            std::fs::read_dir(&dir).map_err(|e| format!("read {}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("read {}: {e}", dir.display()))?;
            let kind = entry
                .file_type()
                .map_err(|e| format!("read {}: {e}", entry.path().display()))?;
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file() {
                std::fs::File::open(entry.path())
                    .and_then(|file| file.sync_all())
                    .map_err(|e| format!("sync {}: {e}", entry.path().display()))?;
            }
        }
        order.push(dir);
    }
    for dir in order.iter().rev() {
        std::fs::File::open(dir)
            .and_then(|file| file.sync_all())
            .map_err(|e| format!("sync {}: {e}", dir.display()))?;
    }
    Ok(())
}

/// Fetch a move's manifests from its source and import every volume into
/// staging beside its live path, ending with a durable receipt each.
async fn import_volumes(
    client: reqwest::Client,
    token: Option<String>,
    base: String,
    volumes_dir: PathBuf,
    order: MoveOrder,
    progress: Arc<ImportProgress>,
    stop: Arc<AtomicBool>,
) -> Result<(), ImportFailure> {
    let get = move |url: String| {
        let mut request = client.get(url);
        if let Some(token) = &token {
            request = request.bearer_auth(token);
        }
        request
    };
    let manifests = fetch_manifests(&get, &base, order.id, &stop).await?;
    // A sized volume reserves its whole size here (a loop image is
    // allocated in full); an unsized one needs its files.
    for manifest in &manifests {
        files_fit(manifest).map_err(ImportFailure::Refuse)?;
    }
    let needed: u64 = manifests
        .iter()
        .map(|manifest| {
            let files: u64 = manifest
                .entries
                .iter()
                .map(|entry| match &entry.kind {
                    crate::moves::volume::EntryKind::File {
                        size,
                        link_of: None,
                        ..
                    } => *size,
                    _ => 0,
                })
                .sum();
            files.max(manifest.size_bytes.unwrap_or(0))
        })
        .sum();
    let available = {
        let volumes_dir = volumes_dir.clone();
        tokio::task::spawn_blocking(move || free_bytes(&volumes_dir))
            .await
            .map_err(|error| error.to_string())??
    };
    // Keep a tenth of what's needed spare, for the logs and Raft beside it.
    if available < needed.saturating_add(needed / 10) {
        return Err(format!(
            "the volumes need {needed} bytes and {} has {available} free",
            volumes_dir.display()
        )
        .into());
    }
    let handle = tokio::runtime::Handle::current();
    for manifest in manifests {
        if !order.volumes.contains(&manifest.volume) {
            return Err(ImportFailure::Refuse(format!(
                "the source sent volume {} the move doesn't carry",
                manifest.volume
            )));
        }
        let live = crate::grill::volume::managed_host_path(
            &volumes_dir,
            &order.replica.app.namespace,
            &order.replica.app.name,
            Path::new(&manifest.volume),
        )
        .map_err(|error| error.to_string())?;
        let paths = crate::moves::volume::MovePaths::of(&live, order.id);
        let chunk_url = format!("{base}/v1/moves/{}/volumes/chunk", order.id);
        let get = get.clone();
        let handle = handle.clone();
        let (id, epoch, volume) = (order.id, order.epoch, manifest.volume.clone());
        let progress = progress.clone();
        let stop = stop.clone();
        let staging_dir = volumes_dir.clone();
        tokio::task::spawn_blocking(move || {
            let fetch = |path: &str, offset: u64, len: u64| -> std::io::Result<Vec<u8>> {
                if stop.load(Ordering::Relaxed) {
                    return Err(std::io::Error::other("the move was cancelled"));
                }
                let request = get(chunk_url.clone()).query(&[
                    ("volume", volume.as_str()),
                    ("path", path),
                    ("offset", &offset.to_string()),
                    ("len", &len.to_string()),
                ]);
                handle.block_on(async {
                    let response =
                        tokio::time::timeout(std::time::Duration::from_secs(60), request.send())
                            .await
                            .map_err(|_| {
                                std::io::Error::other("the source didn't answer within 60 s")
                            })?
                            .and_then(reqwest::Response::error_for_status)
                            .map_err(std::io::Error::other)?;
                    let bytes = response.bytes().await.map_err(std::io::Error::other)?;
                    progress
                        .bytes
                        .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    Ok(bytes.to_vec())
                })
            };
            let cancelled = |step: crate::moves::volume::Step| {
                if step.made_an_entry() {
                    progress.entries.fetch_add(1, Ordering::Relaxed);
                }
                stop.load(Ordering::Relaxed)
            };
            // The staging root, made as this node would make the volume: a
            // plain directory, a Btrfs subvolume, or a mounted loop image
            // (#657 step 3).
            crate::grill::volume::VolumeManager::new(staging_dir)
                .prepare_move_staging(
                    &paths.staged,
                    Path::new(&manifest.volume),
                    manifest.size_bytes,
                )
                .map_err(|error| format!("staging {}: {error}", manifest.volume))?;
            crate::moves::volume::import(&manifest, id, epoch, &paths, fetch, cancelled)
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| error.to_string())??;
    }
    Ok(())
}

/// Ask a move's source for its manifests until it has them. The source
/// hashes the whole volume first, as a job of its own, and answers `202
/// Accepted` while that runs; how long it may take is the leader's to
/// judge, from the counts the source reports (#3138). A cancelled move
/// stops the asking.
async fn fetch_manifests(
    get: &impl Fn(String) -> reqwest::RequestBuilder,
    base: &str,
    id: crate::moves::MoveId,
    stop: &AtomicBool,
) -> Result<Vec<crate::moves::volume::VolumeManifest>, String> {
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err("the move was cancelled".to_string());
        }
        let asked = get(format!("{base}/v1/moves/{id}/volumes")).send();
        let response = tokio::time::timeout(MANIFEST_ANSWER_TIMEOUT, asked)
            .await
            .map_err(|_| "the source didn't answer for its manifests in time".to_string())?
            .and_then(reqwest::Response::error_for_status)
            .map_err(|error| format!("manifests from the source: {error}"))?;
        if response.status() == reqwest::StatusCode::ACCEPTED {
            tokio::time::sleep(MANIFEST_ASK_AGAIN).await;
            continue;
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_MANIFEST_BYTES)
        {
            return Err("the source's manifests are too large".to_string());
        }
        let bytes = tokio::time::timeout(MANIFEST_TIMEOUT, response.bytes())
            .await
            .map_err(|_| "the source didn't send its manifests in time".to_string())?
            .map_err(|error| format!("manifests from the source: {error}"))?;
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err("the source's manifests are too large".to_string());
        }
        return serde_json::from_slice(&bytes)
            .map_err(|error| format!("manifests from the source: {error}"));
    }
}

/// Make each of a move's imported volumes live on this node, after
/// activation. Done already is fine; a volume with no receipt is an error.
async fn switch_in(volumes_dir: &Path, order: &MoveOrder, owe: bool) -> Result<(), String> {
    let volumes_dir = volumes_dir.to_path_buf();
    let order = order.clone();
    tokio::task::spawn_blocking(move || {
        if owe {
            owe_copies(&volumes_dir, &order)?;
        }
        for volume in &order.volumes {
            let live = crate::grill::volume::managed_host_path(
                &volumes_dir,
                &order.replica.app.namespace,
                &order.replica.app.name,
                Path::new(volume),
            )
            .map_err(|error| error.to_string())?;
            if !switch_volume(&live, order.id)? {
                return Err(format!("no imported copy of {volume} for {}", order.id));
            }
        }
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Whether a later move, not cancelled, brought `outgoing`'s replica back
/// to this node: then the move away is superseded here.
fn came_back(outgoing: &MoveOrder, incoming: &[MoveOrder]) -> bool {
    incoming.iter().any(|order| {
        order.replica == outgoing.replica
            && order.id > outgoing.id
            && order.phase != MovePhase::Cancelled
    })
}

/// Each of `order`'s volumes with its size limit, from the app's spec in
/// this pass's assignment; `None` when this pass doesn't carry the app's
/// spec. A copy made live without it would be recorded with no size, and
/// every deploy of the app would then refuse it ("volume /data already
/// exists with size none"), so the caller waits for a pass that does.
fn volume_sizes(
    assignments: &NodeAssignments,
    order: &MoveOrder,
) -> Option<Vec<(String, Option<u64>)>> {
    let spec = &assignments
        .apps
        .iter()
        .find(|app| {
            app.name == order.replica.app.name && app.namespace == order.replica.app.namespace
        })?
        .spec;
    Some(
        order
            .volumes
            .iter()
            .map(|volume| {
                let size = spec
                    .volumes
                    .iter()
                    .find(|declared| {
                        crate::bun::volume_retirement::mount_path_name(&declared.path) == *volume
                    })
                    .and_then(|declared| declared.size.as_deref())
                    .and_then(|size| crate::grill::volume::parse_volume_size(size).ok());
                (volume.clone(), size)
            })
            .collect(),
    )
}

/// Make the standby's cut a failover started from the live volumes here,
/// after the failover (#2114). Done already is fine.
async fn activate_failover(
    volumes_dir: &Path,
    order: &MoveOrder,
    sizes: Vec<(String, Option<u64>)>,
    owe: bool,
) -> Result<(), String> {
    let Some(cut) = order.failover_cut.clone() else {
        return Ok(());
    };
    let volumes_dir = volumes_dir.to_path_buf();
    let order = order.clone();
    let activated = tokio::task::spawn_blocking(move || {
        if owe {
            owe_copies(&volumes_dir, &order)?;
        }
        crate::standby::activate::activate(
            &volumes_dir,
            &order.replica.app.namespace,
            &order.replica.app.name,
            &sizes,
            &cut,
            &order
                .peer
                .as_ref()
                .map(|peer| peer.0.clone())
                .unwrap_or_default(),
            order.id,
            order.epoch + 1,
        )
        .map(|name| (name, cut.name, order))
    })
    .await
    .map_err(|error| error.to_string())??;
    let (name, named, order) = activated;
    if name != named {
        crate::diag!(
            "moves: {} failed over onto cut {name}, newer than the {named} the council \
             recorded: it loses less than its record says",
            order.replica
        );
    }
    Ok(())
}

/// Make move `id`'s imported copy of the volume at `live` the live one and
/// record it; `false` when there's no imported copy. Runs again after a
/// crash at any point. Blocking.
pub(crate) fn switch_volume(live: &Path, id: crate::moves::MoveId) -> Result<bool, String> {
    let paths = crate::moves::volume::MovePaths::of(live, id);
    let receipt =
        crate::moves::volume::read_receipt(&paths.receipt).map_err(|error| error.to_string())?;
    if let Some(receipt) = receipt.as_ref().filter(|receipt| receipt.move_id == id) {
        check_owed_copy(live, receipt)?;
    }
    let size_bytes = receipt.as_ref().and_then(|receipt| receipt.size_bytes);
    let owner = receipt.and_then(|receipt| receipt.owner);
    if paths.staged.is_dir() {
        // A mountpoint can't be renamed: neither a loop staging nor an old
        // loop-mounted copy at the live path, which the switch moves aside
        // (#657 step 3 review, T3). Only while the switch is still to do:
        // after it, the live path is the moved copy a replica may use.
        crate::grill::volume::release_move_staging(&paths.staged)
            .map_err(|error| error.to_string())?;
        crate::grill::volume::release_move_staging(live).map_err(|error| error.to_string())?;
    }
    if !crate::moves::volume::switch(&paths, id).map_err(|error| error.to_string())? {
        return Ok(false);
    }
    // So the next deploy takes it as provisioned, as the backend this node
    // made it with, not as a new volume to make over it (#657 step 2
    // review, S2-1; step 3).
    crate::grill::volume::record_moved_volume_owned(live, size_bytes, owner)
        .map_err(|error| error.to_string())?;
    // The copy is live: nothing is owed any more (#3320).
    crate::grill::volume::settle_moved_copy(live).map_err(|error| error.to_string())?;
    Ok(true)
}

/// Refuse to switch in a copy that isn't the one this node recorded as
/// owed (review of #3322, C): another move's, or the same move's at another
/// epoch. A cold move's receipt carries the move's epoch, a failover's the
/// epoch it hands the replica on at, one more. Nothing owed is fine.
fn check_owed_copy(live: &Path, receipt: &crate::moves::volume::Receipt) -> Result<(), String> {
    let owed = crate::grill::volume::owed_copy_record(live).map_err(|error| {
        format!(
            "the record of the copy owed for {} can't be read: {error}",
            live.display()
        )
    })?;
    let Some((owed_id, owed_epoch)) = owed else {
        return Ok(());
    };
    let failover = receipt
        .manifest_digest
        .starts_with(&crate::standby::activate::receipt_source(""));
    let expected = if failover { owed_epoch + 1 } else { owed_epoch };
    if owed_id != receipt.move_id || receipt.epoch != expected {
        return Err(format!(
            "the copy staged for {} is {}'s at epoch {}, but this node was handed {}'s at \
             epoch {owed_epoch}; it isn't switched in",
            live.display(),
            receipt.move_id,
            receipt.epoch,
            owed_id
        ));
    }
    Ok(())
}

/// Record, beside each of `order`'s volumes that isn't live here yet, that
/// this node owes the move's copy of it (#3320). From here on the volume
/// layer never makes that volume empty, even once no poll lists the order.
/// The record names the move and its epoch. A volume already live (switched
/// in on an earlier pass) owes nothing.
/// Blocking.
fn owe_copies(volumes_dir: &Path, order: &MoveOrder) -> Result<(), String> {
    for volume in &order.volumes {
        let live = crate::grill::volume::managed_host_path(
            volumes_dir,
            &order.replica.app.namespace,
            &order.replica.app.name,
            Path::new(volume),
        )
        .map_err(|error| error.to_string())?;
        if !live.exists() {
            crate::grill::volume::owe_moved_copy(&live, order.id, order.epoch)
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

/// Remove what a cancelled move staged here: its staged copies and their
/// receipts. The source still owns the replica's data.
async fn clear_staging(volumes_dir: &Path, order: &MoveOrder) -> Result<(), String> {
    let volumes_dir = volumes_dir.to_path_buf();
    let order = order.clone();
    tokio::task::spawn_blocking(move || {
        for volume in &order.volumes {
            let live = crate::grill::volume::managed_host_path(
                &volumes_dir,
                &order.replica.app.namespace,
                &order.replica.app.name,
                Path::new(volume),
            )
            .map_err(|error| error.to_string())?;
            let paths = crate::moves::volume::MovePaths::of(&live, order.id);
            crate::grill::volume::discard_move_staging(&paths.staged)
                .map_err(|error| error.to_string())?;
            match std::fs::remove_file(&paths.receipt) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.to_string());
                }
                _ => {}
            }
        }
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Rename the source's copy of each of a move's volumes to its labelled
/// tombstone, once the move has activated.
async fn tombstone_source(volumes_dir: &Path, order: &MoveOrder) -> Result<(), String> {
    let volumes_dir = volumes_dir.to_path_buf();
    let order = order.clone();
    tokio::task::spawn_blocking(move || {
        for volume in &order.volumes {
            let live = crate::grill::volume::managed_host_path(
                &volumes_dir,
                &order.replica.app.namespace,
                &order.replica.app.name,
                Path::new(volume),
            )
            .map_err(|error| error.to_string())?;
            // A mounted loop volume can't be renamed; the replica has
            // stopped here, so nothing uses it.
            crate::grill::volume::release_moved_source(&live).map_err(|error| error.to_string())?;
            if let Some(tomb) = crate::moves::volume::tombstone(&live, order.id, order.epoch)
                .map_err(|error| error.to_string())?
                && !tomb.exists()
            {
                return Err(format!("{} vanished", tomb.display()));
            }
            // Handed on: whatever copy this node still recorded as owed for
            // the volume, it doesn't any more (review of #3322, A).
            crate::grill::volume::settle_moved_copy(&live).map_err(|error| error.to_string())?;
        }
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Whether a tombstone, or the record of one half removed, is still on
/// disk.
fn tombstone_on_disk(volumes_dir: &Path, tombstone: &crate::moves::tombstones::Tombstone) -> bool {
    let Ok(path) = crate::grill::volume::managed_host_path(
        volumes_dir,
        &tombstone.replica.app.namespace,
        &tombstone.replica.app.name,
        Path::new(&tombstone.mount_path()),
    ) else {
        return false;
    };
    let mut record = path.clone().into_os_string();
    record.push(".volume.json");
    path.exists() || Path::new(&record).exists()
}

/// Why this node, as a source, can't serve a move's volumes, if it can't.
async fn source_refusal(
    volumes_dir: &Path,
    order: &MoveOrder,
    https: bool,
    policy: crate::moves::serving::VolumeTransferPolicy,
) -> Option<String> {
    use crate::moves::serving::VolumeTransferPolicy;
    if !https && !VolumeTransferPolicy::serves_unidentified(Some(&policy), https) {
        return Some(
            "this cluster has no node certificates to check the target with, and \
             `[security] allow_insecure_volume_transfer` isn't set on this node"
                .to_string(),
        );
    }
    let volumes_dir = volumes_dir.to_path_buf();
    let order = order.clone();
    tokio::task::spawn_blocking(move || {
        for volume in &order.volumes {
            let live = match crate::grill::volume::managed_host_path(
                &volumes_dir,
                &order.replica.app.namespace,
                &order.replica.app.name,
                Path::new(volume),
            ) {
                Ok(live) => live,
                Err(error) => return Some(format!("volume {volume}: {error}")),
            };
            if !live.exists() {
                // Nothing to carry yet: the replica never wrote here.
                continue;
            }
            // One I/O error mustn't cancel a healthy move: look again once
            // before refusing (#657 step 2 review round 3).
            let recorded = once_more_on_error(|| crate::grill::volume::recorded_backend(&live));
            match recorded {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Some(format!(
                        "volume {volume} has no provisioning record, so this node can't tell \
                         what made it"
                    ));
                }
                Err(error) => return Some(format!("volume {volume}: {error}")),
            }
        }
        None
    })
    .await
    .unwrap_or_else(|error| Some(format!("checking the volumes failed: {error}")))
}

/// Run `read`, and once more after a short pause if it fails: a check
/// that cancels a move mustn't do so on one passing I/O error. Blocking.
pub(crate) fn once_more_on_error<T, E>(mut read: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    read().or_else(|_| {
        std::thread::sleep(std::time::Duration::from_millis(200));
        read()
    })
}

/// Why this node, as a target, can't import a move's volumes, if it can't.
async fn target_refusal(volumes_dir: &Path, sized: bool) -> Option<String> {
    let volumes_dir = volumes_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        unenforceable_size(
            sized,
            crate::grill::btrfs::is_btrfs(&volumes_dir),
            cfg!(target_os = "linux") && nix::unistd::geteuid().is_root(),
        )
    })
    .await
    .unwrap_or_else(|error| Some(format!("checking the volumes directory failed: {error}")))
}

/// The bytes free on the filesystem of `volumes_dir`, which a node that
/// has never held a volume hasn't made yet: it's made here, as the import
/// would (#657 step 4: a fresh target's import otherwise never started).
/// Blocking.
pub(crate) fn free_bytes(volumes_dir: &Path) -> Result<u64, String> {
    std::fs::create_dir_all(volumes_dir)
        .map_err(|error| format!("create {}: {error}", volumes_dir.display()))?;
    // The statvfs field types differ between platforms, so the casts are
    // needed on some and not on others.
    #[allow(clippy::unnecessary_cast)]
    nix::sys::statvfs::statvfs(volumes_dir)
        .map(|stats| (stats.blocks_available() as u64).saturating_mul(stats.fragment_size() as u64))
        .map_err(|error| format!("free space on {}: {error}", volumes_dir.display()))
}

/// Whether a volume's files can fit the size it moves with: a compressed or
/// reflinked Btrfs volume can hold more bytes than its quota, and then no
/// target could take it (#657 step 3 review, T5).
fn files_fit(manifest: &crate::moves::volume::VolumeManifest) -> Result<(), String> {
    let Some(size) = manifest.size_bytes else {
        return Ok(());
    };
    let files: u64 = manifest
        .entries
        .iter()
        .map(|entry| match &entry.kind {
            crate::moves::volume::EntryKind::File {
                allocated,
                link_of: None,
                ..
            } => *allocated,
            _ => 0,
        })
        .sum();
    if files > size {
        return Err(format!(
            "volume {} holds {files} bytes of files on disk, more than its size of {size} bytes",
            manifest.volume
        ));
    }
    Ok(())
}

/// Why a target can't take a move with a sized volume, if it can't: the
/// backend a fresh sized volume would get here is a plain directory, which
/// has no limit (#657 step 3; a deploy is refused the same way).
fn unenforceable_size(sized: bool, on_btrfs: bool, linux_root: bool) -> Option<String> {
    let backend = crate::grill::btrfs::select_backend(on_btrfs, linux_root, sized);
    (sized && backend == crate::grill::btrfs::VolumeBackend::Plain).then(|| {
        "a volume of this move has a size, and this node can't enforce one (it needs root for a \
         loop-ext4 volume or a Btrfs quota)"
            .to_string()
    })
}

/// Leave one replica out of the assignment.
fn strip_replica(assignments: &mut NodeAssignments, replica: &Replica) {
    for app in &mut assignments.apps {
        if app.name == replica.app.name && app.namespace == replica.app.namespace {
            app.ordinals.retain(|ordinal| *ordinal != replica.ordinal);
        }
    }
    assignments.apps.retain(|app| !app.ordinals.is_empty());
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// Remove from each app's ordinals every replica the fence doesn't let this
/// node run at its granted epoch, and drop apps left with none.
pub fn strip_fenced(assignments: &mut NodeAssignments, fence: &MoveFence) {
    if fence.is_empty() {
        return;
    }
    let grants = assignments.epochs.clone();
    for app in &mut assignments.apps {
        let id = crate::meat::types::AppId::new(&app.name, &app.namespace);
        app.ordinals.retain(|ordinal| {
            let replica = Replica {
                app: id.clone(),
                ordinal: *ordinal,
            };
            let allowed = node::may_run(&grants, fence, &replica);
            if !allowed {
                crate::diag!("moves: {replica} is fenced on this node; not running it");
            }
            allowed
        });
    }
    assignments.apps.retain(|app| !app.ordinals.is_empty());
}

/// The replicas the runtime has an instance of that may still run: every
/// instance but one the runtime says has stopped (#657 review, H1). A
/// stopping instance, a failed one whose exit isn't confirmed and one the
/// runtime can't account for all count, so a source never reports `Fenced`
/// while any copy of its replica might still be alive. An instance of the
/// app whose id doesn't name an ordinal counts against every replica of
/// the app this node is giving up.
fn observed(statuses: &[InstanceStatus], moves: &NodeMoves) -> Vec<Observed> {
    let mut seen = Vec::new();
    for status in statuses {
        if !node::may_still_run(
            &status.state,
            status.exit_code.is_some(),
            status.runtime_unknown,
        ) {
            continue;
        }
        let app = crate::meat::types::AppId::new(&status.app_name, &status.namespace);
        let healthy = status.state == "ready";
        match InstanceIdentity::parse(&status.id).filter(|identity| {
            identity.app == status.app_name && identity.namespace == status.namespace
        }) {
            Some(identity) => seen.push(Observed {
                replica: Replica {
                    app,
                    ordinal: identity.ordinal,
                },
                healthy,
            }),
            None => seen.extend(
                moves
                    .outgoing
                    .iter()
                    .filter(|order| order.replica.app == app)
                    .map(|order| Observed {
                        replica: order.replica.clone(),
                        healthy: false,
                    }),
            ),
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restore_seal() -> Arc<crate::grill::archive::ArchiveSeal> {
        Arc::new(crate::grill::archive::ArchiveSeal::new(
            [7; 32],
            "sha256:restore-test".into(),
        ))
    }

    /// Export one snapshot of `default/db`'s `/data` holding `files`, as
    /// node `a` would, into the `file://` store at `store`; its manifest key.
    async fn exported(store: &Path, files: &[(&str, &[u8])]) -> String {
        exported_to(&format!("file://{}", store.display()), files).await
    }

    /// [`exported`], to any store URL.
    async fn exported_to(url: &str, files: &[(&str, &[u8])]) -> String {
        let source = tempfile::tempdir().unwrap();
        let meta = crate::grill::snapshot::SnapshotMeta {
            schema: crate::grill::snapshot::SNAPSHOT_META_SCHEMA,
            namespace: "default".into(),
            app: "db".into(),
            volume_path: "/data".into(),
            name: "1000".into(),
            created_at: std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000),
            size_bytes: 0,
            exports: Vec::new(),
        };
        let snapshots = crate::grill::snapshot::SnapshotManager::new(source.path());
        let dir = snapshots.snapshot_path(&meta);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in files {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
        snapshots.write_meta(&dir, &meta).unwrap();
        let uploader = crate::bun::snapshot_worker::SnapshotUploader::from_url(
            url,
            "a",
            std::time::Duration::from_secs(60),
            restore_seal(),
        )
        .unwrap();
        let report = crate::bun::snapshot_worker::snapshot_tick(
            source.path(),
            7,
            Some(&uploader),
            std::time::SystemTime::UNIX_EPOCH,
            &crate::bun::snapshot_scope::SettledScope::Everything,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await;
        assert_eq!(report.uploaded, 1, "{:?}", report.errors);
        snapshots.list("default", "db").unwrap()[0].exports[0]
            .manifest
            .clone()
    }

    fn restore_order(store: &Path, manifest: &str) -> MoveOrder {
        restore_order_from(&format!("file://{}", store.display()), manifest)
    }

    fn restore_order_from(from: &str, manifest: &str) -> MoveOrder {
        MoveOrder {
            id: crate::moves::MoveId(3),
            replica: Replica {
                app: crate::meat::types::AppId::new("db", "default"),
                ordinal: 0,
            },
            epoch: 1,
            phase: MovePhase::SourceFenced,
            volumes: vec!["/data".into()],
            peer: Some(NodeId("a".into())),
            sized: false,
            failover_cut: None,
            restore: Some(crate::moves::RestoreSource {
                from: from.to_string(),
                archives: vec![crate::moves::RestoreArchive {
                    volume: "/data".into(),
                    manifest: manifest.to_string(),
                    size_bytes: None,
                }],
                failure: None,
                home_off: None,
                app_stopped: false,
                writer_lease_until_unix_ms: None,
            }),
        }
    }

    async fn run_restore(
        volumes: &Path,
        order: &MoveOrder,
        seal: Arc<crate::grill::archive::ArchiveSeal>,
    ) -> Result<(), ImportFailure> {
        restore_volumes(
            volumes.to_path_buf(),
            order.clone(),
            seal,
            crate::grill::archive::RestoreCounts::default(),
            Arc::new(AtomicBool::new(false)),
        )
        .await
    }

    /// #2115: a restore's target unpacks the archive into the move's
    /// staging and writes its receipt; nothing touches the live path until
    /// activation switches the copy in, which keeps the old copy aside and
    /// records the archive's owner. Unpacking again after a crash before
    /// the receipt starts from an empty staging.
    #[tokio::test]
    async fn a_restore_stages_the_archive_and_switches_it_in_at_activation() {
        let store = tempfile::tempdir().unwrap();
        let manifest = exported(store.path(), &[("rows", b"from the archive")]).await;
        let volumes = tempfile::tempdir().unwrap();
        let live = crate::grill::volume::managed_host_path(
            volumes.path(),
            "default",
            "db",
            Path::new("/data"),
        )
        .unwrap();
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("rows"), b"old").unwrap();
        let order = restore_order(store.path(), &manifest);
        let paths = crate::moves::volume::MovePaths::of(&live, order.id);
        // A crash mid-unpack left a half-filled staging and no receipt.
        std::fs::create_dir_all(&paths.staged).unwrap();
        std::fs::write(paths.staged.join("half"), b"torn").unwrap();

        run_restore(volumes.path(), &order, restore_seal())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(live.join("rows")).unwrap(),
            b"old",
            "live untouched"
        );
        assert!(
            !paths.staged.join("half").exists(),
            "the torn attempt is gone"
        );
        assert_eq!(
            std::fs::read(paths.staged.join("rows")).unwrap(),
            b"from the archive"
        );
        let receipt = crate::moves::volume::read_receipt(&paths.receipt)
            .unwrap()
            .unwrap();
        assert_eq!(receipt.move_id, order.id);

        // Done already: a second run doesn't unpack again.
        std::fs::write(paths.staged.join("marker"), b"kept").unwrap();
        run_restore(volumes.path(), &order, restore_seal())
            .await
            .unwrap();
        assert!(paths.staged.join("marker").exists());

        assert!(switch_volume(&live, order.id).unwrap());
        assert_eq!(
            std::fs::read(live.join("rows")).unwrap(),
            b"from the archive"
        );
        assert_eq!(std::fs::read(paths.displaced.join("rows")).unwrap(), b"old");
        // The old copy set aside is a volume of its own, which `relish
        // volumes` lists and `relish volumes delete` removes: nothing
        // removes it unasked (#3265 review).
        crate::grill::volume::record_moved_volume(&paths.displaced, None).unwrap();
        let listed = crate::grill::volume::VolumeManager::new(volumes.path().to_path_buf())
            .provisioned_volumes("default", "db");
        assert!(
            listed.contains(&"/data.move-displaced-m3".to_string()),
            "{listed:?}"
        );
    }

    /// #3265 review: a target never opens a restore source with
    /// credentials or a query in it, whatever the council stored.
    #[tokio::test]
    async fn a_restore_target_refuses_a_source_with_credentials() {
        let volumes = tempfile::tempdir().unwrap();
        let order = restore_order_from("s3://key:secret@bucket/prefix", "m.json");
        match run_restore(volumes.path(), &order, restore_seal()).await {
            Err(ImportFailure::Archive { code, .. }) => assert_eq!(code, "invalid_source"),
            other => panic!("expected invalid_source: {other:?}"),
        }
    }

    /// As root on Linux with Btrfs tools (#2115, the 0.4.2 plan's group 2
    /// done-when): one archive restores onto a Btrfs volumes directory as a
    /// subvolume with the app's quota, onto an ext4 one as a loop image of
    /// the app's size, and onto a plain directory when the volume is
    /// unsized; each switches in, is recorded as that backend with the
    /// archive's owner, and the next deploy takes it as provisioned with its
    /// data.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    async fn btrfs_a_restore_lands_on_btrfs_loop_and_plain_volumes() {
        use crate::grill::btrfs::VolumeBackend;
        assert!(nix::unistd::geteuid().is_root(), "needs root");
        assert!(
            std::env::var("RELIABURGER_BTRFS_TESTS").is_ok(),
            "set RELIABURGER_BTRFS_TESTS=1 after provisioning Btrfs tools and root access"
        );
        let run = |program: &str, args: &[&str]| {
            let status = std::process::Command::new(program)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "{program} {args:?} failed");
        };
        let store = tempfile::tempdir().unwrap();
        let manifest = exported(store.path(), &[("rows", b"from the archive")]).await;
        let scratch = tempfile::tempdir().unwrap();
        let image = scratch.path().join("btrfs.img");
        let btrfs = scratch.path().join("btrfs");
        std::fs::create_dir_all(&btrfs).unwrap();
        run("truncate", &["-s", "1G", image.to_str().unwrap()]);
        run("mkfs.btrfs", &["-q", image.to_str().unwrap()]);
        run(
            "mount",
            &[
                "-o",
                "loop",
                image.to_str().unwrap(),
                btrfs.to_str().unwrap(),
            ],
        );
        let other = tempfile::tempdir().unwrap();
        let plain = tempfile::tempdir().unwrap();
        let mut outcome = Vec::new();
        for (volumes, size, size_label, expected) in [
            (
                btrfs.clone(),
                Some(64 << 20),
                Some("64Mi"),
                VolumeBackend::BtrfsSubvolume,
            ),
            (
                other.path().to_path_buf(),
                Some(16 << 20),
                Some("16Mi"),
                VolumeBackend::LoopMount,
            ),
            (plain.path().to_path_buf(), None, None, VolumeBackend::Plain),
        ] {
            let mut order = restore_order(store.path(), &manifest);
            if let Some(restore) = order.restore.as_mut() {
                restore.archives[0].size_bytes = size;
            }
            order.sized = size.is_some();
            // A cancelled restore's staging goes, whatever made it: the
            // loop image unmounted and removed, the subvolume deleted
            // (#3265 review).
            let cancelled = MoveOrder {
                id: crate::moves::MoveId(9),
                phase: MovePhase::Cancelled,
                ..order.clone()
            };
            let cancelled_ok = run_restore(&volumes, &cancelled, restore_seal())
                .await
                .map_err(|failure| format!("{failure:?}"))
                .and(clear_staging(&volumes, &cancelled).await)
                .and_then(|()| {
                    let live = crate::grill::volume::managed_host_path(
                        &volumes,
                        "default",
                        "db",
                        Path::new("/data"),
                    )
                    .map_err(|e| e.to_string())?;
                    let staged = crate::moves::volume::MovePaths::of(&live, cancelled.id);
                    let leftovers = [
                        staged.staged.exists(),
                        staged.receipt.exists(),
                        crate::moves::volume::image_path(&staged.staged).exists(),
                    ];
                    if leftovers.iter().any(|left| *left) {
                        return Err(format!("the cancelled staging left {leftovers:?}"));
                    }
                    Ok(())
                });
            let restored = cancelled_ok
                .map_err(ImportFailure::Retry)
                .and(run_restore(&volumes, &order, restore_seal()).await);
            let live = crate::grill::volume::managed_host_path(
                &volumes,
                "default",
                "db",
                Path::new("/data"),
            )
            .unwrap();
            let checked = restored
                .map_err(|failure| format!("{failure:?}"))
                .and_then(|()| switch_volume(&live, order.id))
                .and_then(|switched| {
                    let recorded =
                        crate::grill::volume::recorded_volume(&live).map_err(|e| e.to_string())?;
                    let path = crate::grill::volume::VolumeManager::new(volumes.clone())
                        .create_managed_volume("default", "db", Path::new("/data"), size_label)
                        .map_err(|e| e.to_string())?;
                    let data = std::fs::read(path.join("rows")).map_err(|e| e.to_string())?;
                    Ok((switched, recorded, data))
                });
            let _ = crate::grill::volume::release_moved_source(&live);
            outcome.push((expected, size, checked));
        }
        let _ = std::process::Command::new("umount").arg(&btrfs).status();
        for (expected, size, checked) in outcome {
            let (switched, recorded, data) =
                checked.unwrap_or_else(|e| panic!("{expected:?}: {e}"));
            assert!(switched, "{expected:?}");
            assert_eq!(
                recorded.map(|(backend, size, _)| (backend, size)),
                Some((expected, size)),
                "{expected:?}"
            );
            assert_eq!(data, b"from the archive", "{expected:?}");
        }
    }

    /// #2115: a restore end to end through S3: the snapshot schedule's
    /// export to a bucket, and a target that downloads, checks and unpacks
    /// it into staging, switched in. The bucket is a throwaway local
    /// SeaweedFS one unless `RELIABURGER_TEST_S3_URL` names a real one.
    #[tokio::test]
    #[ignore = "needs an S3 server, which make test-s3 starts (or a real bucket in RELIABURGER_TEST_S3_URL); run with make test-s3"]
    async fn a_restore_round_trips_through_real_s3() {
        let Ok(base) = std::env::var("RELIABURGER_TEST_S3_URL") else {
            panic!("run this suite with make test-s3, which sets RELIABURGER_TEST_S3_URL");
        };
        let run = format!(
            "{}/restore-{:032x}",
            base.trim_end_matches('/'),
            rand::random::<u128>()
        );
        let content: Vec<u8> = (0..6 * 1024 * 1024u32)
            .map(|i| (i * 7 % 251) as u8)
            .collect();
        let manifest = exported_to(&run, &[("rows", &content)]).await;
        let volumes = tempfile::tempdir().unwrap();
        let order = restore_order_from(&run, &manifest);
        run_restore(volumes.path(), &order, restore_seal())
            .await
            .unwrap();
        let live = crate::grill::volume::managed_host_path(
            volumes.path(),
            "default",
            "db",
            Path::new("/data"),
        )
        .unwrap();
        assert!(switch_volume(&live, order.id).unwrap());
        assert_eq!(std::fs::read(live.join("rows")).unwrap(), content);
    }

    /// #2115: an archive the target can't open ends the restore with the
    /// reader's code, leaving no staged copy that could be switched in; a
    /// store that doesn't answer is tried again.
    #[tokio::test]
    async fn a_restore_that_cant_open_its_archive_fails_by_the_readers_code() {
        let store = tempfile::tempdir().unwrap();
        let manifest = exported(store.path(), &[("rows", b"x")]).await;
        let volumes = tempfile::tempdir().unwrap();
        let order = restore_order(store.path(), &manifest);
        let other_key = Arc::new(crate::grill::archive::ArchiveSeal::new(
            [8; 32],
            "sha256:restore-test".into(),
        ));
        match run_restore(volumes.path(), &order, other_key).await {
            Err(ImportFailure::Archive { code, .. }) => assert_eq!(code, "wrong_key"),
            other => panic!("expected wrong_key: {other:?}"),
        }
        let other_cluster = Arc::new(crate::grill::archive::ArchiveSeal::new(
            [7; 32],
            "sha256:elsewhere".into(),
        ));
        match run_restore(volumes.path(), &order, other_cluster).await {
            Err(ImportFailure::Archive { code, .. }) => assert_eq!(code, "other_cluster"),
            other => panic!("expected other_cluster: {other:?}"),
        }
        let live = crate::grill::volume::managed_host_path(
            volumes.path(),
            "default",
            "db",
            Path::new("/data"),
        )
        .unwrap();
        let paths = crate::moves::volume::MovePaths::of(&live, order.id);
        assert!(
            crate::moves::volume::read_receipt(&paths.receipt)
                .unwrap()
                .is_none()
        );
        assert!(
            !switch_volume(&live, order.id).unwrap(),
            "nothing to switch in"
        );

        let missing = restore_order(store.path(), "default/db/a/data/manifests/nope.json");
        match run_restore(volumes.path(), &missing, restore_seal()).await {
            Err(ImportFailure::Archive { code, .. }) => assert_eq!(code, "manifest_missing"),
            other => panic!("expected manifest_missing: {other:?}"),
        }
    }

    /// #657 step 3 review, T5: a sized volume whose files can't fit its size
    /// on the target (a compressed or reflinked Btrfs volume holds more than
    /// its quota) is refused at once, not after an import fills the disk.
    #[test]
    fn a_volume_whose_files_cant_fit_its_size_is_refused_at_once() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("a"), vec![1u8; 4096]).unwrap();
        std::fs::write(source.path().join("b"), vec![2u8; 4096]).unwrap();
        let manifest = |size| {
            crate::moves::volume::build_manifest(source.path(), MoveId(4), 1, "/data")
                .unwrap()
                .shaped(size, None, false)
        };
        assert!(files_fit(&manifest(None)).is_ok(), "unsized");
        assert!(files_fit(&manifest(Some(8192))).is_ok());
        let error = files_fit(&manifest(Some(8191))).unwrap_err();
        assert!(error.contains("8192") && error.contains("8191"), "{error}");
    }

    /// Review re-check: what a file takes on disk is its allocated blocks,
    /// not its length. A sparse file the import writes with its holes fits
    /// a size far below its length.
    #[test]
    fn a_sparse_file_counts_its_allocated_blocks_not_its_length() {
        let source = tempfile::tempdir().unwrap();
        let sparse = std::fs::File::create(source.path().join("sparse")).unwrap();
        sparse.set_len(1 << 30).unwrap();
        let manifest = crate::moves::volume::build_manifest(source.path(), MoveId(4), 1, "/data")
            .unwrap()
            .shaped(Some(64 << 20), None, false);
        assert!(files_fit(&manifest).is_ok(), "{manifest:?}");
    }

    /// #657 step 3: a target takes a sized volume only where a fresh one of
    /// that size could be enforced: as root, on a loop image or under a
    /// Btrfs quota.
    #[test]
    fn a_target_refuses_a_size_it_cant_enforce_before_anything_stops() {
        assert!(unenforceable_size(false, false, false).is_none());
        assert!(
            unenforceable_size(true, false, true).is_none(),
            "a loop image"
        );
        assert!(
            unenforceable_size(true, true, true).is_none(),
            "a Btrfs quota"
        );
        assert!(unenforceable_size(true, false, false).is_some(), "no root");
        assert!(
            unenforceable_size(true, true, false).is_some(),
            "Btrfs without root"
        );
    }

    /// #657 step 4: a target that has never held a volume has no volumes
    /// directory yet; its free space is read after making it, so its first
    /// import starts (the cluster tests found it stuck on ENOENT).
    #[test]
    fn the_free_space_of_a_volumes_directory_not_made_yet_is_readable() {
        let dir = tempfile::tempdir().unwrap();
        let volumes = dir.path().join("node/volumes");
        assert!(free_bytes(&volumes).unwrap() > 0);
        assert!(volumes.is_dir());
    }

    #[test]
    fn a_check_reads_once_more_before_it_gives_up() {
        let mut calls = 0;
        let read = once_more_on_error(|| {
            calls += 1;
            if calls == 1 {
                Err("passing")
            } else {
                Ok(calls)
            }
        });
        assert_eq!(read, Ok(2));
        let mut calls = 0;
        let lasting: Result<(), _> = once_more_on_error(|| {
            calls += 1;
            Err("lasting")
        });
        assert_eq!((lasting, calls), (Err("lasting"), 2));
    }
    use crate::cluster::orchestrate::NodeAssignment;
    use crate::meat::types::AppId;
    use crate::moves::node::{MoveOrder, NodeMoves, ReplicaGrant};
    use crate::moves::{MoveId, MovePhase};

    /// A tombstone of move `id` on disk under `volumes_dir`, with the
    /// record a move's rename carries; `kept_ms` since its move completed,
    /// or never completed.
    fn tombstone_aged(
        volumes_dir: &Path,
        id: u64,
        completed: bool,
        kept_ms: u64,
    ) -> crate::moves::tombstones::Tombstone {
        let manager = crate::grill::volume::VolumeManager::new(volumes_dir.to_path_buf());
        let live = manager
            .create_managed_volume("default", "web", Path::new("/data"), None)
            .unwrap();
        std::fs::write(live.join("ledger"), b"old\n").unwrap();
        crate::moves::volume::tombstone(&live, MoveId(id), 2)
            .unwrap()
            .unwrap();
        let mut tombstone =
            crate::moves::tombstones::Tombstone::set_aside(web(0), MoveId(id), 2, "/data".into());
        tombstone.completed = completed;
        tombstone.retained_ms = kept_ms;
        tombstone
    }

    /// An agent that answers `VolumeRemove` as the real one does, through
    /// `retire_managed_volume`, and counts the removals it was asked for.
    fn remover(
        volumes_dir: PathBuf,
    ) -> (
        tokio::sync::mpsc::Sender<crate::bun::agent::AgentCommand>,
        Arc<std::sync::atomic::AtomicU64>,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let asked = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted = asked.clone();
        tokio::spawn(async move {
            while let Some(command) = rx.recv().await {
                if let crate::bun::agent::AgentCommand::VolumeRemove {
                    namespace,
                    app_name,
                    path,
                    response,
                    ..
                } = command
                {
                    counted.fetch_add(1, Ordering::Relaxed);
                    let manager = crate::grill::volume::VolumeManager::new(volumes_dir.clone());
                    let _ = response.send(
                        manager
                            .retire_managed_volume(&namespace, &app_name, &path)
                            .map_err(Into::into),
                    );
                }
            }
        });
        (tx, asked)
    }

    fn order(id: u64, phase: MovePhase) -> MoveOrder {
        MoveOrder {
            id: MoveId(id),
            replica: web(0),
            epoch: 2,
            phase,
            volumes: vec!["/data".into()],
            peer: Some(crate::meat::NodeId("b".into())),
            sized: false,
            failover_cut: None,
            restore: None,
        }
    }

    /// A source's agent API over required mTLS, presenting `node`'s leaf
    /// from `hierarchy`. It answers every request 404 and counts the
    /// requests that got past the handshake.
    async fn tls_source(
        hierarchy: &crate::sesame::ca::CaHierarchy,
        node: &str,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicU64>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let identity = node_identity(hierarchy, node, 20);
        let config =
            crate::sesame::mtls::build_mtls_server_config(&identity, Default::default()).unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(config);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted = requests.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let Ok(mut stream) = acceptor.accept(socket).await else {
                    continue;
                };
                let mut head = [0u8; 1024];
                if stream.read(&mut head).await.unwrap_or(0) > 0 {
                    counted.fetch_add(1, Ordering::Relaxed);
                }
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .await;
                let _ = stream.shutdown().await;
            }
        });
        (address, requests)
    }

    fn node_identity(
        hierarchy: &crate::sesame::ca::CaHierarchy,
        node: &str,
        serial: u64,
    ) -> crate::sesame::identity_store::NodeIdentity {
        let (certificate_der, private_key_der, serial) = crate::sesame::ca::issue_node_cert(
            node,
            crate::sesame::types::SerialNumber(serial),
            &hierarchy.node.signing_keypair,
            &hierarchy.node.certificate_params,
        )
        .unwrap();
        let now = std::time::SystemTime::now();
        crate::sesame::identity_store::NodeIdentity {
            node_id: node.to_string(),
            certificate_der,
            private_key_der,
            serial,
            ca_generation: 0,
            trust: crate::sesame::trust::TrustSet::single(
                hierarchy.node.ca.certificate_der.clone(),
                hierarchy.root.ca.certificate_der.clone(),
            ),
            node_ca_der: hierarchy.node.ca.certificate_der.clone(),
            root_ca_der: hierarchy.root.ca.certificate_der.clone(),
            not_before: now - std::time::Duration::from_secs(60),
            not_after: now + std::time::Duration::from_secs(24 * 3600),
        }
    }

    /// #3273: a cold move's target dials its source bound to the source's
    /// node id (PKI3), not just to the cluster CA. A server at the source's
    /// address holding another node's certificate, signed by the same CA, is
    /// refused in the handshake: no request reaches it, so not one byte of a
    /// volume can come from it. The source itself is let through.
    #[tokio::test]
    async fn an_import_refuses_a_source_presenting_another_nodes_certificate() {
        let hierarchy = crate::sesame::ca::generate_ca_hierarchy("test", b"ikm").unwrap();
        let identity_dir = tempfile::tempdir().unwrap();
        crate::sesame::identity_store::save(
            identity_dir.path(),
            &node_identity(&hierarchy, "a", 10),
        )
        .unwrap();
        let live = crate::sesame::credentials::LiveNodeIdentity::load(identity_dir.path()).unwrap();
        let http = crate::cluster::ClusterHttp::live(live, Default::default()).unwrap();
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel(1);
        // The move's source is node "b" (see `order`).
        for (presented, reaches) in [("c", false), ("b", true)] {
            let (address, requests) = tls_source(&hierarchy, presented).await;
            let mut directory = crate::mustard::directory::NodeDirectory::default();
            directory.endpoints.insert(
                crate::meat::NodeId("b".into()),
                crate::mustard::directory::NodeEndpoints {
                    api_address: address,
                    reporting_address: address,
                },
            );
            let (_directory_tx, directory) = tokio::sync::watch::channel(directory);
            let links = VolumeLinks {
                cmd_tx: &cmd_tx,
                cluster_http: &http,
                service_token: &None,
                directory: &directory,
                node_name: "a",
                policy: Default::default(),
            };
            let volumes = tempfile::tempdir().unwrap();
            let mut guard = MoveGuard::default();
            guard.start_import(&links, volumes.path(), &order(4, MovePhase::SourceFenced));
            let task = guard.imports.remove(&MoveId(4)).expect("an import started");
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), task)
                .await
                .expect("the import ends")
                .unwrap();
            assert!(outcome.is_err(), "{presented}: the stub serves nothing");
            assert_eq!(
                requests.load(Ordering::Relaxed) > 0,
                reaches,
                "{presented}'s certificate"
            );
            assert_eq!(
                std::fs::read_dir(volumes.path()).unwrap().count(),
                0,
                "{presented}: nothing staged"
            );
        }
    }

    /// #657 step 3: a source's tombstone goes a day after its move
    /// completed, through the same removal `relish volumes delete` uses. A
    /// younger one stays, and so does one whose move the leader lists as
    /// waiting for recovery. Review T1: a move released after its target
    /// was lost never completed, and its tombstone, perhaps the last good
    /// copy, stays however long.
    #[tokio::test]
    async fn a_tombstone_goes_a_day_after_its_move_completed_and_never_if_it_didnt() {
        let day = crate::moves::tombstones::RETENTION_MS;
        let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
        let due = tombstone_aged(dirs[0].path(), 4, true, day);
        let young = tombstone_aged(dirs[1].path(), 5, true, day - 1);
        let held = tombstone_aged(dirs[2].path(), 6, true, 2 * day);
        let released = tombstone_aged(dirs[3].path(), 7, false, 0);
        let outgoing = vec![
            order(6, MovePhase::RecoveryRequired),
            order(7, MovePhase::Released),
        ];
        let http = crate::cluster::ClusterHttp::plaintext();
        let (_directory_tx, directory) =
            tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory::default());
        for (dir, tombstone, removed) in [
            (&dirs[0], &due, true),
            (&dirs[1], &young, false),
            (&dirs[2], &held, false),
            (&dirs[3], &released, false),
        ] {
            let mut guard = MoveGuard::default();
            guard.tombstones.note(tombstone.clone());
            let (cmd_tx, asked) = remover(dir.path().to_path_buf());
            let links = VolumeLinks {
                cmd_tx: &cmd_tx,
                cluster_http: &http,
                service_token: &None,
                directory: &directory,
                node_name: "a",
                policy: Default::default(),
            };
            // A released move: whatever time passes, it never completes.
            guard.keep_tombstone_time(&outgoing).await;
            guard.age_tombstones(if tombstone.completed { 0 } else { 30 * day });
            guard
                .remove_due_tombstones(&links, dir.path(), &outgoing)
                .await;
            let on_disk = dir
                .path()
                .join("default/web")
                .join(tombstone.mount_path().trim_start_matches('/'));
            assert_eq!(!on_disk.exists(), removed, "{}", tombstone.id);
            assert_eq!(guard.tombstones.is_empty(), removed, "{}", tombstone.id);
            assert_eq!(asked.load(Ordering::Relaxed), u64::from(removed));
        }
    }

    /// #3353: the ledger notes which tombstones a failover set aside, and
    /// the node's volume listing hears of it: a failover's is kept until an
    /// operator removes it, a cold move's goes a day after the move.
    #[tokio::test]
    async fn a_failovers_tombstone_is_noted_as_the_failovers() {
        let node = "failover-tombstone-node";
        let mut guard = MoveGuard::default().reporting_as(node);
        let moved = order(4, MovePhase::Completed);
        let mut failed_over = order(5, MovePhase::Completed);
        failed_over.failover_cut = Some(crate::standby::StandbyCut {
            name: "g1-2".into(),
            sequence: 2,
            taken_at_unix_ms: 1_000,
            recorded_at_unix_ms: 1_000,
            epoch: 2,
            bytes: 1,
            volume_ids: [("/data".to_string(), "vol-a".to_string())].into(),
        });
        guard.note_tombstones(&moved).await;
        guard.note_tombstones(&failed_over).await;
        let origins: Vec<_> = guard
            .tombstones
            .entries()
            .iter()
            .map(|entry| {
                (
                    entry.id,
                    entry.completed,
                    crate::moves::tombstones::origin_of(
                        node,
                        "default",
                        "web",
                        &entry.mount_path(),
                    ),
                )
            })
            .collect();
        use crate::moves::tombstones::TombstoneOrigin;
        assert_eq!(
            origins,
            [
                (MoveId(4), true, Some(TombstoneOrigin::Move)),
                (MoveId(5), false, Some(TombstoneOrigin::Failover)),
            ]
        );
    }

    /// The day starts when the leader lists the move as completed, and is
    /// counted in monotonic time, not read off the wall clock (review T2).
    #[tokio::test]
    async fn a_tombstones_day_starts_when_its_move_is_listed_completed() {
        let day = crate::moves::tombstones::RETENTION_MS;
        let mut guard = MoveGuard::default();
        guard
            .tombstones
            .note(crate::moves::tombstones::Tombstone::set_aside(
                web(0),
                MoveId(4),
                2,
                "/data".into(),
            ));
        guard.age_tombstones(2 * day);
        assert!(
            guard.tombstones.due(|_| false).is_empty(),
            "not completed yet"
        );
        guard
            .keep_tombstone_time(&[order(4, MovePhase::Completed)])
            .await;
        guard.age_tombstones(day);
        assert_eq!(guard.tombstones.due(|_| false).len(), 1);
    }

    #[tokio::test]
    async fn a_tombstone_already_gone_is_forgotten_without_asking() {
        let day = crate::moves::tombstones::RETENTION_MS;
        let dir = tempfile::tempdir().unwrap();
        let mut guard = MoveGuard::default();
        let mut gone =
            crate::moves::tombstones::Tombstone::set_aside(web(0), MoveId(4), 2, "/data".into());
        gone.completed = true;
        gone.retained_ms = 2 * day;
        guard.tombstones.note(gone);
        let (cmd_tx, asked) = remover(dir.path().to_path_buf());
        let http = crate::cluster::ClusterHttp::plaintext();
        let (_directory_tx, directory) =
            tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory::default());
        let links = VolumeLinks {
            cmd_tx: &cmd_tx,
            cluster_http: &http,
            service_token: &None,
            directory: &directory,
            node_name: "a",
            policy: Default::default(),
        };
        guard.remove_due_tombstones(&links, dir.path(), &[]).await;
        assert!(guard.tombstones.is_empty());
        assert_eq!(asked.load(Ordering::Relaxed), 0);
    }

    fn web(ordinal: u32) -> Replica {
        Replica {
            app: AppId::new("web", "default"),
            ordinal,
        }
    }

    /// An agent that only says where its volumes directory is.
    fn volumes_agent(
        volumes_dir: PathBuf,
    ) -> tokio::sync::mpsc::Sender<crate::bun::agent::AgentCommand> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            while let Some(command) = rx.recv().await {
                if let crate::bun::agent::AgentCommand::VolumesDir { response } = command {
                    let _ = response.send(volumes_dir.clone());
                }
            }
        });
        tx
    }

    /// #3320: a move, or a failover, past activation whose copy isn't on
    /// this node (the staging or the cut is gone, or the node came back
    /// empty). While the order is listed, the pass leaves the replica out.
    /// Once no poll lists it any more (resolved, forgotten, one poll
    /// missed), nothing in the pass holds the replica back, so the volume
    /// layer must: the volume isn't made, and the replica doesn't start.
    #[tokio::test]
    async fn a_moved_replica_whose_copy_is_missing_never_starts_empty_after_its_order_goes() {
        let cut = crate::standby::StandbyCut {
            name: "g1-2".into(),
            sequence: 2,
            taken_at_unix_ms: 1_000,
            recorded_at_unix_ms: 1_000,
            epoch: 2,
            bytes: 1,
            volume_ids: [("/data".to_string(), "vol-a".to_string())].into(),
        };
        for failover_cut in [None, Some(cut)] {
            let dir = tempfile::tempdir().unwrap();
            let cmd_tx = volumes_agent(dir.path().to_path_buf());
            let http = crate::cluster::ClusterHttp::plaintext();
            let (_directory_tx, directory) =
                tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory::default());
            let links = VolumeLinks {
                cmd_tx: &cmd_tx,
                cluster_http: &http,
                service_token: &None,
                directory: &directory,
                node_name: "b",
                policy: Default::default(),
            };
            let mut incoming = order(4, MovePhase::ActivationAuthorised);
            incoming.failover_cut = failover_cut.clone();
            let mut guard = MoveGuard::default();

            let mut listed = assigned(vec![0], None);
            listed.moves.incoming = vec![incoming];
            guard.carry_volumes(&links, &mut listed).await;
            assert!(listed.apps.is_empty(), "left out while the order is listed");

            let mut gone = assigned(vec![0], None);
            guard.carry_volumes(&links, &mut gone).await;
            assert_eq!(
                gone.apps[0].ordinals,
                vec![0],
                "nothing in the pass holds it"
            );
            let error = crate::grill::volume::VolumeManager::new(dir.path().to_path_buf())
                .create_managed_volume("default", "web", Path::new("/data"), None)
                .unwrap_err();
            assert!(
                matches!(
                    error,
                    crate::grill::volume::VolumeError::MovedCopyMissing { .. }
                ),
                "failover {}: {error}",
                failover_cut.is_some()
            );
            assert!(!dir.path().join("default/web/data").exists());
        }
    }

    /// #3320: with the copy on this node, the pass makes it live as before,
    /// and nothing is left owed: the next deploy takes the moved copy.
    #[tokio::test]
    async fn a_moved_copy_on_disk_is_switched_in_and_owes_nothing_after() {
        let dir = tempfile::tempdir().unwrap();
        let cmd_tx = volumes_agent(dir.path().to_path_buf());
        let http = crate::cluster::ClusterHttp::plaintext();
        let (_directory_tx, directory) =
            tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory::default());
        let links = VolumeLinks {
            cmd_tx: &cmd_tx,
            cluster_http: &http,
            service_token: &None,
            directory: &directory,
            node_name: "b",
            policy: Default::default(),
        };
        let live = dir.path().join("default/web/data");
        let paths = crate::moves::volume::MovePaths::of(&live, MoveId(4));
        std::fs::create_dir_all(&paths.staged).unwrap();
        std::fs::write(paths.staged.join("ledger"), b"moved\n").unwrap();
        let receipt = crate::moves::volume::Receipt {
            move_id: MoveId(4),
            epoch: 2,
            manifest_digest: "sha256:test".into(),
            size_bytes: None,
            owner: None,
        };
        std::fs::write(&paths.receipt, serde_json::to_vec(&receipt).unwrap()).unwrap();

        let mut guard = MoveGuard::default();
        let mut listed = assigned(vec![0], None);
        listed.moves.incoming = vec![order(4, MovePhase::ActivationAuthorised)];
        guard.carry_volumes(&links, &mut listed).await;
        assert_eq!(listed.apps[0].ordinals, vec![0], "it may start");

        let made = crate::grill::volume::VolumeManager::new(dir.path().to_path_buf())
            .create_managed_volume("default", "web", Path::new("/data"), None)
            .unwrap();
        assert_eq!(std::fs::read(made.join("ledger")).unwrap(), b"moved\n");
        let owed: Vec<_> = std::fs::read_dir(dir.path().join("default/web"))
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("owed"))
            .collect();
        assert!(owed.is_empty(), "{owed:?}");
    }

    /// #3359: once a pass has made a moved copy live, the replica may run
    /// on it. A later pass whose check of the same copy fails (here, an
    /// unreadable receipt) doesn't leave the replica out: that took it out
    /// of the writer lease book for a pass, which killed a fresh start the
    /// leader still granted, and out of the assignment, which retired it.
    #[tokio::test]
    async fn a_copy_made_live_keeps_its_replica_through_a_pass_whose_check_fails() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("default/web/data");
        let paths = crate::moves::volume::MovePaths::of(&live, MoveId(4));
        std::fs::create_dir_all(&paths.staged).unwrap();
        std::fs::write(paths.staged.join("ledger"), b"moved\n").unwrap();
        let receipt = crate::moves::volume::Receipt {
            move_id: MoveId(4),
            epoch: 2,
            manifest_digest: "sha256:test".into(),
            size_bytes: None,
            owner: None,
        };
        std::fs::write(&paths.receipt, serde_json::to_vec(&receipt).unwrap()).unwrap();
        let mut guard = MoveGuard::default();
        let mut first = assigned(vec![0], None);
        first.moves.incoming = vec![order(4, MovePhase::ActivationAuthorised)];
        pass_on(dir.path(), &mut guard, &mut first).await;
        assert_eq!(first.apps[0].ordinals, vec![0], "made live");

        std::fs::write(&paths.receipt, b"{").unwrap();
        let mut later = assigned(vec![0], None);
        later.moves.incoming = vec![order(4, MovePhase::Active)];
        pass_on(dir.path(), &mut guard, &mut later).await;
        assert_eq!(later.apps[0].ordinals, vec![0], "still placed");

        // A fresh Bun has made nothing live yet (`made_live` is in memory
        // only): a check that fails there still leaves the replica out, and
        // the reconciler retires it. #3398 tracks that limit.
        let mut fresh = MoveGuard::default();
        let mut after_restart = assigned(vec![0], None);
        after_restart.moves.incoming = vec![order(4, MovePhase::Active)];
        pass_on(dir.path(), &mut fresh, &mut after_restart).await;
        assert!(after_restart.apps.is_empty(), "left out");
    }

    /// One pass of `carry_volumes` on node "b" over `assignments`, with an
    /// agent that knows only `volumes_dir`.
    async fn pass_on(volumes_dir: &Path, guard: &mut MoveGuard, assignments: &mut NodeAssignments) {
        let cmd_tx = volumes_agent(volumes_dir.to_path_buf());
        let http = crate::cluster::ClusterHttp::plaintext();
        let (_directory_tx, directory) =
            tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory::default());
        let links = VolumeLinks {
            cmd_tx: &cmd_tx,
            cluster_http: &http,
            service_token: &None,
            directory: &directory,
            node_name: "b",
            policy: Default::default(),
        };
        guard.carry_volumes(&links, assignments).await;
    }

    /// Review of #3322 (C): the switch checks the copy it makes live
    /// against the record of the copy owed: a receipt from another epoch of
    /// the move isn't the copy this node was handed, and is refused by name.
    #[tokio::test]
    async fn a_switch_refuses_a_receipt_from_another_epoch_than_the_owed_copy() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("default/web/data");
        let paths = crate::moves::volume::MovePaths::of(&live, MoveId(4));
        std::fs::create_dir_all(&paths.staged).unwrap();
        let receipt = crate::moves::volume::Receipt {
            move_id: MoveId(4),
            epoch: 7,
            manifest_digest: "sha256:test".into(),
            size_bytes: None,
            owner: None,
        };
        std::fs::write(&paths.receipt, serde_json::to_vec(&receipt).unwrap()).unwrap();
        crate::grill::volume::owe_moved_copy(&live, MoveId(4), 2).unwrap();

        let error = switch_volume(&live, MoveId(4)).unwrap_err();
        assert!(error.contains("epoch"), "{error}");
        assert!(!live.exists(), "nothing was switched in");
        assert!(paths.staged.is_dir());
    }

    /// Review of #3322 (A): a replica this node moved away again (an
    /// outgoing order past activation) owes nothing for the move that
    /// brought it here, and the source settles any copy it still recorded
    /// as owed when it sets its own copy aside.
    #[tokio::test]
    async fn a_replica_moved_on_from_here_owes_no_copy() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("default/web/data");
        let mut guard = MoveGuard::default();
        let mut moved_on = assigned(vec![], None);
        moved_on.moves.incoming = vec![order(4, MovePhase::Released)];
        let mut away = order(5, MovePhase::ActivationAuthorised);
        away.epoch = 3;
        moved_on.moves.outgoing = vec![away.clone()];
        pass_on(dir.path(), &mut guard, &mut moved_on).await;
        assert!(
            !crate::grill::volume::owed_copy_path(&live).exists(),
            "superseded by the move away"
        );

        let made = crate::grill::volume::VolumeManager::new(dir.path().to_path_buf())
            .create_managed_volume("default", "web", Path::new("/data"), None)
            .unwrap();
        crate::grill::volume::owe_moved_copy(&made, MoveId(4), 2).unwrap();
        let mut source = assigned(vec![], None);
        source.moves.outgoing = vec![away];
        pass_on(dir.path(), &mut guard, &mut source).await;
        assert!(!live.exists(), "the source set its copy aside");
        assert!(!crate::grill::volume::owed_copy_path(&live).exists());
    }

    /// Review of #3344: a replica that moved a → b, b → a and a → b again
    /// is live on b from the third move, and b also hears of the second
    /// (b was its source). If that move's tombstone is gone (an operator
    /// removed it, or a cold move's expired after a day), labelling the
    /// source's old copy must not take the live one: the replica came back
    /// since. Cold moves and failovers alike.
    #[tokio::test]
    async fn a_replica_that_came_back_keeps_its_live_copy_from_an_older_move_away() {
        let cut = |name: &str| crate::standby::StandbyCut {
            name: name.into(),
            sequence: 1,
            taken_at_unix_ms: 1_000,
            recorded_at_unix_ms: 1_000,
            epoch: 3,
            bytes: 1,
            volume_ids: Default::default(),
        };
        for failover in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let live = dir.path().join("default/web/data");
            std::fs::create_dir_all(&live).unwrap();
            std::fs::write(live.join("ledger"), b"written after the third move\n").unwrap();
            // The third move's copy is already live here: its receipt says so.
            let receipt = crate::moves::volume::Receipt {
                move_id: MoveId(6),
                epoch: if failover { 5 } else { 4 },
                manifest_digest: if failover {
                    crate::standby::activate::receipt_source("g6-1")
                } else {
                    "sha256:test".into()
                },
                size_bytes: None,
                owner: None,
            };
            let paths = crate::moves::volume::MovePaths::of(&live, MoveId(6));
            std::fs::write(&paths.receipt, serde_json::to_vec(&receipt).unwrap()).unwrap();

            let mut away = order(5, MovePhase::Completed);
            away.replica = web(1);
            away.epoch = 3;
            let mut back = order(6, MovePhase::Completed);
            back.replica = web(1);
            back.epoch = 4;
            if failover {
                away.failover_cut = Some(cut("g5-1"));
                back.failover_cut = Some(cut("g6-1"));
            }
            let mut assignments = assigned(vec![0, 1], None);
            assignments.moves.outgoing = vec![away];
            assignments.moves.incoming = vec![back];
            let mut guard = MoveGuard::default();
            pass_on(dir.path(), &mut guard, &mut assignments).await;

            assert_eq!(
                std::fs::read(live.join("ledger")).unwrap(),
                b"written after the third move\n",
                "failover {failover}: the live copy stays live"
            );
            let set_aside: Vec<_> = std::fs::read_dir(live.parent().unwrap())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains("move-tombstone"))
                .collect();
            assert!(set_aside.is_empty(), "failover {failover}: {set_aside:?}");
        }
    }

    /// Review of #3344: the caller waits for a pass that carries the app's
    /// spec. In a pass without it the failover isn't made live (it isn't
    /// counted as done, and nothing is switched in); the next pass with the
    /// spec makes the copy live with its size.
    #[tokio::test]
    async fn a_failover_waits_for_a_pass_with_the_apps_spec_before_making_its_copy_live() {
        use crate::standby::copy::{HeldCuts, HeldReceipt, RECEIPT_SCHEMA, ReceivedVolume};
        let dir = tempfile::tempdir().unwrap();
        let cuts = HeldCuts::new(dir.path());
        let held = cuts.path("default", "web", "/data", "g4-2").unwrap();
        std::fs::create_dir_all(&held).unwrap();
        std::fs::write(held.join("ledger"), b"up to the cut\n").unwrap();
        cuts.write_receipt(
            "default",
            "web",
            &HeldReceipt {
                schema: RECEIPT_SCHEMA,
                name: "g4-2".into(),
                generation: 4,
                sequence: 2,
                taken_at_unix_ms: 2_000,
                epoch: 2,
                home: "a".into(),
                volumes: vec![ReceivedVolume {
                    volume: "/data".into(),
                    sha256: String::new(),
                    bytes: 1,
                    parent: None,
                    identity: "vol-a".into(),
                    owner: None,
                }],
            },
        )
        .unwrap();
        let mut failover = order(7, MovePhase::ActivationAuthorised);
        failover.replica = web(1);
        failover.peer = Some(crate::meat::NodeId("a".into()));
        failover.failover_cut = Some(crate::standby::StandbyCut {
            name: "g4-2".into(),
            sequence: 2,
            taken_at_unix_ms: 2_000,
            recorded_at_unix_ms: 2_000,
            epoch: 2,
            bytes: 1,
            volume_ids: [("/data".to_string(), "vol-a".to_string())].into(),
        });
        let live = dir.path().join("default/web/data");
        let mut guard = MoveGuard::default();

        let mut without = assigned(vec![], None);
        without.apps.clear();
        without.moves.incoming = vec![failover.clone()];
        pass_on(dir.path(), &mut guard, &mut without).await;
        assert!(!guard.made_live.contains(&MoveId(7)), "it waits");
        assert!(!live.exists());

        let mut with = assigned(vec![0, 1], None);
        with.apps[0].spec =
            toml::from_str("image = \"web:v1\"\n[[volumes]]\npath = \"/data\"\nsize = \"128Mi\"\n")
                .unwrap();
        with.moves.incoming = vec![failover];
        pass_on(dir.path(), &mut guard, &mut with).await;
        assert!(guard.made_live.contains(&MoveId(7)));
        assert_eq!(
            std::fs::read(live.join("ledger")).unwrap(),
            b"up to the cut\n"
        );
        let receipt = crate::moves::volume::read_receipt(
            &crate::moves::volume::MovePaths::of(&live, MoveId(7)).receipt,
        )
        .unwrap()
        .unwrap();
        assert_eq!(receipt.size_bytes, Some(128 * 1024 * 1024));
    }

    /// #3359, review of #3397: as for a switched-in copy, a failover's
    /// copy made live by an earlier pass keeps its replica through a pass
    /// whose activation check fails (here, an unreadable receipt and no
    /// cut left to activate from).
    #[tokio::test]
    async fn a_failover_made_live_keeps_its_replica_through_a_pass_whose_check_fails() {
        use crate::standby::copy::{HeldCuts, HeldReceipt, RECEIPT_SCHEMA, ReceivedVolume};
        let dir = tempfile::tempdir().unwrap();
        let cuts = HeldCuts::new(dir.path());
        let held = cuts.path("default", "web", "/data", "g4-2").unwrap();
        std::fs::create_dir_all(&held).unwrap();
        std::fs::write(held.join("ledger"), b"up to the cut\n").unwrap();
        cuts.write_receipt(
            "default",
            "web",
            &HeldReceipt {
                schema: RECEIPT_SCHEMA,
                name: "g4-2".into(),
                generation: 4,
                sequence: 2,
                taken_at_unix_ms: 2_000,
                epoch: 2,
                home: "a".into(),
                volumes: vec![ReceivedVolume {
                    volume: "/data".into(),
                    sha256: String::new(),
                    bytes: 1,
                    parent: None,
                    identity: "vol-a".into(),
                    owner: None,
                }],
            },
        )
        .unwrap();
        let mut failover = order(7, MovePhase::ActivationAuthorised);
        failover.replica = web(1);
        failover.peer = Some(crate::meat::NodeId("a".into()));
        failover.failover_cut = Some(crate::standby::StandbyCut {
            name: "g4-2".into(),
            sequence: 2,
            taken_at_unix_ms: 2_000,
            recorded_at_unix_ms: 2_000,
            epoch: 2,
            bytes: 1,
            volume_ids: [("/data".to_string(), "vol-a".to_string())].into(),
        });
        let pass = |phase: MovePhase| {
            let mut assignments = assigned(vec![0, 1], None);
            assignments.apps[0].spec =
                toml::from_str("image = \"web:v1\"\n[[volumes]]\npath = \"/data\"\n").unwrap();
            let mut order = failover.clone();
            order.phase = phase;
            assignments.moves.incoming = vec![order];
            assignments
        };
        let live = dir.path().join("default/web/data");
        let mut guard = MoveGuard::default();
        let mut first = pass(MovePhase::ActivationAuthorised);
        pass_on(dir.path(), &mut guard, &mut first).await;
        assert!(guard.made_live.contains(&MoveId(7)));
        assert_eq!(first.apps[0].ordinals, vec![0, 1]);

        // The receipt is unreadable and the cut is gone (the standby's
        // copy pruned): the check can't tell the copy is the cut's.
        std::fs::write(
            crate::moves::volume::MovePaths::of(&live, MoveId(7)).receipt,
            b"{",
        )
        .unwrap();
        std::fs::remove_dir_all(held.parent().unwrap().parent().unwrap()).unwrap();
        let mut later = pass(MovePhase::Active);
        pass_on(dir.path(), &mut guard, &mut later).await;
        assert_eq!(later.apps[0].ordinals, vec![0, 1], "still placed");

        // A fresh Bun made nothing live: the failing check still leaves it
        // out (#3398).
        let mut fresh = MoveGuard::default();
        let mut after_restart = pass(MovePhase::Active);
        pass_on(dir.path(), &mut fresh, &mut after_restart).await;
        assert_eq!(after_restart.apps[0].ordinals, vec![0], "left out");
    }

    /// Found by the `failover-recovery` profile (#2114): a failover's copy
    /// made live in a pass that didn't carry the app's spec was recorded
    /// with no size, and every deploy then refused it. The sizes come only
    /// from a pass that carries the spec; without it the activation waits.
    #[test]
    fn a_failover_copy_takes_its_size_only_from_a_pass_that_carries_the_spec() {
        let mut order = order(7, MovePhase::ActivationAuthorised);
        order.replica = web(1);
        let mut assignments = assigned(vec![0, 1], None);
        assignments.apps[0].spec =
            toml::from_str("image = \"web:v1\"\n[[volumes]]\npath = \"/data\"\nsize = \"128Mi\"\n")
                .unwrap();
        assert_eq!(
            volume_sizes(&assignments, &order),
            Some(vec![("/data".to_string(), Some(128 * 1024 * 1024))])
        );
        assignments.apps.clear();
        assert_eq!(volume_sizes(&assignments, &order), None);
    }

    fn assigned(ordinals: Vec<u32>, phase: Option<MovePhase>) -> NodeAssignments {
        let spec: crate::config::app::AppSpec =
            toml::from_str("image = \"web:v1\"\nreplicas = 2\n").unwrap();
        NodeAssignments {
            apps: vec![NodeAssignment {
                name: "web".into(),
                namespace: "default".into(),
                ordinals,
                spec,
                held: false,
                existing_volumes_only: false,
            }],
            moves: NodeMoves {
                outgoing: phase
                    .map(|phase| MoveOrder {
                        id: MoveId(1),
                        volumes: Vec::new(),
                        peer: None,
                        sized: false,
                        failover_cut: None,
                        replica: web(1),
                        epoch: 0,
                        phase,
                        restore: None,
                    })
                    .into_iter()
                    .collect(),
                incoming: vec![],
            },
            ..Default::default()
        }
    }

    /// #3309 review: after a recovery onto new machines, a move or
    /// failover record can name a target that came back by name with an
    /// empty disk. Past activation, the target has no copy to switch in,
    /// so it leaves the replica out and waits, and makes no volume for it:
    /// it never starts the replica on an empty one. (#3292's failover
    /// activation strips the replica the same way when the standby's cut
    /// isn't on disk.)
    #[tokio::test]
    async fn an_activated_move_whose_copy_is_not_on_disk_waits_rather_than_start_empty() {
        let volumes = tempfile::tempdir().unwrap();
        let mut guard = MoveGuard {
            volumes_dir: Some(volumes.path().to_path_buf()),
            ..MoveGuard::default()
        };
        let mut assignments = assigned(vec![0, 1], None);
        assignments.moves.incoming = vec![MoveOrder {
            id: MoveId(7),
            volumes: vec!["/data".into()],
            peer: None,
            sized: false,
            replica: web(1),
            epoch: 3,
            phase: MovePhase::ActivationAuthorised,
            restore: None,
            failover_cut: None,
        }];
        let (cmd_tx, _asked) = remover(volumes.path().to_path_buf());
        let http = crate::cluster::ClusterHttp::plaintext();
        let (_directory_tx, directory) =
            tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory::default());
        let links = VolumeLinks {
            cmd_tx: &cmd_tx,
            cluster_http: &http,
            service_token: &None,
            directory: &directory,
            node_name: "node-02",
            policy: Default::default(),
        };

        guard.carry_volumes(&links, &mut assignments).await;

        assert_eq!(assignments.apps[0].ordinals, vec![0], "ordinal 1 waits");
        let live = crate::grill::volume::managed_host_path(
            volumes.path(),
            "default",
            "web",
            Path::new("/data"),
        )
        .unwrap();
        assert!(!live.exists(), "no empty volume was made");
        // The strip is the whole guard: with no staging here at all, the
        // volume layer's own move check has nothing to see, so the replica
        // must not reach a deploy while the order is listed.
    }

    #[tokio::test]
    async fn a_move_that_tells_the_source_to_stop_fences_it_on_disk_first() {
        let root = tempfile::tempdir().unwrap();
        let mut guard = MoveGuard::load(Some(root.path())).unwrap();
        let mut assignments = assigned(vec![0, 1], Some(MovePhase::Prepared));
        guard.admit(&mut assignments).await.unwrap();
        assert_eq!(assignments.apps[0].ordinals, vec![0], "ordinal 1 stops");
        let on_disk = fence::load(&fence::path(root.path())).unwrap();
        assert_eq!(on_disk.retired_at(&web(1)), Some(0));

        // After a restart the fence still holds, whatever the leader says.
        let mut restarted = MoveGuard::load(Some(root.path())).unwrap();
        let mut late = assigned(vec![0, 1], None);
        restarted.admit(&mut late).await.unwrap();
        assert_eq!(late.apps[0].ordinals, vec![0]);
    }

    #[tokio::test]
    async fn a_fence_from_another_council_never_strips_a_replica_for_good() {
        let mut guard = MoveGuard::load(None).unwrap();
        let mut first = assigned(vec![0, 1], Some(MovePhase::Prepared));
        first.move_generation = "c1:0".into();
        guard.admit(&mut first).await.unwrap();
        assert_eq!(first.apps[0].ordinals, vec![0]);
        // The council is recovered from a backup taken before the move: its
        // epochs start over, and it places ordinal 1 here at epoch 0.
        let mut restored = assigned(vec![0, 1], None);
        restored.move_generation = "c1:1".into();
        guard.admit(&mut restored).await.unwrap();
        assert_eq!(restored.apps[0].ordinals, vec![0, 1]);
    }

    /// #3099 (R2-2): a poll answered from state older than one the node
    /// has acted on names a council its fence has left. The node doesn't
    /// act on it, and the fence keeps its entries.
    #[tokio::test]
    async fn an_answer_from_a_council_the_fence_left_is_not_acted_on() {
        let mut guard = MoveGuard::load(None).unwrap();
        let mut old = assigned(vec![0, 1], None);
        old.move_generation = "c1:0".into();
        guard.admit(&mut old).await.unwrap();
        let mut new = assigned(vec![0, 1], Some(MovePhase::Prepared));
        new.move_generation = "c1:1".into();
        guard.admit(&mut new).await.unwrap();
        assert_eq!(new.apps[0].ordinals, vec![0]);

        let mut lagging = assigned(vec![0, 1], None);
        lagging.move_generation = "c1:0".into();
        assert!(guard.admit(&mut lagging).await.is_err());
        assert_eq!(guard.fence().retired_at(&web(1)), Some(0), "kept");
        assert_eq!(guard.fence().generation(), Some("c1:1"));
    }

    /// #3099 review F1: answers that keep naming a council the fence left
    /// aren't lagging state. Two recoveries landed on one epoch and the
    /// node polled the loser first, say. After `STALE_REBIND_AFTER` of them, two
    /// seconds apart, the node follows that council, and `relish wtf` saw the
    /// problem meanwhile. A later recovery binds at once.
    #[tokio::test]
    async fn answers_that_keep_naming_a_council_the_fence_left_are_followed_in_the_end() {
        let node = "stale-then-recovery-node";
        let mut guard = MoveGuard::load(None).unwrap().reporting_as(node);
        let mut winner = assigned(vec![0, 1], None);
        winner.move_generation = "r:1:w:c".into();
        guard.admit(&mut winner).await.unwrap();
        let mut loser = assigned(vec![0, 1], Some(MovePhase::Prepared));
        loser.move_generation = "r:1:l:c".into();
        guard.admit(&mut loser).await.unwrap();
        assert_eq!(guard.fence().retired_at(&web(1)), Some(0));

        for poll in 0..30 {
            let mut again = assigned(vec![0, 1], None);
            again.move_generation = "r:1:w:c".into();
            assert!(guard.admit_at(&mut again, secs(poll * 2)).await.is_err());
        }
        assert_eq!(
            fence::problem(node).map(|(problem, _)| problem),
            Some(fence::FenceProblem::StaleCouncil)
        );
        let mut followed = assigned(vec![0, 1], None);
        followed.move_generation = "r:1:w:c".into();
        guard.admit_at(&mut followed, secs(60)).await.unwrap();
        assert_eq!(
            followed.apps[0].ordinals,
            vec![0, 1],
            "the old fence is gone"
        );
        assert_eq!(guard.fence().generation(), Some("r:1:w:c"));
        assert_eq!(fence::problem(node), None);

        // One stale answer, then the council is recovered again: it binds
        // at once, and the count starts over.
        let mut lagging = assigned(vec![0, 1], None);
        lagging.move_generation = "r:1:l:c".into();
        assert!(guard.admit(&mut lagging).await.is_err());
        let mut recovered = assigned(vec![0, 1], None);
        recovered.move_generation = "r:2:r:c".into();
        guard.admit(&mut recovered).await.unwrap();
        assert!(guard.stale.is_none());
        assert_eq!(fence::problem(node), None);
    }

    /// Seconds on the node's boot clock, in nanoseconds.
    fn secs(secs: u64) -> u64 {
        secs * 1_000_000_000
    }

    /// A guard bound to council `r:1:l:c` after leaving `r:1:w:c`, whose
    /// fence has given up web's ordinal 1.
    async fn bound_after_leaving() -> MoveGuard {
        let mut guard = MoveGuard::load(None).unwrap();
        for (council, phase) in [("r:1:w:c", None), ("r:1:l:c", Some(MovePhase::Prepared))] {
            let mut answer = assigned(vec![0, 1], phase);
            answer.move_generation = council.into();
            guard.admit_at(&mut answer, 0).await.unwrap();
        }
        assert_eq!(guard.fence().retired_at(&web(1)), Some(0));
        guard
    }

    /// Whether `guard` still refuses an answer naming `council` at `at_ns`.
    async fn refuses(guard: &mut MoveGuard, council: &str, at_ns: u64) -> bool {
        let mut answer = assigned(vec![0, 1], None);
        answer.move_generation = council.into();
        guard.admit_at(&mut answer, at_ns).await.is_err()
    }

    /// #3448: the minute is time, not a number of answers. A poll that
    /// catches up after a stall gets 30 of them from one moment of a
    /// lagging leader.
    #[tokio::test]
    async fn a_burst_of_stale_answers_does_not_drop_the_fence() {
        let mut guard = bound_after_leaving().await;
        for answer in 0..60 {
            let at = secs(1) + answer * 33_000_000;
            assert!(refuses(&mut guard, "r:1:w:c", at).await, "answer {answer}");
        }
        assert_eq!(guard.fence().retired_at(&web(1)), Some(0), "kept");
    }

    /// #3448: a minute in which the node heard nothing (it stalled, or the
    /// machine slept) says nothing of what the leader would have answered.
    #[tokio::test]
    async fn a_stall_between_stale_answers_does_not_count_as_hearing_them() {
        let mut guard = bound_after_leaving().await;
        assert!(refuses(&mut guard, "r:1:w:c", secs(1)).await);
        for answer in 0..60 {
            let at = secs(61) + answer * 33_000_000;
            assert!(refuses(&mut guard, "r:1:w:c", at).await, "answer {answer}");
        }
        assert_eq!(guard.fence().retired_at(&web(1)), Some(0), "kept");
    }

    /// #3448: a node whose polls are slow still gets there. Answers ten
    /// seconds apart count for two polls, four seconds, each.
    #[tokio::test]
    async fn stale_answers_far_apart_count_for_two_polls_each() {
        let mut guard = bound_after_leaving().await;
        for poll in 0..15 {
            assert!(refuses(&mut guard, "r:1:w:c", secs(poll * 10)).await);
        }
        assert!(!refuses(&mut guard, "r:1:w:c", secs(150)).await);
        assert_eq!(guard.fence().generation(), Some("r:1:w:c"));
    }

    /// #3448: each council has to keep being named on its own. Two lagging
    /// leaders answering in turn are no evidence for either.
    #[tokio::test]
    async fn two_councils_named_in_turn_are_never_followed() {
        let mut guard = bound_after_leaving().await;
        // Leave a second council, for a third.
        let mut third = assigned(vec![0, 1], Some(MovePhase::Prepared));
        third.move_generation = "r:1:t:c".into();
        guard.admit_at(&mut third, 0).await.unwrap();
        for poll in 0..90 {
            let council = ["r:1:w:c", "r:1:l:c"][(poll % 2) as usize];
            assert!(refuses(&mut guard, council, secs(poll * 2)).await, "{poll}");
        }
        assert_eq!(guard.fence().generation(), Some("r:1:t:c"));
        assert_eq!(guard.fence().retired_at(&web(1)), Some(0), "kept");
    }

    /// #3099 review round 2: answers from an earlier state of the same
    /// council (a lower recovery epoch, or the council before its first
    /// move) come only from a lagging leader, and stay stale however many
    /// arrive: the node keeps its fence.
    #[tokio::test]
    async fn answers_from_an_earlier_state_of_the_council_stay_stale_for_good() {
        for older in ["root:1:old:c1", "root:2:id:-"] {
            let mut guard = MoveGuard::load(None).unwrap();
            let mut first = assigned(vec![0, 1], None);
            first.move_generation = older.into();
            guard.admit(&mut first).await.unwrap();
            let mut bound = assigned(vec![0, 1], Some(MovePhase::Prepared));
            bound.move_generation = "root:2:id:c1".into();
            guard.admit(&mut bound).await.unwrap();
            for poll in 0..60 {
                let mut lagging = assigned(vec![0, 1], None);
                lagging.move_generation = older.into();
                let refused = guard.admit_at(&mut lagging, secs(poll * 2)).await;
                assert!(refused.is_err(), "{older}");
            }
            assert_eq!(guard.fence().generation(), Some("root:2:id:c1"));
            assert_eq!(guard.fence().retired_at(&web(1)), Some(0), "{older}");
        }
    }

    #[tokio::test]
    async fn a_move_still_preparing_changes_nothing_on_the_source() {
        let mut guard = MoveGuard::load(None).unwrap();
        let mut assignments = assigned(vec![0, 1], Some(MovePhase::Requested));
        guard.admit(&mut assignments).await.unwrap();
        assert_eq!(assignments.apps[0].ordinals, vec![0, 1]);
        assert!(guard.fence().is_empty());
    }

    #[tokio::test]
    async fn an_app_left_with_no_replica_here_drops_out_and_retires() {
        let mut guard = MoveGuard::load(None).unwrap();
        let mut assignments = assigned(vec![1], Some(MovePhase::Prepared));
        guard.admit(&mut assignments).await.unwrap();
        assert!(assignments.apps.is_empty());
    }

    #[tokio::test]
    async fn a_replica_granted_above_its_fence_runs_again() {
        let mut guard = MoveGuard::load(None).unwrap();
        let mut first = assigned(vec![0, 1], Some(MovePhase::Prepared));
        guard.admit(&mut first).await.unwrap();
        let mut back = assigned(vec![0, 1], None);
        back.epochs = vec![ReplicaGrant {
            replica: web(1),
            epoch: 2,
        }];
        guard.admit(&mut back).await.unwrap();
        assert_eq!(back.apps[0].ordinals, vec![0, 1]);
    }

    fn status(id: &str, state: &str) -> InstanceStatus {
        serde_json::from_value(serde_json::json!({
            "id": id, "app_name": "web", "namespace": "default", "state": state,
            "restart_count": 0, "host_port": null, "pid": null,
        }))
        .unwrap()
    }

    #[test]
    fn every_instance_not_confirmed_stopped_counts_as_running() {
        let none = NodeMoves::default();
        let seen = observed(
            &[
                status("default__web-0", "ready"),
                status("default__web-1", "stopped"),
                status("default__web-g3-2", "starting"),
                status("default__web-3", "stopping"),
                status("default__web-4", "failed"),
                status("default__web-5", "some-new-word"),
            ],
            &none,
        );
        let ordinals: Vec<u32> = seen.iter().map(|o| o.replica.ordinal).collect();
        assert_eq!(ordinals, vec![0, 2, 3, 4, 5]);
        assert!(seen[0].healthy && !seen[1].healthy);
    }

    #[tokio::test]
    async fn a_source_whose_replica_is_still_stopping_doesnt_report_fenced() {
        // The retirement timed out: the instance is still `stopping`, and
        // the pass ends anyway.
        let mut guard = MoveGuard::load(None).unwrap();
        let mut assignments = assigned(vec![0, 1], Some(MovePhase::Prepared));
        guard.admit(&mut assignments).await.unwrap();
        let stopping = [status("default__web-1", "stopping")];
        assert!(guard.reports("a", &assignments, &stopping).is_empty());
        let unknown = [status("default__web-junk", "ready")];
        assert!(
            guard.reports("a", &assignments, &unknown).is_empty(),
            "an instance with no ordinal might be the replica"
        );
        let gone = [status("default__web-1", "stopped")];
        assert_eq!(guard.reports("a", &assignments, &gone).len(), 1);
    }
}
