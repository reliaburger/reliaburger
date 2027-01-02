//! Who still uses a managed volume, and what removing one answers (#2121).
//!
//! A managed volume outlives `relish stop` and `relish delete` on purpose,
//! so the only way one goes is an operator naming it. Before the node that
//! holds it removes anything, it asks the cluster's desired state whether an
//! app still has a claim on that copy: [`volume_ownership`] is that
//! decision, kept pure so the node's refusal, `relish volumes` and
//! `relish wtf` all give the same answer.

use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use crate::bun::diagnostics::DesiredAppEvidence;
use crate::grill::btrfs::VolumeBackend;
use crate::grill::volume::ManagedVolumeRecord;

/// Why an app still has a claim on one copy of a volume, so it may not be
/// removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeClaim {
    /// The app has a replica placed on the node.
    Placed { node: String },
    /// The app isn't stopped but has no replica placed on the node (it's
    /// waiting for room, or for the scheduler), and starts there again on
    /// the volume once it's placed.
    KeptForRestart { node: String },
    /// A cold move holds this copy (#657): it's the move's source, kept
    /// until the move ends, or its target, being imported or about to start.
    Moving { node: String },
    /// The app declares the volume, but the cluster records no node for it
    /// (a standalone node, a daemon set, or an app not placed yet), so this
    /// copy may be the one it uses.
    Declared,
}

/// Why no app has a claim on a volume any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unclaimed {
    /// The app no longer exists.
    AppDeleted,
    /// The app exists but no longer declares this mount path as a managed
    /// volume.
    NotDeclared,
    /// The app keeps its volume on other nodes now; this copy was left
    /// behind by a move, a scale-down or a placement change.
    LeftBehind { homes: Vec<String> },
}

/// Whether some app still has a claim on a volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeOwnership {
    /// An app uses it, or may.
    Claimed(VolumeClaim),
    /// The app is stopped and keeps this copy to start on again. Removing
    /// it is allowed (the maintainer's call on #2121): the app then starts
    /// on an empty volume. It isn't orphaned, so `relish wtf` says nothing.
    Stopped { node: String },
    /// No app does.
    Unclaimed(Unclaimed),
}

/// Whether an app in `apps` (the desired state) has a claim on the copy of
/// `namespace/app`'s volume `path` that `node` holds.
///
/// Only the app the volume was made for can claim it: a managed volume is
/// named after its app, and no other app mounts it. When in doubt (no
/// recorded home), the answer is that the app claims it, unless it's
/// stopped: a stopped app's volume may be removed wherever it lies.
///
/// A drain (#656) relies on this: a volume app it waits for stays placed on
/// the drained node, so its copy is claimed, and a replica a forced drain
/// stops keeps its home, so its copy is claimed until the uncordon too, with
/// or without other replicas running (#3488). Cordoning a node changes no
/// placement, so it changes no answer here.
///
/// A cold move (#657) claims both of its copies, the source's and the
/// target's, for as long as it holds the replica: the source's until the
/// move ends (it then becomes a labelled tombstone, cleared once its
/// retention passes), the target's until the app runs there.
pub fn volume_ownership(
    apps: &[DesiredAppEvidence],
    node: &str,
    namespace: &str,
    app: &str,
    path: &str,
) -> VolumeOwnership {
    let Some(desired) = apps
        .iter()
        .find(|desired| desired.namespace == namespace && desired.app == app)
    else {
        return VolumeOwnership::Unclaimed(Unclaimed::AppDeleted);
    };
    if !desired
        .managed_volumes
        .iter()
        .any(|declared| declared == path)
    {
        return VolumeOwnership::Unclaimed(Unclaimed::NotDeclared);
    }
    if desired.moving_copies.iter().any(|copy| copy == node) {
        return VolumeOwnership::Claimed(VolumeClaim::Moving {
            node: node.to_string(),
        });
    }
    if !desired.volume_homes.is_empty() && !desired.volume_homes.iter().any(|home| home == node) {
        return VolumeOwnership::Unclaimed(Unclaimed::LeftBehind {
            homes: desired.volume_homes.clone(),
        });
    }
    let node = node.to_string();
    if desired.placements.contains_key(&node) {
        // Still placed here, stopped or not: a stop in progress hasn't
        // reached the node yet.
        return VolumeOwnership::Claimed(VolumeClaim::Placed { node });
    }
    if desired.stopped {
        return VolumeOwnership::Stopped { node };
    }
    if desired.volume_homes.is_empty() {
        return VolumeOwnership::Claimed(VolumeClaim::Declared);
    }
    VolumeOwnership::Claimed(VolumeClaim::KeptForRestart { node })
}

