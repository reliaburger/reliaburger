//! Which apps' volumes a node's snapshot sweep may take (#3367).
//!
//! A scheduled snapshot is a claim: "this was the app's data at this
//! moment". Only the app's home can make it. A home cut off from the
//! cluster used to keep its schedule after the leader had failed the app
//! over, and to upload those archives once its link was back: copies of a
//! volume nobody wrote to any more, newer by the clock than the new home's
//! first archive, which a restore with no `--archive` then took.
//!
//! So on a cluster node a sweep snapshots an app only while the council
//! places it here, as of the leader's last answer, and an app with a
//! standby only while this node also holds its writer lease. The lease is
//! what decides: a cut-off home hears nothing from the leader, so its view
//! of the placement goes stale, but its lease runs out 40–60 s after the
//! cut, before the leader may fail the app over. A Bun with no council has
//! no one to ask, and snapshots every volume it holds.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{LazyLock, Mutex, PoisonError};

use crate::bun::diagnostics::DesiredAppEvidence;
use crate::meat::types::AppId;
use crate::moves::writer_lease::LeaseBook;

/// How an app placed on a node is protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protection {
    /// It has a standby: its home writes, and snapshots, only under the
    /// app's writer lease.
    Standby,
    /// No standby: the placement alone says the node is its home.
    Plain,
}

/// The apps the leader's last answer placed on a node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlacedApps {
    apps: BTreeMap<AppId, Protection>,
}

impl PlacedApps {
    /// Note that `app` is placed here, protected as `protection`.
    pub fn insert(&mut self, app: AppId, protection: Protection) {
        self.apps.insert(app, protection);
    }

    /// How `app` is protected, if it's placed here.
    pub fn protection(&self, app: &AppId) -> Option<Protection> {
        self.apps.get(app).copied()
    }
}

/// Each node's latest placement, by node name, for its snapshot sweep. A
/// process can run several nodes (the cluster tests do), so it's keyed by
/// node, as the move transfer policy is.
static PLACED: LazyLock<Mutex<BTreeMap<String, PlacedApps>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Record what the leader's latest answer places on `node`. The placement
/// reconciler calls it after every poll it acts on.
pub fn note_placed(node: &str, placed: PlacedApps) {
    // A plain insert or clone under the lock, never across an `.await`;
    // a panic can't leave the map half-changed.
    PLACED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(node.to_string(), placed);
}

/// Take out of `node`'s placement every app `fresh`, a newer answer, no
/// longer places there. The reconciler calls it with an answer it reads
/// while a deploy runs, which can take minutes. It adds nothing: an app a
/// move brings here isn't to be snapshotted until its copy is switched in,
/// which the reconciler sees to only between deploys.
pub fn note_withdrawn(node: &str, fresh: &PlacedApps) {
    let mut nodes = PLACED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(placed) = nodes.get_mut(node) {
        placed.apps.retain(|app, _| fresh.apps.contains_key(app));
    }
}

/// What the leader's latest answer placed on `node`; `None` before this
/// Bun process has had one.
pub fn placed_on(node: &str) -> Option<PlacedApps> {
    PLACED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(node)
        .cloned()
}

/// What a node owes the volumes of an app whose replica has just stopped
/// there and isn't placed there any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastSnapshot {
    /// One last snapshot: the app was stopped with this node as its home,
    /// by `relish stop` or by a forced drain, and nothing has written to its
    /// volumes since, here or elsewhere.
    Due,
    /// Nothing: the app moved on, is coming back, or was deleted.
    NotDue,
    /// It isn't settled yet: a move, a failover or a restore holds this
    /// node's copy. If it's cancelled the data stays here.
    AfterMove,
}

/// Whether `node` takes one last snapshot of `app`'s volumes (#3367).
/// `apps` must be the leader's answer after the replica stopped. That's what
/// stands in for the writer lease, which a stopped app no longer has: a
/// cut-off home can't get the answer, and one that is back after a move, a
/// failover or a restore isn't among the homes in it.
///
/// A deleted app isn't in the answer, and neither is where it last lived,
/// so its copy here could be an old one: no. Nor is a daemon set's or an
/// app's whose last home was decommissioned, which have no home to compare.
pub fn last_snapshot(apps: &[DesiredAppEvidence], node: &str, app: &AppId) -> LastSnapshot {
    let is_here = |nodes: &[String]| nodes.iter().any(|name| name == node);
    let Some(row) = apps
        .iter()
        .find(|row| row.app == app.name && row.namespace == app.namespace)
    else {
        return LastSnapshot::NotDue;
    };
    if is_here(&row.moving_copies) {
        return LastSnapshot::AfterMove;
    }
    let stopped_here =
        is_here(&row.force_stopped_on) || (row.stopped && is_here(&row.volume_homes));
    if stopped_here && !row.placements.contains_key(node) {
        LastSnapshot::Due
    } else {
        LastSnapshot::NotDue
    }
}

