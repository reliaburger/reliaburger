//! The last snapshot of a stopped app's volumes (#3367).
//!
//! When an app is stopped where it lives, by `relish stop` or by a forced
//! drain, the schedule stops taking its volumes, and what it wrote since the
//! sweep before is on one disk only. So the placement reconciler, which knows
//! when the replica has stopped, takes one last snapshot, and the schedule
//! uploads it at once.
//!
//! A snapshot can fail: a full disk, a Btrfs error. The reconciler keeps the
//! app on its books and tries again, a bounded number of times
//! ([`LastSnapshots`]). It asks the leader before each try, so an app that
//! has started again or gone elsewhere is never tried.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::bun::snapshot_worker::TickReport;
use crate::grill::snapshot::{SnapshotError, SnapshotManager};
use crate::grill::volume::VolumeManager;
use crate::meat::types::AppId;

/// How many times a node tries an app's last snapshot before it gives up and
/// records an event.
pub const LAST_SNAPSHOT_TRIES: u32 = 5;

/// The detail that marks a `stop` event as one about a last snapshot the
/// node gave up on; its value is `failed`.
pub const EVENT_DETAIL: &str = "last_snapshot";

/// How long the node waits between two tries, and before it asks again about
/// an app a move holds.
const RETRY_EVERY: Duration = Duration::from_secs(60);

/// Snapshots one volume of an app. Production calls Btrfs; tests fail on
/// purpose.
type SnapshotVolume =
    Arc<dyn Fn(&Path, &AppId, &str, SystemTime) -> Result<(), SnapshotError> + Send + Sync>;

/// The volumes a try couldn't snapshot and another try might, with why.
type Failed = BTreeMap<String, String>;

/// Takes last snapshots on one node. It doesn't wait for the schedule, which
/// may be an hour into an upload, but hands each report to it to log and
/// upload.
#[derive(Clone)]
pub struct FinalSnapshots {
    volumes_dir: PathBuf,
    taken: mpsc::UnboundedSender<TickReport>,
    snapshot: SnapshotVolume,
    retry_every: Duration,
}

/// Each cluster node's, by node name, once its schedule runs: a node with no
/// schedule takes no last snapshot either.
static FINAL_SNAPSHOTS: LazyLock<Mutex<BTreeMap<String, FinalSnapshots>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// `node`'s [`FinalSnapshots`], if it has a snapshot schedule.
pub fn final_snapshots(node: &str) -> Option<FinalSnapshots> {
    // One map operation under the lock, never across an `.await`.
    FINAL_SNAPSHOTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(node)
        .cloned()
}

impl FinalSnapshots {
    /// Give `node` last snapshots of the volumes in `volumes_dir`; each
    /// one's report comes out of the receiver.
    pub fn register(node: &str, volumes_dir: PathBuf) -> mpsc::UnboundedReceiver<TickReport> {
        let snapshot = |dir: &Path, app: &AppId, volume: &str, now| {
            SnapshotManager::new(dir)
                .create(&app.namespace, &app.name, volume, None, now)
                .map(|_| ())
        };
        Self::register_with(node, volumes_dir, Arc::new(snapshot), RETRY_EVERY)
    }

    /// [`register`](Self::register), with what takes a snapshot and how long
    /// to wait between tries.
    pub(crate) fn register_with(
        node: &str,
        volumes_dir: PathBuf,
        snapshot: SnapshotVolume,
        retry_every: Duration,
    ) -> mpsc::UnboundedReceiver<TickReport> {
        let (taken, reports) = mpsc::unbounded_channel();
        let snapshots = FinalSnapshots {
            volumes_dir,
            taken,
            snapshot,
            retry_every,
        };
        FINAL_SNAPSHOTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(node.to_string(), snapshots);
        reports
    }

    /// Whether this node holds a volume of `app`'s.
    pub async fn has_volumes(&self, app: &AppId) -> bool {
        let (dir, app) = (self.volumes_dir.clone(), app.clone());
        tokio::task::spawn_blocking(move || {
            !VolumeManager::new(&dir)
                .own_volumes(&app.namespace, &app.name)
                .is_empty()
        })
        .await
        .unwrap_or(false)
    }

