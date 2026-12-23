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
use std::sync::atomic::{AtomicBool, Ordering};

use crate::bun::agent::InstanceStatus;
use crate::cluster::orchestrate::NodeAssignments;
use crate::grill::InstanceIdentity;
use crate::meat::NodeId;
use crate::moves::MovePhase;
use crate::moves::fence::{self, Binding, MoveFence};
use crate::moves::node::{self, MoveOrder, MoveReport, NodeMoves, Observed};
use crate::moves::types::Replica;

/// The node's fence, and where it lives.
#[derive(Default)]
pub struct MoveGuard {
    /// Moves whose managed volumes this node, as their target, holds a
    /// durable, verified copy of.
    imported: std::collections::BTreeSet<crate::moves::MoveId>,
    /// Imports in flight, one task per move, with the bytes each has
    /// written so far.
    imports: std::collections::HashMap<crate::moves::MoveId, ImportTask>,
    progress: std::collections::HashMap<
        crate::moves::MoveId,
        std::sync::Arc<std::sync::atomic::AtomicU64>,
    >,
    /// Each import's stop flag. A blocking import can't be aborted, so a
    /// cancelled move sets this and clears its staging only once the
    /// import has stopped (#657 step 2 review round 2, R2S-3).
    stops: std::collections::HashMap<crate::moves::MoveId, Arc<AtomicBool>>,
    /// Moves this node can't carry the volumes of, and why, found before
    /// the source stops the replica ([`MoveGuard::vet`]).
    refusals: std::collections::BTreeMap<crate::moves::MoveId, String>,
    /// The node's managed volumes directory, once the agent has said.
    volumes_dir: Option<PathBuf>,
    /// `None` for an ephemeral test node with no state directory: its fence
    /// lives in memory only.
    path: Option<PathBuf>,
    fence: MoveFence,
    /// The node whose fence problems `relish wtf` hears of, once set.
    node: Option<String>,
    /// Answers in a row that named a council the fence has left.
    stale_answers: u32,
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
        Ok(Self {
            path,
            fence,
            ..Self::default()
        })
    }

    /// Record this guard's fence problems under `node`, for the
    /// diagnostics `relish wtf` reads.
    pub fn reporting_as(mut self, node: &str) -> Self {
        self.node = Some(node.to_string());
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

    /// Write the fences the assignment's moves ask for, then strip what the
    /// fence no longer lets this node run. An error leaves the assignment
    /// untouched and must stop the pass: the node can't act on a move it
    /// couldn't fence.
    pub async fn admit(&mut self, assignments: &mut NodeAssignments) -> std::io::Result<()> {
        let mut next = self.fence.clone();
        let mut binding = if assignments.move_generation.is_empty() {
            Binding::Same
        } else {
            next.bind(&assignments.move_generation)
        };
        if binding == Binding::Stale {
            self.stale_answers = self.stale_answers.saturating_add(1);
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
            if self.stale_answers < fence::STALE_REBIND_AFTER {
                self.record_problem(Some(fence::FenceProblem::StaleCouncil));
                return Err(std::io::Error::other(format!(
                    "the answer names council {}, which this node's move fence has already left; \
                     it came from older state, so the node waits for a fresh one ({} of {} in a \
                     row before it follows that council anyway)",
                    assignments.move_generation,
                    self.stale_answers,
                    fence::STALE_REBIND_AFTER
                )));
            }
            // No lagging answer lasts this long: the cluster runs that
            // council now (#694's two recoveries at one epoch, say).
            crate::diag!(
                "moves: {} answers in a row named council {}, which this node's move fence had \
                 left; following it, and dropping the fence's entries",
                self.stale_answers,
                assignments.move_generation
            );
            binding = Binding::Bound {
                dropped: next.rebind(&assignments.move_generation),
            };
        }
        self.stale_answers = 0;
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
        let unvetted = |order: &&MoveOrder| {
            !order.volumes.is_empty()
                && matches!(order.phase, MovePhase::Requested | MovePhase::Prepared)
        };
        let outgoing: Vec<MoveOrder> = moves.outgoing.iter().filter(unvetted).cloned().collect();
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
            let reason = target_refusal(&volumes_dir).await;
            self.refuse(&order, reason);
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
        let mut reports =
            node::reports(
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
                        &order.replica == replica && self.refusals.contains_key(&order.id)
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
                && matches!(order.phase, MovePhase::Requested | MovePhase::Prepared)
            {
                reports.push(MoveReport::Refused {
                    id: order.id,
                    node: NodeId(node_name.to_string()),
                    reason: reason.clone(),
                });
            }
        }
        for (id, written) in &self.progress {
            reports.push(MoveReport::Importing {
                id: *id,
                node: NodeId(node_name.to_string()),
                bytes: written.load(std::sync::atomic::Ordering::Relaxed),
            });
        }
        reports
    }
}