/// Which apps a sweep may snapshot.
#[derive(Debug, Clone, Copy)]
pub enum SnapshotScope<'a> {
    /// Every volume on the node: a Bun with no council, whose apps are its
    /// own.
    Everything,
    /// A cluster node's: an app the leader's last answer places here, and
    /// an app with a standby only while `leases` holds its writer lease at
    /// boot-clock time `now_ns`.
    Placed {
        /// The leader's last answer; `None` before Bun has had one.
        placed: Option<&'a PlacedApps>,
        /// This Bun's writer leases.
        leases: &'a LeaseBook,
        /// Now, on the boot clock the leases are counted on.
        now_ns: u64,
    },
}

/// Why a sweep left an app's volumes alone.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SkipReason {
    /// Bun hasn't heard from the leader since it started.
    #[error("this node hasn't had a placement from the leader since Bun started")]
    NoPlacementYet,
    /// The leader's last answer places the app elsewhere.
    #[error("the leader doesn't place it on this node")]
    NotPlacedHere,
    /// It has a standby, and this node holds no writer lease for it.
    #[error("it has a standby, and this node holds no writer lease for it")]
    NoWriterLease,
}

impl SkipReason {
    /// Whether it can pass while the node is still the app's home: the
    /// leader was out of reach, so the sweep is worth another try soon.
    pub fn may_pass(&self) -> bool {
        match self {
            SkipReason::NoPlacementYet | SkipReason::NoWriterLease => true,
            SkipReason::NotPlacedHere => false,
        }
    }
}

impl SnapshotScope<'_> {
    /// Whether the sweep may snapshot `app`'s volumes, and if not, why.
    pub fn check(&self, app: &AppId) -> Result<(), SkipReason> {
        self.settle().check(app)
    }

    /// Every verdict this scope gives, taken now: an owned value a sweep's
    /// blocking task can carry, which doesn't change under it.
    pub fn settle(&self) -> SettledScope {
        let SnapshotScope::Placed {
            placed,
            leases,
            now_ns,
        } = self
        else {
            return SettledScope::Everything;
        };
        let Some(placed) = placed else {
            return SettledScope::NoPlacementYet;
        };
        SettledScope::Placed(
            placed
                .apps
                .iter()
                .map(|(app, protection)| {
                    let verdict = match protection {
                        Protection::Plain => Ok(()),
                        Protection::Standby if leases.leases_app(app, *now_ns) => Ok(()),
                        Protection::Standby => Err(SkipReason::NoWriterLease),
                    };
                    (app.clone(), verdict)
                })
                .collect(),
        )
    }
}

/// A [`SnapshotScope`]'s verdicts at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettledScope {
    /// Every app may be snapshotted.
    Everything,
    /// None may: Bun hasn't heard from the leader.
    NoPlacementYet,
    /// The apps placed here, each with its verdict; any other isn't.
    Placed(BTreeMap<AppId, Result<(), SkipReason>>),
}

impl SettledScope {
    /// Whether the sweep may snapshot `app`'s volumes, and if not, why.
    pub fn check(&self, app: &AppId) -> Result<(), SkipReason> {
        match self {
            SettledScope::Everything => Ok(()),
            SettledScope::NoPlacementYet => Err(SkipReason::NoPlacementYet),
            SettledScope::Placed(verdicts) => verdicts
                .get(app)
                .cloned()
                .unwrap_or(Err(SkipReason::NotPlacedHere)),
        }
    }