impl VolumeClaim {
    /// Why removing `namespace/app`'s volume `path` is refused, naming the
    /// app and the node, and what to do instead.
    pub fn refusal(&self, namespace: &str, app: &str, path: &str) -> String {
        let what = format!("volume {path} of {namespace}/{app} is in use");
        match self {
            VolumeClaim::Placed { node } => format!(
                "{what}: {namespace}/{app} is placed on {node}, which mounts it; \
                 delete the app first (`relish delete {app} -n {namespace}`) if you mean to \
                 remove its data"
            ),
            VolumeClaim::KeptForRestart { node } => format!(
                "{what}: {namespace}/{app} has no replica on {node} yet, but it keeps this \
                 volume there and starts on it once placed; stop the app \
                 (`relish stop {app} -n {namespace}`) or delete it first if you mean to remove \
                 its data"
            ),
            VolumeClaim::Moving { node } => format!(
                "{what}: a move of {namespace}/{app} holds the copy on {node}; wait for it to \
                 end (`relish move status`) or cancel it before it activates"
            ),
            VolumeClaim::Declared => format!(
                "{what}: {namespace}/{app} declares it, and the cluster records no node for \
                 its volume, so this copy may be the one it mounts; delete the app first \
                 (`relish delete {app} -n {namespace}`) or remove the volume from its spec"
            ),
        }
    }
}

/// What removing a stopped app's volume means, in a sentence.
pub fn stopped_app_note(namespace: &str, app: &str) -> String {
    format!(
        "{namespace}/{app} is stopped: removing its volume is allowed, and it starts on an \
         empty volume next time"
    )
}

impl Unclaimed {
    /// Why no app owns the volume, as one clause about `namespace/app`.
    pub fn describe(&self, namespace: &str, app: &str, path: &str) -> String {
        match self {
            Unclaimed::AppDeleted => format!("{namespace}/{app} was deleted"),
            Unclaimed::NotDeclared => {
                format!("{namespace}/{app} no longer declares {path} as a managed volume")
            }
            Unclaimed::LeftBehind { homes } => format!(
                "{namespace}/{app} keeps its volume on {} now, so this copy was left behind",
                homes.join(", ")
            ),
        }
    }
}

/// A container mount path the way a volume listing names it: `/` and its
/// plain components, so `/data/` and `/data` compare equal.
pub fn mount_path_name(path: &Path) -> String {
    let parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    format!("/{}", parts.join("/"))
}

/// The managed volumes (no `source`) an app spec declares, by mount path.
pub fn declared_managed_volumes(spec: &crate::config::app::AppSpec) -> Vec<String> {
    let mut paths: Vec<String> = spec
        .volumes
        .iter()
        .filter(|volume| volume.source.is_none())
        .map(|volume| mount_path_name(&volume.path))
        .collect();
    paths.sort();
    paths
}

/// One node's managed volumes: `GET /v1/volumes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeVolumes {
    /// The node that holds them.
    pub node: String,
    /// Its volumes the caller may see.
    pub volumes: Vec<ManagedVolumeRecord>,
}

/// What `DELETE /v1/volumes/{namespace}/{app}` removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeRemoval {
    /// The node the volume was on.
    pub node: String,
    /// The app's namespace.
    pub namespace: String,
    /// The app the volume was made for.
    pub app: String,
    /// The container mount path.
    pub path: String,
    /// How it was stored.
    pub backend: VolumeBackend,
    /// Bytes it held on the node's disk.
    pub freed_bytes: u64,
    /// The app is stopped, and starts on an empty volume next time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub app_stopped: bool,
}

