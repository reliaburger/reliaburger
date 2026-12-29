//! What a source serves its frozen volumes from (#657 step 2).
//!
//! A source decides whether to serve a move's volumes from the move as the
//! leader last handed it out in its placement poll, not from its own copy of
//! the council's state: a node outside the council, or a learner lagging
//! behind, may not hold the record at all. The placement reconciler records
//! each pass's outgoing moves here, and the API reads them.
//!
//! The manifests a source builds mean hashing every byte of the volume,
//! which can take longer than any one request should. So the hashing is a
//! job of its own, one per move ([`manifest_job`]): the first target to ask
//! starts it, every later ask waits on the same job, and its manifests are
//! kept with the move, so the volume is hashed once. The job counts what it
//! has read ([`HashProgress`]); the source reports the counts to the leader,
//! which is how the leader tells a large volume from a stuck one (#3138).
//! A move that ends, or that the node no longer hears of, stops its job.
//!
//! Keyed by node name as well as move, because a test process runs several
//! nodes side by side.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use tokio::sync::watch;

use super::node::MoveOrder;
use super::types::{MoveId, VolumeTransport};
use super::volume::{Hashed, VolumeManifest};

/// How far a source's hashing of a move's volumes is. The hashing thread
/// counts; the reconciler and the API read.
#[derive(Default)]
pub struct HashProgress {
    bytes: AtomicU64,
    entries: AtomicU64,
    done: AtomicBool,
    stop: AtomicBool,
    /// When the job started, in milliseconds since the Unix epoch (#3175).
    started_at_unix_ms: u64,
    #[cfg(test)]
    gate: Option<HashGate>,
}

/// A test's hook into a node's hashing: called on the hashing thread after
/// each count, with the bytes and entries so far. `cfg(test)` only: the
/// crate's unit tests have it and no built binary does.
#[cfg(test)]
pub(crate) type HashGate = Arc<dyn Fn(u64, u64) + Send + Sync>;

impl HashProgress {
    /// Count what the hashing just did. `false` once the move no longer
    /// carries its volumes: the hashing stops.
    pub fn count(&self, hashed: Hashed) -> bool {
        match hashed {
            Hashed::Entry => self.entries.fetch_add(1, Ordering::Relaxed),
            Hashed::Bytes(read) => self.bytes.fetch_add(read, Ordering::Relaxed),
        };
        #[cfg(test)]
        if let Some(gate) = &self.gate {
            gate(
                self.bytes.load(Ordering::Relaxed),
                self.entries.load(Ordering::Relaxed),
            );
        }
        !self.stop.load(Ordering::Relaxed)
    }

    /// Bytes read, entries described, whether the manifests are built,
    /// and when the job started.
    pub fn counts(&self) -> HashCounts {
        HashCounts {
            bytes: self.bytes.load(Ordering::Relaxed),
            entries: self.entries.load(Ordering::Relaxed),
            done: self.done.load(Ordering::Relaxed),
            started_at_unix_ms: self.started_at_unix_ms,
        }
    }
}

/// How far a hashing job is, read at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HashCounts {
    /// Bytes read.
    pub bytes: u64,
    /// Files, directories and links described.
    pub entries: u64,
    /// Whether the manifests are built.
    pub done: bool,
    /// When the job started, in milliseconds since the Unix epoch: a job
    /// that starts again has a later one (#3175).
    pub started_at_unix_ms: u64,
}

/// Now, in milliseconds since the Unix epoch, and never the same twice in
/// one process: two attempts that start within a millisecond still tell
/// apart.
pub fn attempt_started_now() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default();
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(last.saturating_add(1));
        match LAST.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => last = actual,
        }
    }
}

/// What a hashing job ends with: the manifests, or why it couldn't build
/// them.
pub type Built = Result<Arc<Vec<VolumeManifest>>, String>;

/// The blocking thread that hashes a move's volumes
/// (`tokio::task::spawn_blocking`), and what it ends with.
pub type HashingThread = tokio::task::JoinHandle<Result<Vec<VolumeManifest>, String>>;

/// A move's hashing job: its progress, and its manifests once built.
#[derive(Clone)]
pub struct ManifestJob {
    progress: Arc<HashProgress>,
    built: watch::Receiver<Option<Built>>,
}

impl ManifestJob {
    /// How far the hashing is.
    pub fn progress(&self) -> &HashProgress {
        &self.progress
    }