    /// Start a snapshot of `app`'s own volumes, or of those in `only`. It
    /// runs to its end and reports to the schedule whether or not anyone
    /// waits for it.
    fn start(&self, app: &AppId, only: Option<BTreeSet<String>>) -> JoinHandle<Failed> {
        let (this, app) = (self.clone(), app.clone());
        tokio::task::spawn_blocking(move || {
            let now = SystemTime::now();
            let mut report = TickReport::default();
            let mut failed = Failed::new();
            let mut volumes =
                VolumeManager::new(&this.volumes_dir).own_volumes(&app.namespace, &app.name);
            volumes.retain(|volume| only.as_ref().is_none_or(|only| only.contains(volume)));
            for volume in volumes {
                match (this.snapshot)(&this.volumes_dir, &app, &volume, now) {
                    Ok(()) => report.created += 1,
                    Err(error) => {
                        report.errors.push(format!(
                            "last snapshot of {}/{}{volume}: {error}",
                            app.namespace, app.name
                        ));
                        // A volume that isn't on Btrfs never will be: every
                        // sweep says so, and no other try can do better.
                        if !matches!(error, SnapshotError::UnsupportedFilesystem { .. }) {
                            failed.insert(volume, error.to_string());
                        }
                    }
                }
            }
            // The schedule has ended only when Bun is shutting down.
            let _ = this.taken.send(report);
            failed
        })
    }
}

/// What became of one try.
#[derive(Debug, PartialEq, Eq)]
pub enum Attempt {
    /// Every volume that can be snapshotted has been.
    Done,
    /// It failed, for this reason, and is due again later.
    Again(String),
    /// It failed for the last time, for this reason.
    GaveUp(String),
}

/// The apps that have stopped on a node and still wait for their last
/// snapshot. In memory: the reconciler's checkpoint keeps such an app, so a
/// Bun that restarts comes back to it, with its tries counted afresh.
#[derive(Default)]
pub struct LastSnapshots {
    waiting: BTreeMap<AppId, Waiting>,
}

/// One app's place in [`LastSnapshots`].
struct Waiting {
    /// When to ask the leader, and maybe try, again.
    due: Instant,
    /// How many tries have failed.
    tries: u32,
    /// The volumes still to snapshot; `None` before a try has said.
    left: Option<BTreeSet<String>>,
    /// A try that outlasted the reconciler's patience and still runs.
    running: Option<JoinHandle<Failed>>,
}

impl LastSnapshots {
    /// Whether `app` waits, and isn't due yet.
    pub fn waits(&self, app: &AppId) -> bool {
        self.waiting
            .get(app)
            .is_some_and(|waiting| waiting.due > Instant::now())
    }

    /// Forget `app`: it's placed here again, or owes no snapshot. A try that
    /// still runs finishes by itself.
    pub fn forget(&mut self, app: &AppId) {
        self.waiting.remove(app);
    }

    /// Ask about `app` again later, because a move holds its copy. Returns
    /// whether that's news.
    pub fn hold(&mut self, snapshots: &FinalSnapshots, app: &AppId) -> bool {
        let due = Instant::now() + snapshots.retry_every;
        match self.waiting.get_mut(app) {
            Some(waiting) => {
                waiting.due = due;
                false
            }
            None => {
                let held = Waiting {
                    due,
                    tries: 0,
                    left: None,
                    running: None,
                };
                self.waiting.insert(app.clone(), held);
                true
            }
        }
    }

