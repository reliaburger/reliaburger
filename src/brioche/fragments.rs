//! HTMX fragment renderers.
//!
//! These functions return bare HTML (no `<html>`, `<head>`, or `<body>`
//! wrapper) suitable for HTMX `innerHTML` swaps. The cluster overview
//! page uses them internally and they are also served directly by the
//! fragment API endpoints.

use crate::bun::agent::InstanceStatus;

use super::dashboard::{DashboardAlert, DashboardApp, DashboardNode, escape_html, status_dot};

/// Render the apps table as an HTML fragment.
pub fn render_apps_table_fragment(apps: &[DashboardApp]) -> String {
    if apps.is_empty() {
        return "<p class=\"empty\">no workloads running</p>\n".to_string();
    }

    let mut html = String::with_capacity(1024);
    html.push_str(
        "<table>\n<tr><th>Name</th><th>Namespace</th><th>Status</th><th>Instances</th></tr>\n",
    );
    for app in apps {
        let dot = status_dot(&app.state);
        // Where replicas nobody can see were last, under the state (#2835).
        let unseen: String = app
            .unseen
            .iter()
            .map(|replicas| {
                format!(
                    "<br><span class=\"unseen\">{}</span>",
                    escape_html(&replicas.describe())
                )
            })
            .collect();
        html.push_str(&format!(
            "<tr><td><a class=\"row-link\" href=\"/ui/app/{}/{}\">{}</a></td>\
             <td>{}</td><td>{dot} {}{unseen}</td><td>{}/{}</td></tr>\n",
            escape_html(&app.name),
            escape_html(&app.namespace),
            escape_html(&app.name),
            escape_html(&app.namespace),
            escape_html(&app.state),
            app.instances_running,
            app.instances_desired,
        ));
    }
    html.push_str("</table>\n");
    html
}

/// Render the nodes table as an HTML fragment.
pub fn render_nodes_table_fragment(nodes: &[DashboardNode]) -> String {
    if nodes.is_empty() {
        return "<p class=\"empty\">single-node mode</p>\n".to_string();
    }

    let mut html = String::with_capacity(512);
    html.push_str("<table>\n<tr><th>Name</th><th>State</th><th>Apps</th></tr>\n");
    for node in nodes {
        let dot = status_dot(&node.state);
        html.push_str(&format!(
            "<tr><td><a class=\"row-link\" href=\"/ui/node/{}\">{}</a></td>\
             <td>{dot} {}</td><td>{}</td></tr>\n",
            escape_html(&node.name),
            escape_html(&node.name),
            escape_html(&node.state),
            node.app_count,
        ));
    }
    html.push_str("</table>\n");
    html
}

/// Render the alerts table as an HTML fragment.
pub fn render_alerts_table_fragment(alerts: &[DashboardAlert]) -> String {
    if alerts.is_empty() {
        return "<p class=\"empty\">none active</p>\n".to_string();
    }

    let mut html = String::with_capacity(512);
    html.push_str(
        "<table>\n<tr><th>Name</th><th>Severity</th><th>Description</th><th>Labels</th></tr>\n",
    );
    for alert in alerts {
        html.push_str(&format!(
            "<tr class=\"alert-{}\"><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>\n",
            escape_html(&alert.severity.to_lowercase()),
            escape_html(&alert.name),
            escape_html(&alert.severity),
            escape_html(&alert.description),
            escape_html(&format!("{:?}", alert.labels)),
        ));
    }
    html.push_str("</table>\n");
    html
}

