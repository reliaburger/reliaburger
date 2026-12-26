//! Cluster events for host workloads whose process owner died (#3102).
//!
//! When a host app's process owner dies with its workload still running
//! (`systemctl kill -s KILL reliaburger`, an OOM kill of the owner), the
//! process runtime kills the workload through its cgroup, or refuses to
//! when it can't prove what's the workload's (#3070, #3086). That happens
//! deep in a state read, on a blocking thread, so the runtime only keeps a
//! note of it; the agent takes the notes once a loop turn, and after
//! startup adoption, and records each as an `orphaned-workload` event, so
//! `relish events`, `relish timeline` and an agent's `relish agent
//! context` see it, not only the node's journal.

use std::collections::BTreeMap;
use std::time::SystemTime;

use super::BunAgent;
use crate::bun::events::{EventKind, EventSeverity};
use crate::grill::{Grill, InstanceId, InstanceIdentity, OrphanOutcome, OrphanStop};

/// One `orphaned-workload` event, before it goes into the ring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OrphanEvent {
    pub severity: EventSeverity,
    pub app: Option<String>,
    pub namespace: Option<String>,
    pub message: String,
    pub details: BTreeMap<String, String>,
}

/// The app and namespace an instance belongs to. An init container's or a
/// sidecar's id carries a second `__` part after its app's instance; that
/// part names the container, not the app.
fn app_of(instance: &InstanceId) -> Option<(String, String)> {
    let (namespace, rest) = instance.0.split_once("__")?;
    let base = rest.split("__").next()?;
    let identity = InstanceIdentity::parse(&format!("{namespace}__{base}"))?;
    Some((identity.app, identity.namespace))
}

/// The event that says what Bun did with `stop`.
pub(super) fn orphan_event(stop: &OrphanStop) -> OrphanEvent {
    let instance = &stop.instance;
    let group = stop.process_group;
    let mut details = BTreeMap::from([
        ("instance".to_string(), instance.0.clone()),
        ("reason".to_string(), "owner_died".to_string()),
        ("process_group".to_string(), group.to_string()),
        (
            "stop".to_string(),
            if stop.graceful { "graceful" } else { "kill" }.to_string(),
        ),
    ]);
    let (severity, message) = match &stop.outcome {
        OrphanOutcome::Killed { cgroup } => {
            details.insert("outcome".to_string(), "killed".to_string());
            details.insert("cgroup".to_string(), cgroup.display().to_string());
            let how = if stop.graceful {
                "sent it its stop signal, then killed what was left"
            } else {
                "killed it"
            };
            (
                EventSeverity::Warning,
                format!(
                    "instance {instance}: its process owner died while the workload ran; \
                     Bun {how} through {} (process group {group}), and the instance starts again",
                    cgroup.display()
                ),
            )
        }
        OrphanOutcome::Refused { reason } => {
            details.insert("outcome".to_string(), "refused".to_string());
            details.insert("refusal".to_string(), reason.clone());
            (
                EventSeverity::Critical,
                format!(
                    "instance {instance}: its process owner died while the workload runs, and \
                     Bun can't stop it (process group {group}): {reason}"
                ),
            )
        }
    };
    let (app, namespace) = app_of(instance).unzip();
    OrphanEvent {
        severity,
        app,
        namespace,
        message,
        details,
    }
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Record an `orphaned-workload` event for each orphaned host workload
    /// the runtime stopped, or couldn't stop, since the last call (#3102).
    pub(super) async fn record_orphan_stops(&self) {
        let stops = self.supervisor.grill().take_orphan_stops();
        if stops.is_empty() {
            return;
        }
        let Some(events) = &self.events else { return };
        let timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let node = self
            .cluster
            .as_ref()
            .map(|cluster| cluster.local_node_id.0.clone());
        let mut events = events.write().await;
        for stop in &stops {
            let event = orphan_event(stop);
            events.record_with_details(
                timestamp,
                EventKind::OrphanedWorkload,
                event.severity,
                event.app,
                event.namespace,
                node.clone(),
                event.message,
                event.details,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn killed(instance: &str, graceful: bool) -> OrphanStop {
        OrphanStop {
            instance: InstanceId(instance.into()),
            process_group: 4242,
            graceful,
            outcome: OrphanOutcome::Killed {
                cgroup: PathBuf::from("/sys/fs/cgroup/reliaburger/default/web/0"),
            },
        }
    }

    #[test]
    fn a_killed_orphan_is_a_warning_naming_instance_cgroup_and_outcome() {
        let event = orphan_event(&killed("default__web-0", true));
        assert_eq!(event.severity, EventSeverity::Warning);
        assert_eq!(event.app.as_deref(), Some("web"));
        assert_eq!(event.namespace.as_deref(), Some("default"));
        assert_eq!(event.details["instance"], "default__web-0");
        assert_eq!(event.details["outcome"], "killed");
        assert_eq!(event.details["reason"], "owner_died");
        assert_eq!(event.details["stop"], "graceful");
        assert_eq!(event.details["process_group"], "4242");
        assert_eq!(
            event.details["cgroup"],
            "/sys/fs/cgroup/reliaburger/default/web/0"
        );
        assert!(!event.details.contains_key("refusal"));
        assert!(
            event.message.contains("default__web-0")
                && event.message.contains("stop signal")
                && event.message.contains("starts again"),
            "{}",
            event.message
        );
    }

    #[test]
    fn a_forced_kill_says_it_skipped_the_stop_signal() {
        let event = orphan_event(&killed("default__web-0", false));
        assert_eq!(event.details["stop"], "kill");
        assert!(!event.message.contains("stop signal"), "{}", event.message);
    }

    #[test]
    fn a_refused_orphan_is_critical_and_says_why() {
        let event = orphan_event(&OrphanStop {
            instance: InstanceId("payments__api-g3-1".into()),
            process_group: 7,
            graceful: true,
            outcome: OrphanOutcome::Refused {
                reason: "it has no workload cgroup of its own to stop it by".into(),
            },
        });
        assert_eq!(event.severity, EventSeverity::Critical);
        assert_eq!(event.app.as_deref(), Some("api"));
        assert_eq!(event.namespace.as_deref(), Some("payments"));
        assert_eq!(event.details["outcome"], "refused");
        assert_eq!(
            event.details["refusal"],
            "it has no workload cgroup of its own to stop it by"
        );
        assert!(!event.details.contains_key("cgroup"));
        assert!(
            event.message.contains("can't stop it") && event.message.contains("no workload cgroup"),
            "{}",
            event.message
        );
    }

    /// An init container and a sidecar belong to their app, not to an app
    /// named after the container.
    #[test]
    fn an_init_or_sidecar_belongs_to_its_app() {
        for id in ["default__web-0__init-2", "default__web-0__sidecar-log"] {
            let event = orphan_event(&killed(id, true));
            assert_eq!(event.app.as_deref(), Some("web"), "{id}");
            assert_eq!(event.namespace.as_deref(), Some("default"), "{id}");
            assert_eq!(event.details["instance"], id);
        }
    }

    #[test]
    fn an_instance_id_out_of_canonical_form_names_no_app() {
        let event = orphan_event(&killed("web-0", true));
        assert_eq!(event.app, None);
        assert_eq!(event.namespace, None);
        assert_eq!(event.details["instance"], "web-0");
    }
}