    /// Try `app`'s last snapshot, waiting at most `patience` for it.
    pub async fn attempt(
        &mut self,
        snapshots: &FinalSnapshots,
        app: &AppId,
        patience: Duration,
    ) -> Attempt {
        let mut waiting = self.waiting.remove(app).unwrap_or(Waiting {
            due: Instant::now(),
            tries: 0,
            left: None,
            running: None,
        });
        // One still running from an earlier try has had its wait already.
        let (mut running, patience) = match waiting.running.take() {
            Some(running) => (running, Duration::ZERO),
            None => (snapshots.start(app, waiting.left.clone()), patience),
        };
        let error = match tokio::time::timeout(patience, &mut running).await {
            Ok(Ok(failed)) if failed.is_empty() => return Attempt::Done,
            Ok(Ok(failed)) => {
                let error = failed
                    .iter()
                    .map(|(volume, error)| format!("{volume}: {error}"))
                    .collect::<Vec<_>>()
                    .join("; ");
                waiting.left = Some(failed.into_keys().collect());
                error
            }
            Ok(Err(_)) => "the snapshot task panicked".to_string(),
            Err(_) => {
                waiting.running = Some(running);
                "it is still running".to_string()
            }
        };
        waiting.tries += 1;
        if waiting.tries >= LAST_SNAPSHOT_TRIES {
            return Attempt::GaveUp(error);
        }
        waiting.due = Instant::now() + snapshots.retry_every;
        self.waiting.insert(app.clone(), waiting);
        Attempt::Again(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    const PATIENCE: Duration = Duration::from_secs(60);

    fn db() -> AppId {
        AppId::new("db", "default")
    }

    /// `node`'s last snapshots of `db`'s volumes at `paths`, taken by
    /// `snapshot`, which is given the volume.
    fn snapshots(
        node: &str,
        dir: &Path,
        paths: &[&str],
        snapshot: impl Fn(&str) -> Result<(), SnapshotError> + Send + Sync + 'static,
    ) -> (FinalSnapshots, mpsc::UnboundedReceiver<TickReport>) {
        for path in paths {
            VolumeManager::new(dir)
                .create_managed_volume("default", "db", Path::new(path), None)
                .unwrap();
        }
        let reports = FinalSnapshots::register_with(
            node,
            dir.to_path_buf(),
            Arc::new(move |_, _, volume, _| snapshot(volume)),
            Duration::from_millis(1),
        );
        (final_snapshots(node).unwrap(), reports)
    }

    fn full() -> SnapshotError {
        SnapshotError::Btrfs("No space left on device".into())
    }

    /// A second snapshot of a volume that has one would be a second last
    /// snapshot, and use the space the other needs.
    #[tokio::test]
    async fn only_the_volumes_that_failed_are_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let taken = Arc::new(Mutex::new(Vec::new()));
        let seen = taken.clone();
        let (snapshots, _reports) = snapshots(
            "last-snapshot-volumes",
            dir.path(),
            &["/data", "/wal"],
            move |volume| {
                let mut seen = seen.lock().unwrap();
                seen.push(volume.to_string());
                // /wal fails once.
                if volume == "/wal" && seen.iter().filter(|v| *v == "/wal").count() == 1 {
                    return Err(full());
                }
                Ok(())
            },
        );
        let mut last = LastSnapshots::default();
        let first = last.attempt(&snapshots, &db(), PATIENCE).await;
        assert!(
            matches!(&first, Attempt::Again(why) if why.contains("/wal") && why.contains("No space")),
            "{first:?}"
        );
        let second = last.attempt(&snapshots, &db(), PATIENCE).await;
        assert_eq!(second, Attempt::Done);
        let mut taken = taken.lock().unwrap().clone();
        taken.sort();
        assert_eq!(taken, ["/data", "/wal", "/wal"]);
        assert!(!last.waits(&db()));
    }

    /// A volume that isn't on Btrfs can't ever be snapshotted: every sweep
    /// logs that, and it isn't worth four more tries or a warning.
    #[tokio::test]
    async fn a_volume_no_snapshot_can_take_is_tried_once() {
        let dir = tempfile::tempdir().unwrap();
        let (snapshots, mut reports) =
            snapshots("last-snapshot-plain", dir.path(), &["/data"], |volume| {
                Err(SnapshotError::UnsupportedFilesystem {
                    namespace: "default".into(),
                    app: "db".into(),
                    volume: volume.into(),
                })
            });
        let tried = LastSnapshots::default()
            .attempt(&snapshots, &db(), PATIENCE)
            .await;
        assert_eq!(tried, Attempt::Done);
        assert_eq!(reports.recv().await.unwrap().errors.len(), 1);
    }

    /// A disk that takes minutes holds up the other apps' retirements once,
    /// and never has two snapshots of a volume running at the same time.
    #[tokio::test]
    async fn a_snapshot_that_outlasts_the_wait_is_not_started_twice() {
        let dir = tempfile::tempdir().unwrap();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Mutex::new(held);
        let started = Arc::new(AtomicUsize::new(0));
        let counted = started.clone();
        let (snapshots, mut reports) =
            snapshots("last-snapshot-slow", dir.path(), &["/data"], move |_| {
                counted.fetch_add(1, SeqCst);
                let _ = held.lock().unwrap().recv();
                Ok(())
            });
        let mut last = LastSnapshots::default();
        for _ in 0..2 {
            let tried = last
                .attempt(&snapshots, &db(), Duration::from_millis(50))
                .await;
            assert!(
                matches!(&tried, Attempt::Again(why) if why.contains("still running")),
                "{tried:?}"
            );
        }
        release.send(()).unwrap();
        assert_eq!(reports.recv().await.unwrap().created, 1);
        let tried = last.attempt(&snapshots, &db(), PATIENCE).await;
        assert_eq!(tried, Attempt::Done);
        assert_eq!(started.load(SeqCst), 1);
    }
}