/// Render the instance table (for app detail) as an HTML fragment.
pub fn render_instance_table_fragment(instances: &[InstanceStatus]) -> String {
    if instances.is_empty() {
        return "<p class=\"empty\">no instances</p>\n".to_string();
    }

    let mut html = String::with_capacity(512);
    html.push_str(
        "<table>\n<tr><th>ID</th><th>State</th><th>Restarts</th><th>Port</th><th>PID</th></tr>\n",
    );
    for inst in instances {
        // The health phase's name and its why, as `relish apps` shows it
        // (#634): `not-ready 40s (restart in 20s): exited 2`.
        let state = inst.state.clone();
        let dot = status_dot(&state);
        let shown = match &inst.health {
            Some(health) if health.phase != crate::bun::health::HealthPhase::Ready => {
                health.describe()
            }
            _ => state.clone(),
        };
        let port = inst
            .host_port
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string());
        let pid = inst
            .pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string());
        html.push_str(&format!(
            "<tr><td>{}</td><td>{dot} {}</td><td>{}</td><td>{}</td><td>{}</td></tr>\n",
            escape_html(&inst.id),
            escape_html(&shown),
            inst.restart_count,
            port,
            pid,
        ));
    }
    html.push_str("</table>\n");
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #634: the dashboard names the health phases and says why an
    /// instance isn't ready, as `relish apps` does.
    #[test]
    fn instance_table_shows_the_health_phase_and_why() {
        let mut instance: InstanceStatus = serde_json::from_value(serde_json::json!({
            "id": "default__db-0", "app_name": "db", "namespace": "default",
            "state": "unhealthy", "restart_count": 0, "host_port": null, "pid": null
        }))
        .unwrap();
        instance.health = Some(crate::bun::health::InstanceHealth {
            phase: crate::bun::health::HealthPhase::NotReady,
            for_seconds: Some(40),
            limit_seconds: Some(60),
            probe: "tcp port 5432".to_string(),
            last_failure: Some("refused".to_string()),
            failing_seconds: None,
            failed_probes: 0,
            max_failed_probes: None,
            withdrawals_last_hour: 1,
        });
        let html = render_instance_table_fragment(&[instance]);
        assert!(
            html.contains("not-ready 40s (restart in 20s): refused"),
            "{html}"
        );
        assert!(html.contains("dot-red"), "{html}");
    }

    #[test]
    fn fragment_apps_table_no_wrapper() {
        let apps = vec![DashboardApp {
            name: "web".to_string(),
            namespace: "default".to_string(),
            instances_running: 2,
            instances_desired: 3,
            state: "ready".to_string(),
            unseen: Vec::new(),
        }];
        let html = render_apps_table_fragment(&apps);
        assert!(html.starts_with("<table"));
        assert!(!html.contains("<!DOCTYPE"));
        assert!(!html.contains("<html"));
    }

    #[test]
    fn fragment_apps_table_links_to_detail() {
        let apps = vec![DashboardApp {
            name: "api".to_string(),
            namespace: "prod".to_string(),
            instances_running: 1,
            instances_desired: 1,
            state: "ready".to_string(),
            unseen: Vec::new(),
        }];
        let html = render_apps_table_fragment(&apps);
        assert!(html.contains("/ui/app/api/prod"));
    }

    /// #2835: an app whose replicas sit on an unreachable node says where
    /// they were last seen, beside its `unknown` state.
    #[test]
    fn fragment_apps_table_names_the_node_an_unknown_replica_was_last_on() {
        let apps = vec![DashboardApp {
            name: "ledger".to_string(),
            namespace: "default".to_string(),
            instances_running: 0,
            instances_desired: 1,
            state: "unknown".to_string(),
            unseen: vec![crate::bun::summary::UnseenReplicas {
                node: "gym-3".to_string(),
                replicas: 1,
                since_unix_ms: Some(1_800_000_000_000),
            }],
        }];
        let html = render_apps_table_fragment(&apps);
        assert!(
            html.contains(
                "<span class=\"unseen\">1 replica on gym-3, state unknown since \
                 2027-01-15T08:00:00Z (node unreachable)</span>"
            ),
            "{html}"
        );
    }

    #[test]
    fn fragment_apps_table_empty() {
        let html = render_apps_table_fragment(&[]);
        assert!(html.contains("no workloads running"));
    }

    #[test]
    fn fragment_nodes_table_links_to_detail() {
        let nodes = vec![DashboardNode {
            name: "node-01".to_string(),
            state: "alive".to_string(),
            app_count: 3,
        }];
        let html = render_nodes_table_fragment(&nodes);
        assert!(html.contains("/ui/node/node-01"));
    }

    #[test]
    fn fragment_instances_renders_rows() {
        let instances = vec![
            InstanceStatus {
                exit_code: None,
                id: "web-1".to_string(),
                app_name: "web".to_string(),
                namespace: "default".to_string(),
                state: "ready".to_string(),
                restart_count: 0,
                host_port: Some(8080),
                pid: Some(1234),
                runtime_unknown: false,
                status_age_ms: None,
                age_seconds: None,
                image: None,
                data_on_node: false,
                sidecars: Vec::new(),
                reason: None,
                health: None,
                runtime_state: None,
            },
            InstanceStatus {
                exit_code: None,
                id: "web-2".to_string(),
                app_name: "web".to_string(),
                namespace: "default".to_string(),
                state: "ready".to_string(),
                restart_count: 1,
                host_port: None,
                pid: None,
                runtime_unknown: false,
                status_age_ms: None,
                age_seconds: None,
                image: None,
                data_on_node: false,
                sidecars: Vec::new(),
                reason: None,
                health: None,
                runtime_state: None,
            },
        ];
        let html = render_instance_table_fragment(&instances);
        assert!(html.contains("web-1"));
        assert!(html.contains("web-2"));
        assert!(html.contains("8080"));
        assert!(html.contains("1234"));
        // Two data rows + 1 header row = 3 <tr> tags
        assert_eq!(html.matches("<tr>").count(), 3);
    }

    #[test]
    fn fragment_instances_empty() {
        let html = render_instance_table_fragment(&[]);
        assert!(html.contains("no instances"));
    }
}