type ImportTask = tokio::task::JoinHandle<Result<(), String>>;

/// How long a target waits for a source's manifests: the source hashes the
/// whole volume the first time it's asked.
const MANIFEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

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
        let carrying = assignments
            .moves
            .incoming
            .iter()
            .chain(&assignments.moves.outgoing)
            .any(|order| !order.volumes.is_empty());
        if !carrying {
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
        for order in &incoming {
            match order.phase {
                MovePhase::SourceFenced
                    if !self.imported.contains(&order.id)
                        && !self.imports.contains_key(&order.id) =>
                {
                    self.start_import(links, &volumes_dir, order);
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
                phase if phase.past_activation() => {
                    let switched = switch_in(&volumes_dir, order).await;
                    if let Err(reason) = switched {
                        crate::diag!(
                            "moves: {} can't start here yet: its moved volume isn't in place ({reason})",
                            order.replica
                        );
                        strip_replica(assignments, &order.replica);
                    }
                }
                _ => {}
            }
        }
        let live: std::collections::BTreeSet<_> = incoming.iter().map(|order| order.id).collect();
        self.imported.retain(|id| live.contains(id));
        // An import whose move this node no longer hears of stops too.
        for (id, stop) in &self.stops {
            if !live.contains(id) {
                stop.store(true, Ordering::Relaxed);
            }
        }
        for order in assignments.moves.outgoing.iter().filter(|order| {
            !order.volumes.is_empty()
                && (order.phase.activated()
                    || matches!(order.phase, MovePhase::Completed | MovePhase::Released))
        }) {
            if let Err(reason) = tombstone_source(&volumes_dir, order).await {
                crate::diag!(
                    "moves: can't label {}'s old volume: {reason}",
                    order.replica
                );
            }
        }
    }

    async fn volumes_dir(&mut self, links: &VolumeLinks<'_>) -> Option<PathBuf> {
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
                Ok(Err(reason)) => {
                    crate::diag!("moves: importing {id}'s volumes failed: {reason}; trying again")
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
        let client = links.cluster_http.client();
        let token = links.service_token.clone();
        let id = order.id;
        let order = order.clone();
        let volumes_dir = volumes_dir.to_path_buf();
        let written = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted = written.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let task = tokio::spawn(async move {
            import_volumes(client, token, base, volumes_dir, order, counted, stopped).await
        });
        self.imports.insert(id, task);
        self.progress.insert(id, written);
        self.stops.insert(id, stop);
    }
}

/// Fetch a move's manifests from its source and import every volume into
/// staging beside its live path, ending with a durable receipt each.
async fn import_volumes(
    client: reqwest::Client,
    token: Option<String>,
    base: String,
    volumes_dir: PathBuf,
    order: MoveOrder,
    written: std::sync::Arc<std::sync::atomic::AtomicU64>,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let get = move |url: String| {
        let mut request = client.get(url);
        if let Some(token) = &token {
            request = request.bearer_auth(token);
        }
        request
    };
    let manifests = tokio::time::timeout(MANIFEST_TIMEOUT, async {
        let response = get(format!("{base}/v1/moves/{}/volumes", order.id))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|error| format!("manifests from the source: {error}"))?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_MANIFEST_BYTES)
        {
            return Err("the source's manifests are too large".to_string());
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|error| format!("manifests from the source: {error}"))?;
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err("the source's manifests are too large".to_string());
        }
        serde_json::from_slice::<Vec<crate::moves::volume::VolumeManifest>>(&bytes)
            .map_err(|error| format!("manifests from the source: {error}"))
    })
    .await
    .map_err(|_| "the source didn't send its manifests in time".to_string())??;
    // Until step 3, only plain-directory volumes move: a volumes directory
    // on Btrfs would make the switched-in copy a subvolume's place.
    if crate::grill::btrfs::is_btrfs(&volumes_dir) {
        return Err(
            "this node's volumes directory is on Btrfs, and moves carry only plain-directory \
             volumes so far"
                .into(),
        );
    }
    let needed: u64 = manifests
        .iter()
        .flat_map(|manifest| &manifest.entries)
        .map(|entry| match &entry.kind {
            crate::moves::volume::EntryKind::File {
                size,
                link_of: None,
                ..
            } => *size,
            _ => 0,
        })
        .sum();
    // The statvfs field types differ between platforms, so the casts are
    // needed on some and not on others.
    #[allow(clippy::unnecessary_cast)]
    let available = nix::sys::statvfs::statvfs(&volumes_dir)
        .map(|stats| (stats.blocks_available() as u64).saturating_mul(stats.fragment_size() as u64))
        .map_err(|error| format!("free space on {}: {error}", volumes_dir.display()))?;
    // Keep a tenth of what's needed spare, for the logs and Raft beside it.
    if available < needed.saturating_add(needed / 10) {
        return Err(format!(
            "the volumes need {needed} bytes and {} has {available} free",
            volumes_dir.display()
        ));
    }
    let handle = tokio::runtime::Handle::current();
    for manifest in manifests {
        if !order.volumes.contains(&manifest.volume) {
            return Err(format!(
                "the source sent volume {} the move doesn't carry",
                manifest.volume
            ));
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
        let written = written.clone();
        let stop = stop.clone();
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
                    written.fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
                    Ok(bytes.to_vec())
                })
            };
            let cancelled = |_| stop.load(Ordering::Relaxed);
            crate::moves::volume::import(&manifest, id, epoch, &paths, fetch, cancelled)
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| error.to_string())??;
    }
    Ok(())
}