    /// This scope's verdicts for `apps` alone; every other app is left out.
    pub fn only(&self, apps: &BTreeSet<AppId>) -> SettledScope {
        SettledScope::Placed(
            apps.iter()
                .map(|app| (app.clone(), self.check(app)))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moves::Replica;

    const SECOND: u64 = 1_000_000_000;

    fn db() -> AppId {
        AppId::new("db", "default")
    }

    fn placed(protection: Protection) -> PlacedApps {
        let mut placed = PlacedApps::default();
        placed.insert(db(), protection);
        placed
    }

    /// A book holding a lease on `db`'s replica 0, granted at time 0.
    fn leased_book() -> LeaseBook {
        let book = LeaseBook::default();
        let replica = Replica {
            app: db(),
            ordinal: 0,
        };
        book.place(&BTreeMap::from([(replica.clone(), 0)]), 0);
        assert!(book.grant(&replica, 0, 0).is_some());
        book
    }

    /// The leader's row for `db`, stopped with its volumes on n1, changed by
    /// `change`.
    fn db_row(change: impl FnOnce(&mut DesiredAppEvidence)) -> Vec<DesiredAppEvidence> {
        let mut row = crate::bun::snapshot_worker::tests::stopped_app("db", "n1");
        change(&mut row);
        vec![row]
    }

    /// #3367: only a stop at home leaves a last snapshot. After anything
    /// else the copy here may be stale, or is about to be.
    #[test]
    fn only_an_app_stopped_at_home_leaves_a_last_snapshot() {
        let judged = |rows: &[DesiredAppEvidence]| last_snapshot(rows, "n1", &db());
        let at_n1 = |rows: &[DesiredAppEvidence]| judged(rows) == LastSnapshot::Due;
        assert!(at_n1(&db_row(|_| {})));
        // It moved, failed over or was restored elsewhere, and was stopped
        // there: a home that was cut off meanwhile learns of both at once.
        assert!(!at_n1(&db_row(|row| row.volume_homes = vec!["n2".into()])));
        // It moved and runs, or is being applied again.
        assert!(!at_n1(&db_row(|row| row.stopped = false)));
        // A restore of the stopped app is under way: ask again after it.
        assert_eq!(
            judged(&db_row(|row| row.moving_copies = vec!["n1".into()])),
            LastSnapshot::AfterMove
        );
        // A forced drain stopped a replica here, and another runs on n2.
        let forced = |node: &str| {
            db_row(|row| {
                row.stopped = false;
                row.volume_homes = vec!["n2".into()];
                row.placements.insert("n2".into(), 1);
                row.force_stopped_on = vec![node.into()];
            })
        };
        assert!(at_n1(&forced("n1")));
        assert!(!at_n1(&forced("n3")));
        assert!(!at_n1(&db_row(|row| {
            row.placements.insert("n1".into(), 1);
        })));
        // Its last home, not this node, was decommissioned.
        assert!(!at_n1(&db_row(|row| row.volume_homes.clear())));
        // It was deleted, or it's another namespace's.
        assert!(!at_n1(&[]));
        assert!(!at_n1(&db_row(|row| row.namespace = "shop".into())));
    }

    #[test]
    fn a_bun_with_no_council_snapshots_everything() {
        assert_eq!(SnapshotScope::Everything.check(&db()), Ok(()));
    }

    #[test]
    fn a_node_snapshots_an_app_only_while_it_is_placed_here() {
        let book = LeaseBook::default();
        let plain = placed(Protection::Plain);
        let nothing = PlacedApps::default();
        let scope = |placed| SnapshotScope::Placed {
            placed,
            leases: &book,
            now_ns: 0,
        };
        assert_eq!(scope(Some(&plain)).check(&db()), Ok(()));
        assert_eq!(
            scope(Some(&nothing)).check(&db()),
            Err(SkipReason::NotPlacedHere)
        );
        assert_eq!(scope(None).check(&db()), Err(SkipReason::NoPlacementYet));
    }

    /// #3367: a home cut off from the cluster still believes the app is
    /// placed on it, since it hears nothing new, but its writer lease runs
    /// out, and with it the snapshots.
    #[test]
    fn a_standby_protected_app_is_snapshotted_only_under_its_writer_lease() {
        let book = leased_book();
        let standby = placed(Protection::Standby);
        let at = |now_ns| SnapshotScope::Placed {
            placed: Some(&standby),
            leases: &book,
            now_ns,
        };
        assert_eq!(at(10 * SECOND).check(&db()), Ok(()));
        // The owner stops the app 10 s before its 60 s lease runs out; the
        // snapshots stop with it.
        assert_eq!(at(55 * SECOND).check(&db()), Err(SkipReason::NoWriterLease));
        assert_eq!(at(90 * SECOND).check(&db()), Err(SkipReason::NoWriterLease));

        // Placed, but never granted.
        let ungranted = LeaseBook::default();
        let scope = SnapshotScope::Placed {
            placed: Some(&standby),
            leases: &ungranted,
            now_ns: 0,
        };
        assert_eq!(scope.check(&db()), Err(SkipReason::NoWriterLease));
    }

    #[test]
    fn the_latest_placement_is_kept_per_node() {
        assert_eq!(placed_on("snapshot-scope-test-n1"), None);
        note_placed("snapshot-scope-test-n1", placed(Protection::Plain));
        note_placed("snapshot-scope-test-n2", PlacedApps::default());
        note_placed("snapshot-scope-test-n1", placed(Protection::Standby));
        assert_eq!(
            placed_on("snapshot-scope-test-n1"),
            Some(placed(Protection::Standby))
        );
        assert_eq!(
            placed_on("snapshot-scope-test-n2"),
            Some(PlacedApps::default())
        );
    }

    /// #3367 review: an answer read during a deploy only takes apps away.
    #[test]
    fn an_answer_read_mid_deploy_withdraws_apps_and_adds_none() {
        let web = AppId::new("web", "default");
        let mut before = placed(Protection::Standby);
        before.insert(AppId::new("gone", "default"), Protection::Plain);
        let mut fresh = placed(Protection::Standby);
        fresh.insert(web, Protection::Plain);
        note_withdrawn("snapshot-scope-test-n3", &fresh);
        assert_eq!(placed_on("snapshot-scope-test-n3"), None);
        note_placed("snapshot-scope-test-n3", before);
        note_withdrawn("snapshot-scope-test-n3", &fresh);
        assert_eq!(
            placed_on("snapshot-scope-test-n3"),
            Some(placed(Protection::Standby))
        );
    }
}