/// Why the agent refused or failed a removal.
#[derive(Debug, thiserror::Error)]
pub enum VolumeRemovalError {
    /// An instance of the app is on the node, running or about to restart.
    #[error(
        "volume {path} of {namespace}/{app} is in use: an instance of {namespace}/{app} still \
         runs on {node}; stop or delete the app first"
    )]
    InstanceRunning {
        namespace: String,
        app: String,
        path: String,
        node: String,
    },
    /// Another operation holds the app's volumes.
    #[error(
        "the volumes of {namespace}/{app} are busy (a deploy, snapshot or restore); retry shortly"
    )]
    Busy { namespace: String, app: String },
    /// The volume layer refused or failed.
    #[error(transparent)]
    Volume(#[from] crate::grill::volume::VolumeError),
    /// The blocking task doing the removal didn't answer.
    #[error("the removal task failed: {0}")]
    Task(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desired(
        namespace: &str,
        app: &str,
        volumes: &[&str],
        placed: &[&str],
        homes: &[&str],
    ) -> DesiredAppEvidence {
        DesiredAppEvidence {
            drain_waiting: Vec::new(),
            force_stopped_on: Vec::new(),
            moving_copies: Vec::new(),
            app: app.to_string(),
            namespace: namespace.to_string(),
            desired_replicas: placed.len() as u32,
            scheduled_replicas: placed.len() as u32,
            placements: placed.iter().map(|node| (node.to_string(), 1)).collect(),
            service_port: None,
            volume_held_on: Vec::new(),
            blocked: None,
            volume_home_problem: crate::cluster::home_problem::VolumeHomeProblem::None,
            unschedulable: None,
            volume_homes: homes.iter().map(ToString::to_string).collect(),
            managed_volumes: volumes.iter().map(ToString::to_string).collect(),
            rollout_failed: None,
            rollout_waiting_on: Vec::new(),
            owner: None,
            stopped: false,
            cpu_autoscale: None,
            standby: None,
            last_rehearsal: None,
        }
    }

    #[test]
    fn a_deleted_apps_volume_is_unclaimed() {
        let apps = [desired("prod", "api", &["/data"], &["node-1"], &["node-1"])];
        assert_eq!(
            volume_ownership(&apps, "node-1", "prod", "web", "/data"),
            VolumeOwnership::Unclaimed(Unclaimed::AppDeleted)
        );
    }

    #[test]
    fn a_placed_app_claims_its_volume_on_its_node_and_the_refusal_names_both() {
        let apps = [desired("prod", "web", &["/data"], &["node-2"], &["node-2"])];
        let ownership = volume_ownership(&apps, "node-2", "prod", "web", "/data");
        let VolumeOwnership::Claimed(claim) = ownership else {
            panic!("expected a claim, got {ownership:?}");
        };
        assert_eq!(
            claim,
            VolumeClaim::Placed {
                node: "node-2".into()
            }
        );
        let refusal = claim.refusal("prod", "web", "/data");
        assert!(
            refusal.contains("prod/web is placed on node-2"),
            "{refusal}"
        );
    }

    /// #657 with #2121: a cold move claims both of its copies while it holds
    /// the replica, so neither the source's nor the target's is removable,
    /// though one of them is no longer where the app is placed.
    #[test]
    fn a_move_claims_both_of_its_copies() {
        let mut moving = desired("prod", "db", &["/data"], &["node-2"], &["node-2"]);
        moving.moving_copies = vec!["node-1".into(), "node-2".into()];
        let apps = [moving];
        for node in ["node-1", "node-2"] {
            let ownership = volume_ownership(&apps, node, "prod", "db", "/data");
            assert_eq!(
                ownership,
                VolumeOwnership::Claimed(VolumeClaim::Moving { node: node.into() }),
                "{node}"
            );
        }
        let VolumeOwnership::Claimed(claim) =
            volume_ownership(&apps, "node-1", "prod", "db", "/data")
        else {
            unreachable!()
        };
        assert!(
            claim
                .refusal("prod", "db", "/data")
                .contains("a move of prod/db")
        );
        // The move ends: node-1's copy is left behind, as before.
        let mut ended = apps[0].clone();
        ended.moving_copies.clear();
        assert!(matches!(
            volume_ownership(&[ended], "node-1", "prod", "db", "/data"),
            VolumeOwnership::Unclaimed(Unclaimed::LeftBehind { .. })
        ));
    }

    fn stopped(mut app: DesiredAppEvidence) -> DesiredAppEvidence {
        app.stopped = true;
        app
    }

    /// An app that isn't stopped but has no replica on the node (waiting
    /// for room) starts there again on its data, so the copy is claimed.
    #[test]
    fn an_unplaced_app_that_isnt_stopped_keeps_its_volume() {
        let apps = [desired("prod", "web", &["/data"], &[], &["node-3"])];
        let ownership = volume_ownership(&apps, "node-3", "prod", "web", "/data");
        assert_eq!(
            ownership,
            VolumeOwnership::Claimed(VolumeClaim::KeptForRestart {
                node: "node-3".into()
            })
        );
    }

    /// The maintainer's call on #2121: a stopped app's volume may be
    /// removed, and the app then starts on an empty volume.
    #[test]
    fn a_stopped_apps_volume_on_the_node_it_last_ran_on_may_be_removed() {
        let apps = [stopped(desired(
            "prod",
            "web",
            &["/data"],
            &[],
            &["node-3"],
        ))];
        assert_eq!(
            volume_ownership(&apps, "node-3", "prod", "web", "/data"),
            VolumeOwnership::Stopped {
                node: "node-3".into()
            }
        );
        let note = stopped_app_note("prod", "web");
        assert!(note.contains("prod/web is stopped"), "{note}");
        assert!(note.contains("starts on an empty volume"), "{note}");
    }

    /// A standalone node records no home: a stopped app's copy there is
    /// the one it would start on, and may be removed all the same.
    #[test]
    fn a_stopped_app_with_no_recorded_home_may_lose_its_volume() {
        let apps = [stopped(desired("prod", "web", &["/data"], &[], &[]))];
        assert_eq!(
            volume_ownership(&apps, "local", "prod", "web", "/data"),
            VolumeOwnership::Stopped {
                node: "local".into()
            }
        );
    }

    /// Stopping is not stopped yet: while the scheduler still places a
    /// replica on the node, the volume is refused.
    #[test]
    fn a_stopped_app_still_placed_on_the_node_is_refused() {
        let apps = [stopped(desired(
            "prod",
            "web",
            &["/data"],
            &["node-3"],
            &["node-3"],
        ))];
        assert_eq!(
            volume_ownership(&apps, "node-3", "prod", "web", "/data"),
            VolumeOwnership::Claimed(VolumeClaim::Placed {
                node: "node-3".into()
            })
        );
    }

    /// A stopped app's copy on a node it no longer keeps is orphaned, as
    /// any app's is.
    #[test]
    fn a_stopped_apps_copy_left_on_another_node_is_still_orphaned() {
        let apps = [stopped(desired(
            "prod",
            "web",
            &["/data"],
            &[],
            &["node-2"],
        ))];
        assert_eq!(
            volume_ownership(&apps, "node-1", "prod", "web", "/data"),
            VolumeOwnership::Unclaimed(Unclaimed::LeftBehind {
                homes: vec!["node-2".into()]
            })
        );
    }

    #[test]
    fn a_volume_the_app_no_longer_declares_is_unclaimed() {
        let apps = [desired(
            "prod",
            "web",
            &["/cache"],
            &["node-1"],
            &["node-1"],
        )];
        assert_eq!(
            volume_ownership(&apps, "node-1", "prod", "web", "/data"),
            VolumeOwnership::Unclaimed(Unclaimed::NotDeclared)
        );
    }

    #[test]
    fn a_copy_on_a_node_the_app_left_is_unclaimed() {
        let apps = [desired("prod", "web", &["/data"], &["node-2"], &["node-2"])];
        assert_eq!(
            volume_ownership(&apps, "node-1", "prod", "web", "/data"),
            VolumeOwnership::Unclaimed(Unclaimed::LeftBehind {
                homes: vec!["node-2".into()]
            })
        );
    }

    /// A standalone node and a daemon set record no home, so every copy
    /// may be the one the app mounts.
    #[test]
    fn an_app_with_no_recorded_home_claims_every_copy() {
        let apps = [desired("prod", "web", &["/data"], &[], &[])];
        assert_eq!(
            volume_ownership(&apps, "node-1", "prod", "web", "/data"),
            VolumeOwnership::Claimed(VolumeClaim::Declared)
        );
    }

    #[test]
    fn mount_paths_compare_by_their_components() {
        assert_eq!(mount_path_name(Path::new("/data/")), "/data");
        assert_eq!(mount_path_name(Path::new("/var/lib/pg")), "/var/lib/pg");
    }
}
