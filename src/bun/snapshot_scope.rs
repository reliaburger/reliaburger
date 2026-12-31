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

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex, PoisonError};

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

/// What the leader's latest answer placed on `node`; `None` before this
/// Bun process has had one.
pub fn placed_on(node: &str) -> Option<PlacedApps> {
    PLACED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(node)
        .cloned()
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
}