    /// Wait for the job to end.
    pub async fn built(mut self) -> Built {
        match self.built.wait_for(Option::is_some).await {
            Ok(built) => built
                .clone()
                .unwrap_or_else(|| Err("the hashing ended with no answer".to_string())),
            Err(_) => Err("the hashing stopped before it finished".to_string()),
        }
    }
}

#[derive(Default)]
struct Served {
    order: Option<MoveOrder>,
    job: Option<ManifestJob>,
}

static SERVED: LazyLock<Mutex<BTreeMap<(String, MoveId), Served>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

// A `std::sync::Mutex` held only for map lookups and inserts, never across
// an `.await`: every caller is a short synchronous critical section.
fn served() -> std::sync::MutexGuard<'static, BTreeMap<(String, MoveId), Served>> {
    SERVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
static GATES: LazyLock<Mutex<BTreeMap<String, HashGate>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Test hook: call `gate` on `node`'s hashing thread after every count of
/// every hashing job the node starts from now on (`None` takes it away).
/// A test slows or holds a hash with it; nothing else sets one.
#[cfg(test)]
pub(crate) fn gate_hashing(node: &str, gate: Option<HashGate>) {
    // A short synchronous critical section, as for `SERVED`.
    let mut gates = GATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match gate {
        Some(gate) => gates.insert(node.to_string(), gate),
        None => gates.remove(node),
    };
}

/// Whether a move in `order`'s phase may still have its volumes fetched:
/// before activation, and not ended.
fn carrying(order: &MoveOrder) -> bool {
    !order.phase.activated() && !order.phase.is_finished()
}

/// Record the moves `node` is the source of, as its latest poll gave them.
/// Moves no longer listed are forgotten, with their manifests, and so are
/// the manifests of a move that has activated or ended; a hashing still
/// running for one of those stops.
pub fn record_outgoing(node: &str, outgoing: &[MoveOrder]) {
    let mut served = served();
    served.retain(|(owner, id), served| {
        let keep = owner != node || outgoing.iter().any(|order| order.id == *id);
        if !keep && let Some(job) = &served.job {
            job.progress.stop.store(true, Ordering::Relaxed);
        }
        keep
    });
    for order in outgoing {
        let served = served.entry((node.to_string(), order.id)).or_default();
        if !carrying(order)
            && let Some(job) = served.job.take()
        {
            job.progress.stop.store(true, Ordering::Relaxed);
        }
        served.order = Some(order.clone());
    }
}

/// The move `node` is the source of, as the leader last handed it out.
pub fn outgoing(node: &str, id: MoveId) -> Option<MoveOrder> {
    served()
        .get(&(node.to_string(), id))
        .and_then(|served| served.order.clone())
}

/// The job hashing the volumes of the move `node` is the source of: the one
/// already running or finished, or a new one, which `start` starts on a
/// blocking thread, counting into the progress it is handed. `None` when
/// the node doesn't list the move. Must be called from the Tokio runtime.
///
/// The job belongs to the move, not to the request that started it: a
/// target that stops waiting and asks again finds the same job. A job that
/// fails is forgotten, so the next ask tries again.
pub fn manifest_job(
    node: &str,
    id: MoveId,
    start: impl FnOnce(Arc<HashProgress>) -> HashingThread,
) -> Option<ManifestJob> {
    let key = (node.to_string(), id);
    let mut served = served();
    let entry = served.get_mut(&key)?;
    if let Some(job) = &entry.job {
        return Some(job.clone());
    }
    #[cfg(test)]
    let progress = Arc::new(HashProgress {
        gate: GATES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(node)
            .cloned(),
        started_at_unix_ms: attempt_started_now(),
        ..HashProgress::default()
    });
    #[cfg(not(test))]
    let progress = Arc::new(HashProgress {
        started_at_unix_ms: attempt_started_now(),
        ..HashProgress::default()
    });
    let (tx, built) = watch::channel(None);
    let job = ManifestJob {
        progress: progress.clone(),
        built,
    };
    entry.job = Some(job.clone());
    let hashing = start(progress.clone());
    tokio::spawn(async move {
        let built = hashing
            .await
            .map_err(|error| error.to_string())
            .and_then(|built| built)
            .map(Arc::new);
        match &built {
            Ok(_) => progress.done.store(true, Ordering::Relaxed),
            Err(_) => forget_job(&key, &progress),
        }
        // Nobody may be waiting any more; the manifests stay with the job.
        let _ = tx.send(Some(built));
    });
    Some(job)
}