/// Make each of a move's imported volumes live on this node, after
/// activation. Done already is fine; a volume with no receipt is an error.
async fn switch_in(volumes_dir: &Path, order: &MoveOrder) -> Result<(), String> {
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
            if !crate::moves::volume::switch(&paths, order.id).map_err(|error| error.to_string())? {
                return Err(format!("no imported copy of {volume} for {}", order.id));
            }
            // So the next deploy takes it as provisioned, not as a new
            // volume to make over it (#657 step 2 review, S2-1).
            crate::grill::volume::record_moved_plain_volume(&live)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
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
            if paths.staged.exists() {
                std::fs::remove_dir_all(&paths.staged).map_err(|error| error.to_string())?;
            }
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
            if let Some(tomb) = crate::moves::volume::tombstone(&live, order.id, order.epoch)
                .map_err(|error| error.to_string())?
                && !tomb.exists()
            {
                return Err(format!("{} vanished", tomb.display()));
            }
        }
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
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
                Ok(Some(crate::grill::btrfs::VolumeBackend::Plain)) => {}
                Ok(Some(backend)) => {
                    return Some(format!(
                        "volume {volume} is a {backend:?} volume, and moves carry only plain \
                         directories so far"
                    ));
                }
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
fn once_more_on_error<T, E>(mut read: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    read().or_else(|_| {
        std::thread::sleep(std::time::Duration::from_millis(200));
        read()
    })
}

/// Why this node, as a target, can't import a move's volumes, if it can't.
async fn target_refusal(volumes_dir: &Path) -> Option<String> {
    let volumes_dir = volumes_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        crate::grill::btrfs::is_btrfs(&volumes_dir).then(|| {
            "its volumes directory is on Btrfs, and moves carry only plain directories so far"
                .to_string()
        })
    })
    .await
    .unwrap_or_else(|error| Some(format!("checking the volumes directory failed: {error}")))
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

    fn web(ordinal: u32) -> Replica {
        Replica {
            app: AppId::new("web", "default"),
            ordinal,
        }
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
            }],
            moves: NodeMoves {
                outgoing: phase
                    .map(|phase| MoveOrder {
                        id: MoveId(1),
                        volumes: Vec::new(),
                        peer: None,
                        replica: web(1),
                        epoch: 0,
                        phase,
                    })
                    .into_iter()
                    .collect(),
                incoming: vec![],
            },
            ..Default::default()
        }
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
    /// node polled the loser first, say. After `STALE_REBIND_AFTER` in a
    /// row the node follows that council, and `relish wtf` saw the problem
    /// meanwhile. A later recovery binds at once.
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

        for _ in 1..fence::STALE_REBIND_AFTER {
            let mut again = assigned(vec![0, 1], None);
            again.move_generation = "r:1:w:c".into();
            assert!(guard.admit(&mut again).await.is_err());
        }
        assert_eq!(
            fence::problem(node).map(|(problem, _)| problem),
            Some(fence::FenceProblem::StaleCouncil)
        );
        let mut followed = assigned(vec![0, 1], None);
        followed.move_generation = "r:1:w:c".into();
        guard.admit(&mut followed).await.unwrap();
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
        assert_eq!(guard.stale_answers, 0);
        assert_eq!(fence::problem(node), None);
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
            for _ in 0..fence::STALE_REBIND_AFTER * 2 {
                let mut lagging = assigned(vec![0, 1], None);
                lagging.move_generation = older.into();
                assert!(guard.admit(&mut lagging).await.is_err(), "{older}");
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
