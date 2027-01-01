//! Holding a volume app after a council recovery (#3309).
//!
//! A recovered council remembers where every managed-volume app's data
//! lived, but not whether it's still there. After a recovery onto new
//! machines, the first one takes node 1's name, so an app whose home was
//! node 1 finds its home alive again, on an empty disk. Started there, it
//! would make a new, empty volume and serve it, and whatever it wrote before
//! the operator restored would be lost when the restore replaced it.
//!
//! So entering a recovery epoch records a hold on each such app's homes
//! ([`recovery_holds`]). The leader marks the app's assignment to a held
//! node ([`starts_on_existing_volumes_only`]), and that node starts it only
//! on volumes it already has ([`missing_volumes`]): a node that kept its
//! disk runs the app as before, and one that didn't leaves it unstarted.
//! The operator lifts the hold with `relish stop`: then a restore and an
//! apply bring the data back, or an apply alone starts the app on an empty
//! volume. Deleting the app drops its hold too. The leader ends a hold on
//! its own once its node reports the app running there, or once the node
//! is no longer the app's home ([`hold_releases`]).

use std::collections::BTreeSet;
use std::path::Path;

use crate::cluster::orchestrate::NodeAssignment;
use crate::council::types::{DesiredState, VolumeHold};
use crate::meat::NodeId;
use crate::meat::types::AppId;

/// The `(app, node)` pairs a council recovery holds: every node that holds
/// a managed-volume app's data as `desired` records it, whether the app runs
/// or is stopped. A test lease's apps are left out: their storage is
/// throwaway.
pub(crate) fn recovery_holds(desired: &DesiredState) -> BTreeSet<VolumeHold> {
    desired
        .apps
        .iter()
        .filter(|(app, _)| !crate::testkit::lease::valid_test_namespace(&app.namespace))
        .flat_map(|(app, spec)| {
            crate::cluster::orchestrate::volume_homes(desired, app, spec)
                .into_iter()
                .map(|node| VolumeHold {
                    app: app.clone(),
                    node,
                })
        })
        .collect()
}

/// Whether `node` may start `app` only on volumes it already holds.
pub(crate) fn starts_on_existing_volumes_only(
    holds: &BTreeSet<VolumeHold>,
    app: &AppId,
    node: &NodeId,
) -> bool {
    // The set is ordered by app, then node, so this is a direct lookup;
    // it's built from clones only because `BTreeSet` looks up by the
    // whole hold.
    holds.contains(&VolumeHold {
        app: app.clone(),
        node: node.clone(),
    })
}

/// The nodes `app` is held on, for `relish inspect` and `relish wtf`.
/// Empty when it isn't held.
pub(crate) fn held_nodes(desired: &DesiredState, app: &AppId) -> Vec<String> {
    if desired.stopped_apps.contains(app) {
        return Vec::new();
    }
    desired
        .volume_holds
        .iter()
        .filter(|hold| &hold.app == app)
        .map(|hold| hold.node.0.clone())
        .collect()
}

/// The `VolumeHoldsReleased` write for the holds whose job is done, or
/// `None` when none is. A hold is done once its node reports the app
/// running there, which proves the node has the volume, or once the node
/// is no longer one of the app's homes (a restore, a move or a failover
/// took the app elsewhere), and a deleted app's pairs go too. Left in
/// place, a hold would quietly stop a later spec with a new volume from
/// ever deploying on a home that kept its disk.
pub(crate) fn hold_releases(
    desired: &DesiredState,
    reports: &std::collections::HashMap<NodeId, crate::reporting::types::StateReport>,
) -> Option<crate::council::types::RaftRequest> {
    let runs_there = |app: &AppId, node: &NodeId| {
        reports.get(node).is_some_and(|report| {
            report
                .running_apps
                .iter()
                .any(|running| running.app_name == app.name && running.namespace == app.namespace)
        })
    };
    let holds: Vec<VolumeHold> = desired
        .volume_holds
        .iter()
        .filter(|hold| match desired.apps.get(&hold.app) {
            None => true,
            Some(spec) => {
                runs_there(&hold.app, &hold.node)
                    || !crate::cluster::orchestrate::volume_homes(desired, &hold.app, spec)
                        .contains(&hold.node)
            }
        })
        .cloned()
        .collect();
    (!holds.is_empty()).then_some(crate::council::types::RaftRequest::VolumeHoldsReleased { holds })
}