/// Forget the job counting into `progress`, if the move still has it.
fn forget_job(key: &(String, MoveId), progress: &Arc<HashProgress>) {
    if let Some(entry) = served().get_mut(key)
        && entry
            .job
            .as_ref()
            .is_some_and(|job| Arc::ptr_eq(&job.progress, progress))
    {
        entry.job = None;
    }
}

/// How far `node`'s hashing for the move is, once a target has asked for
/// its manifests.
pub fn hashing(node: &str, id: MoveId) -> Option<HashCounts> {
    served()
        .get(&(node.to_string(), id))
        .and_then(|served| served.job.as_ref())
        .map(|job| job.progress.counts())
}

/// Volumes as `(namespace, app, mount path)`.
type OwedVolumes = BTreeSet<(String, String, String)>;

/// The volumes, as `(namespace, app, mount path)`, each node's latest poll
/// says a move still owes a switch-in for (#657 step 2 review round 2,
/// R2S-2): the volume layer refuses to make one of these empty while its
/// moved copy waits staged beside it, and treats any other staging as left
/// over.
static OWED: LazyLock<Mutex<BTreeMap<String, OwedVolumes>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn owed() -> std::sync::MutexGuard<'static, BTreeMap<String, OwedVolumes>> {
    // Short synchronous critical sections only, as for `SERVED`.
    OWED.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Record the volumes `node`'s latest poll owes a switch-in for, replacing
/// what it recorded before.
pub fn record_switches_owed<'a>(
    node: &str,
    volumes: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
) {
    let volumes: BTreeSet<_> = volumes
        .into_iter()
        .map(|(namespace, app, volume)| {
            (namespace.to_string(), app.to_string(), volume.to_string())
        })
        .collect();
    let mut owed = owed();
    if volumes.is_empty() {
        owed.remove(node);
    } else {
        owed.insert(node.to_string(), volumes);
    }
}

/// The apps on each node whose moved or failed-over volumes aren't live
/// there yet: the switch-in, or a failover's activation, hasn't finished
/// (review of #3292, M2). Whatever is at such an app's live path isn't the
/// app's volume, so the node takes no standby cut of it.
type NotLiveApps = BTreeMap<String, BTreeSet<(String, String)>>;

static NOT_LIVE: LazyLock<Mutex<NotLiveApps>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn not_live_apps() -> std::sync::MutexGuard<'static, NotLiveApps> {
    // Short synchronous critical sections only, as for `SERVED`.
    NOT_LIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Record the apps (namespace, name) whose incoming volumes aren't live on
/// `node` after its latest pass, replacing what it recorded before.
pub fn record_not_live(node: &str, apps: BTreeSet<(String, String)>) {
    let mut recorded = not_live_apps();
    if apps.is_empty() {
        recorded.remove(node);
    } else {
        recorded.insert(node.to_string(), apps);
    }
}

/// Whether `node`'s latest pass left `namespace/app`'s incoming volumes
/// not yet live.
pub fn not_live(node: &str, namespace: &str, app: &str) -> bool {
    not_live_apps()
        .get(node)
        .is_some_and(|apps| apps.contains(&(namespace.to_string(), app.to_string())))
}

/// The volumes an incoming order owes a switch-in for: every volume of a
/// move this node is the target of, unless the move was cancelled.
pub fn switches_owed_by(incoming: &[MoveOrder]) -> Vec<(&str, &str, &str)> {
    incoming
        .iter()
        .filter(|order| order.phase != super::types::MovePhase::Cancelled)
        .flat_map(|order| {
            order.volumes.iter().map(move |volume| {
                (
                    order.replica.app.namespace.as_str(),
                    order.replica.app.name.as_str(),
                    volume.as_str(),
                )
            })
        })
        .collect()
}

/// Whether a node's latest poll owes a switch-in for this volume.
pub fn switch_owed(namespace: &str, app: &str, volume: &str) -> bool {
    let key = (namespace.to_string(), app.to_string(), volume.to_string());
    owed().values().any(|volumes| volumes.contains(&key))
}

/// This node's rule for moving volumes on a cluster without node
/// certificates, from `[security] allow_insecure_volume_transfer`. Bun hands
/// it to the API as an `axum::Extension`; an API without one refuses, as
/// the default config does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VolumeTransferPolicy {
    /// Move volumes between nodes that can't prove who they are
    /// (development only).
    pub allow_insecure: bool,
}

impl VolumeTransferPolicy {
    /// How a target would pull a moved replica's volumes on a cluster whose
    /// node-to-node traffic is `https` (node certificates) or not.
    pub fn transport(policy: Option<&Self>, https: bool) -> VolumeTransport {
        match (https, policy.is_some_and(|policy| policy.allow_insecure)) {
            (true, _) => VolumeTransport::NodeCertificates,
            (false, true) => VolumeTransport::InsecureOptIn,
            (false, false) => VolumeTransport::Unauthenticated,
        }
    }

