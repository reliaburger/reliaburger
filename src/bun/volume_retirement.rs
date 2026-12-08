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
    /// The app has no replica placed anywhere (stopped, or waiting for
    /// room), and starts again on the node that holds its volume.
    KeptForRestart { node: String },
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
    /// No app does.
    Unclaimed(Unclaimed),
}

/// Whether an app in `apps` (the desired state) has a claim on the copy of
/// `namespace/app`'s volume `path` that `node` holds.
///
/// Only the app the volume was made for can claim it: a managed volume is
/// named after its app, and no other app mounts it. When in doubt (no
/// recorded home), the answer is that the app claims it.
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
    if desired.volume_homes.is_empty() {
        return VolumeOwnership::Claimed(VolumeClaim::Declared);
    }
    if !desired.volume_homes.iter().any(|home| home == node) {
        return VolumeOwnership::Unclaimed(Unclaimed::LeftBehind {
            homes: desired.volume_homes.clone(),
        });
    }
    let node = node.to_string();
    if desired.placements.contains_key(&node) {
        VolumeOwnership::Claimed(VolumeClaim::Placed { node })
    } else {
        VolumeOwnership::Claimed(VolumeClaim::KeptForRestart { node })
    }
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
                "{what}: {namespace}/{app} isn't running, but it keeps this volume on {node} \
                 and starts there again on its next apply; delete the app first \
                 (`relish delete {app} -n {namespace}`) if you mean to remove its data"
            ),
            VolumeClaim::Declared => format!(
                "{what}: {namespace}/{app} declares it, and the cluster records no node for \
                 its volume, so this copy may be the one it mounts; delete the app first \
                 (`relish delete {app} -n {namespace}`) or remove the volume from its spec"
            ),
        }
    }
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
            app: app.to_string(),
            namespace: namespace.to_string(),
            desired_replicas: placed.len() as u32,
            scheduled_replicas: placed.len() as u32,
            placements: placed.iter().map(|node| (node.to_string(), 1)).collect(),
            service_port: None,
            blocked: None,
            volume_home_away: None,
            unschedulable: None,
            volume_homes: homes.iter().map(ToString::to_string).collect(),
            managed_volumes: volumes.iter().map(ToString::to_string).collect(),
            rollout_failed: None,
            owner: None,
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

    #[test]
    fn a_stopped_app_keeps_its_volume_on_the_node_it_last_ran_on() {
        let apps = [desired("prod", "web", &["/data"], &[], &["node-3"])];
        assert_eq!(
            volume_ownership(&apps, "node-3", "prod", "web", "/data"),
            VolumeOwnership::Claimed(VolumeClaim::KeptForRestart {
                node: "node-3".into()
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