/// The managed volumes `assignment` needs that this node, with its volumes
/// under `volumes_dir`, doesn't already hold, when the leader asked it to
/// start the app only on existing volumes. Empty otherwise, or when every
/// volume is there. Reads the disk, so it blocks.
pub fn missing_volumes(volumes_dir: &Path, assignment: &NodeAssignment) -> Vec<String> {
    if !assignment.existing_volumes_only {
        return Vec::new();
    }
    let held = crate::grill::volume::VolumeManager::new(volumes_dir)
        .provisioned_volumes(&assignment.namespace, &assignment.name);
    crate::bun::volume_retirement::declared_managed_volumes(&assignment.spec)
        .into_iter()
        .filter(|volume| !held.contains(volume))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::app::AppSpec;
    use crate::meat::{Placement, Resources};

    pub(crate) const VOLUME_APP: &str = "image = \"postgres:17\"\nreplicas = 1\n\
                              [[volumes]]\npath = \"/var/lib/postgresql/data\"\n";
    const STATELESS_APP: &str = "image = \"nginx:1\"\nreplicas = 1\n";

    pub(crate) fn spec(toml_text: &str) -> AppSpec {
        toml::from_str(toml_text).unwrap()
    }

    pub(crate) fn placed(desired: &mut DesiredState, app: &AppId, node: &str) {
        desired.scheduling.insert(
            app.clone(),
            vec![Placement {
                node_id: NodeId::new(node),
                resources: Resources::new(100, 0, 0),
                ordinal: 0,
            }],
        );
    }

    /// A council as a backup holds it: `db` (a volume app) on node-01,
    /// `web` (no volume) on node-01 too.
    pub(crate) fn backed_up_council() -> DesiredState {
        let mut desired = DesiredState::default();
        let db = AppId::new("db", "default");
        let web = AppId::new("web", "default");
        desired.apps.insert(db.clone(), spec(VOLUME_APP));
        desired.apps.insert(web.clone(), spec(STATELESS_APP));
        placed(&mut desired, &db, "node-01");
        placed(&mut desired, &web, "node-01");
        desired
    }

    pub(crate) fn assignment_for(desired: &DesiredState, app: &str, node: &str) -> NodeAssignment {
        let mut index = crate::cluster::placement_index::PlacementIndex::new(None);
        let inputs = crate::cluster::placement_index::PlacementInputs::of(desired);
        index
            .node_assignments(&inputs, &NodeId::new(node), tokio::time::Instant::now())
            .into_iter()
            .find(|assignment| assignment.name == app)
            .unwrap()
    }

    #[test]
    fn a_recovery_holds_each_volume_apps_home_and_nothing_else() {
        let mut desired = backed_up_council();
        // A stopped volume app still has its data where it last ran.
        let cache = AppId::new("cache", "default");
        desired.apps.insert(cache.clone(), spec(VOLUME_APP));
        desired
            .last_placed_nodes
            .insert(cache.clone(), vec![NodeId::new("node-02")]);
        desired.stopped_apps.insert(cache.clone());

        desired.enter_recovery_epoch(0);

        let expected: BTreeSet<VolumeHold> = [
            (AppId::new("db", "default"), NodeId::new("node-01")),
            (cache, NodeId::new("node-02")),
        ]
        .into_iter()
        .map(|(app, node)| VolumeHold { app, node })
        .collect();
        assert_eq!(desired.volume_holds, expected);
    }

    #[test]
    fn an_ordinary_council_holds_nothing() {
        let desired = backed_up_council();
        assert!(desired.volume_holds.is_empty());
        let db = assignment_for(&desired, "db", "node-01");
        assert!(!db.existing_volumes_only);
    }

    /// #3309: the council recovered, node-01 came back by name with an empty
    /// disk, and the app must not start there on a new, empty volume.
    #[test]
    fn a_recovered_councils_volume_app_does_not_start_on_an_empty_home() {
        let mut desired = backed_up_council();
        desired.enter_recovery_epoch(0);
        let volumes = tempfile::tempdir().unwrap();

        let db = assignment_for(&desired, "db", "node-01");
        assert!(db.existing_volumes_only);
        assert_eq!(
            missing_volumes(volumes.path(), &db),
            vec!["/var/lib/postgresql/data".to_string()]
        );
        assert_eq!(
            held_nodes(&desired, &AppId::new("db", "default")),
            vec!["node-01"]
        );
        // An app with no volume has nothing to lose, and starts.
        let web = assignment_for(&desired, "web", "node-01");
        assert!(!web.existing_volumes_only);
        assert!(missing_volumes(volumes.path(), &web).is_empty());
    }

    /// The same recovery onto machines that kept their disks: the home
    /// still has the volume, so the app starts as it always did.
    #[test]
    fn a_recovered_councils_volume_app_starts_where_its_volume_survived() {
        let mut desired = backed_up_council();
        desired.enter_recovery_epoch(0);
        let volumes = tempfile::tempdir().unwrap();
        crate::grill::volume::VolumeManager::new(volumes.path())
            .create_managed_volume("default", "db", Path::new("/var/lib/postgresql/data"), None)
            .unwrap();

        let db = assignment_for(&desired, "db", "node-01");
        assert!(db.existing_volumes_only);
        assert!(missing_volumes(volumes.path(), &db).is_empty());
    }

    pub(crate) fn running(node: &str, app: &str) -> crate::reporting::types::StateReport {
        use crate::reporting::types::{
            AppResourceUsage, ReportHealthStatus, ResourceUsage, RunningApp, StateReport,
        };
        StateReport {
            node_id: NodeId::new(node),
            timestamp: std::time::SystemTime::now(),
            running_apps: vec![RunningApp {
                execution: None,
                app_name: app.into(),
                namespace: "default".into(),
                instance_id: 0,
                image: "postgres:17".into(),
                port: None,
                health_status: ReportHealthStatus::Healthy,
                uptime: std::time::Duration::ZERO,
                resource_usage: AppResourceUsage::default(),
            }],
            cached_specs: Vec::new(),
            rollouts: Vec::new(),
            resource_usage: ResourceUsage::default(),
            job_reservations: Default::default(),
            capacity_refusals: Vec::new(),
            event_log: Vec::new(),
            has_buildah: false,
        }
    }

    fn released(request: Option<crate::council::types::RaftRequest>) -> Vec<(AppId, NodeId)> {
        match request {
            Some(crate::council::types::RaftRequest::VolumeHoldsReleased { holds }) => holds
                .into_iter()
                .map(|hold| (hold.app, hold.node))
                .collect(),
            other => panic!("expected a release, got {other:?}"),
        }
    }

    /// A home that runs the app has proved it holds the volume, so its
    /// hold has done its job.
    #[test]
    fn a_home_that_runs_the_app_releases_its_hold() {
        let mut desired = backed_up_council();
        desired.enter_recovery_epoch(0);
        let reports =
            std::collections::HashMap::from([(NodeId::new("node-01"), running("node-01", "db"))]);
        assert_eq!(
            released(hold_releases(&desired, &reports)),
            vec![(AppId::new("db", "default"), NodeId::new("node-01"))]
        );
    }

    /// A home that reports without running the app (the empty machine)
    /// keeps its hold, and so does one that hasn't reported at all.
    #[test]
    fn a_home_that_does_not_run_the_app_keeps_its_hold() {
        let mut desired = backed_up_council();
        desired.enter_recovery_epoch(0);
        assert!(hold_releases(&desired, &std::collections::HashMap::new()).is_none());
        let reports =
            std::collections::HashMap::from([(NodeId::new("node-01"), running("node-01", "web"))]);
        assert!(hold_releases(&desired, &reports).is_none());
        // Nothing held, nothing to write.
        let ordinary = backed_up_council();
        assert!(hold_releases(&ordinary, &reports).is_none());
    }

    /// A restore, cold move or failover that takes the app to another node
    /// ends the old home's hold: it's no longer the app's home.
    #[test]
    fn a_home_the_app_left_releases_its_hold() {
        let mut desired = backed_up_council();
        desired.enter_recovery_epoch(0);
        let db = AppId::new("db", "default");
        placed(&mut desired, &db, "node-04");
        assert_eq!(
            released(hold_releases(&desired, &std::collections::HashMap::new())),
            vec![(db, NodeId::new("node-01"))]
        );
    }

    #[test]
    fn a_held_app_that_is_stopped_shows_no_hold() {
        let mut desired = backed_up_council();
        desired.enter_recovery_epoch(0);
        let db = AppId::new("db", "default");
        desired.stopped_apps.insert(db.clone());
        assert!(held_nodes(&desired, &db).is_empty());
    }
}