    /// Whether a source may serve a volume to a peer that showed no node
    /// certificate.
    pub fn serves_unidentified(policy: Option<&Self>, https: bool) -> bool {
        VolumeTransferPolicy::transport(policy, https) == VolumeTransport::InsecureOptIn
    }
}

static POLICIES: LazyLock<Mutex<BTreeMap<String, VolumeTransferPolicy>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Set `node`'s volume transfer policy, from its node config, for its
/// placement reconciler (Bun does this once at start).
pub fn set_transfer_policy(node: &str, policy: VolumeTransferPolicy) {
    POLICIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(node.to_string(), policy);
}

/// `node`'s volume transfer policy; refusing if none was set.
pub fn transfer_policy(node: &str) -> VolumeTransferPolicy {
    POLICIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(node)
        .copied()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::meat::NodeId;
    use crate::meat::types::AppId;
    use crate::moves::types::{MovePhase, Replica};
    use std::time::Duration;

    fn order(id: u64, phase: MovePhase) -> MoveOrder {
        MoveOrder {
            id: MoveId(id),
            replica: Replica {
                app: AppId::new("db", "default"),
                ordinal: 0,
            },
            epoch: 0,
            phase,
            volumes: vec!["/data".into()],
            peer: Some(NodeId("b".into())),
            sized: false,
            failover_cut: None,
            restore: None,
        }
    }

    /// A hashing that reads a megabyte at a time until the test lets it
    /// end, or the job is told to stop.
    fn held(release: Arc<AtomicBool>) -> impl FnOnce(Arc<HashProgress>) -> HashingThread {
        move |progress| {
            tokio::task::spawn_blocking(move || {
                while !release.load(Ordering::Relaxed) {
                    if !progress.count(Hashed::Bytes(1 << 20)) {
                        return Err("stopped".to_string());
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(Vec::new())
            })
        }
    }

    /// A hashing that ends at once with `built`.
    fn ending(
        built: Result<Vec<VolumeManifest>, String>,
    ) -> impl FnOnce(Arc<HashProgress>) -> HashingThread {
        move |_| tokio::task::spawn_blocking(move || built)
    }

    async fn until(what: &str, mut holds: impl FnMut() -> bool) {
        for _ in 0..2_000 {
            if holds() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("never: {what}");
    }

    /// #3138 review, F1: the hashing belongs to the move, not to the
    /// request that started it. However often the target asks, the volume
    /// is hashed once, every ask gets the same manifests, and the node can
    /// say how far the hashing is while it runs.
    #[tokio::test]
    async fn a_moves_volumes_are_hashed_once_however_often_the_target_asks() {
        let node = "job-once";
        record_outgoing(node, &[order(1, MovePhase::SourceFenced)]);
        assert_eq!(hashing(node, MoveId(1)), None, "nobody has asked yet");
        let release = Arc::new(AtomicBool::new(false));
        let first = manifest_job(node, MoveId(1), held(release.clone())).unwrap();
        let again = manifest_job(
            node,
            MoveId(1),
            ending(Err("a second ask hashed the volume again".to_string())),
        )
        .unwrap();
        until("the hashing counts", || {
            hashing(node, MoveId(1)).is_some_and(|counts| counts.bytes > 0 && !counts.done)
        })
        .await;
        // The next poll lists the move again: the job goes on.
        record_outgoing(node, &[order(1, MovePhase::SourceFenced)]);
        release.store(true, Ordering::Relaxed);
        let built = first.built().await.unwrap();
        assert!(Arc::ptr_eq(&built, &again.built().await.unwrap()));
        let HashCounts { bytes, done, .. } = hashing(node, MoveId(1)).unwrap();
        assert!(done && bytes > 0);
        let later = manifest_job(node, MoveId(1), ending(Err("hashed again".to_string()))).unwrap();
        assert!(Arc::ptr_eq(&built, &later.built().await.unwrap()));
        assert!(
            manifest_job("job-other", MoveId(1), ending(Ok(Vec::new()))).is_none(),
            "a node hashes only for a move it lists"
        );
        record_outgoing(node, &[]);
    }

    /// A move that is cancelled (the source no longer hears of it) or that
    /// has activated stops its hashing: the replica may be running on the
    /// volume again, and nobody will fetch the manifests.
    #[tokio::test]
    async fn a_move_that_ends_stops_its_hashing() {
        let node = "job-ends";
        let never = Arc::new(AtomicBool::new(false));
        for ended in [
            Vec::new(),
            vec![order(2, MovePhase::ActivationAuthorised)],
            vec![order(2, MovePhase::RecoveryRequired)],
        ] {
            record_outgoing(node, &[order(2, MovePhase::SourceFenced)]);
            let job = manifest_job(node, MoveId(2), held(never.clone())).unwrap();
            until("the hashing counts", || {
                hashing(node, MoveId(2)).is_some_and(|counts| counts.bytes > 0)
            })
            .await;
            record_outgoing(node, &ended);
            assert_eq!(hashing(node, MoveId(2)), None, "{ended:?}");
            let stopped = tokio::time::timeout(Duration::from_secs(10), job.built()).await;
            assert_eq!(stopped.unwrap().unwrap_err(), "stopped", "{ended:?}");
        }
        record_outgoing(node, &[]);
    }

    /// A hashing that fails isn't kept: the next ask tries again.
    #[tokio::test]
    async fn a_hashing_that_fails_is_tried_again_at_the_next_ask() {
        let node = "job-fails";
        record_outgoing(node, &[order(3, MovePhase::SourceFenced)]);
        let failed =
            manifest_job(node, MoveId(3), ending(Err("the disk said no".to_string()))).unwrap();
        let first_start = failed.progress().counts().started_at_unix_ms;
        assert_eq!(failed.built().await.unwrap_err(), "the disk said no");
        assert_eq!(hashing(node, MoveId(3)), None);
        let retried = manifest_job(node, MoveId(3), |progress| {
            tokio::task::spawn_blocking(move || {
                progress.count(Hashed::Entry);
                Ok(Vec::new())
            })
        });
        assert!(retried.unwrap().built().await.is_ok());
        let counts = hashing(node, MoveId(3)).unwrap();
        assert_eq!((counts.bytes, counts.entries, counts.done), (0, 1, true));
        assert!(
            counts.started_at_unix_ms > first_start,
            "the retry is a new attempt, which the leader tells by its later start (#3175)"
        );
        record_outgoing(node, &[]);
    }

    #[test]
    fn a_switch_is_owed_only_while_a_node_lists_it() {
        record_switches_owed("owed-a", [("default", "db", "/data")]);
        record_switches_owed("owed-b", [("default", "web", "/cache")]);
        assert!(switch_owed("default", "db", "/data"));
        assert!(switch_owed("default", "web", "/cache"));
        assert!(!switch_owed("default", "db", "/other"));
        record_switches_owed("owed-a", std::iter::empty::<(&str, &str, &str)>());
        assert!(
            !switch_owed("default", "db", "/data"),
            "the next poll forgets it"
        );
        assert!(
            switch_owed("default", "web", "/cache"),
            "another node's stays"
        );
    }

    /// Review of #3292, M2: a node remembers which apps' volumes aren't
    /// live yet, per node, until its next pass says otherwise.
    #[test]
    fn an_app_whose_volume_is_not_live_is_recorded_per_node() {
        let db = ("default".to_string(), "db".to_string());
        record_not_live("live-a", BTreeSet::from([db.clone()]));
        assert!(not_live("live-a", "default", "db"));
        assert!(!not_live("live-b", "default", "db"));
        assert!(!not_live("live-a", "default", "web"));
        record_not_live("live-a", BTreeSet::new());
        assert!(!not_live("live-a", "default", "db"));
    }

    #[test]
    fn node_certificates_decide_unless_absent_and_opted_in() {
        let on = VolumeTransferPolicy {
            allow_insecure: true,
        };
        let off = VolumeTransferPolicy::default();
        let cases = [
            (None, true, VolumeTransport::NodeCertificates),
            (Some(&on), true, VolumeTransport::NodeCertificates),
            (None, false, VolumeTransport::Unauthenticated),
            (Some(&off), false, VolumeTransport::Unauthenticated),
            (Some(&on), false, VolumeTransport::InsecureOptIn),
        ];
        for (policy, https, transport) in cases {
            assert_eq!(VolumeTransferPolicy::transport(policy, https), transport);
        }
        assert!(VolumeTransferPolicy::serves_unidentified(Some(&on), false));
        assert!(!VolumeTransferPolicy::serves_unidentified(None, false));
        assert!(
            !VolumeTransferPolicy::serves_unidentified(Some(&on), true),
            "on a TLS cluster a peer always shows its certificate"
        );
    }
}
