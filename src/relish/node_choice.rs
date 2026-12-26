//! Which node a command about one of an app's instances runs on (#2682).
//!
//! `relish exec`, `relish path` and `relish port-forward` each act on one
//! running instance of an app, so each has to pick a node that runs one. They
//! share one rule: the node relish is connected to, when it runs a matching
//! instance, and otherwise the lowest-named node that does. Asking a node's
//! own endpoint then acts on that node, which is what someone pointing
//! `relish` at a node means; and a node with nothing to offer still finds the
//! app elsewhere, the same node every time.

use std::time::Duration;

use crate::bun::agent::InstanceStatus;

use super::RelishError;
use super::client::BunClient;

/// How long finding the node may take before the command gives up.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// What a standalone node, or one too old to say its name, is called.
const UNNAMED_NODE: &str = "local";

/// The node a command acts on.
#[derive(Clone)]
pub(crate) struct ChosenNode {
    /// The node's name as the cluster knows it (`local` for a standalone
    /// node).
    pub node: String,
    /// A client whose requests reach that node.
    pub client: BunClient,
    /// The ids of its instances that match, ready ones first, each part
    /// sorted.
    pub instances: Vec<String>,
}

/// The node to act on for an instance of `namespace/app` that `wanted`
/// accepts: the entry node when it runs one, and otherwise the
/// lowest-named alive node that does, preferring a node with a ready one. `None` when no reachable node runs
/// one. Only listing the cluster's nodes failing is an error: a node that
/// doesn't answer just can't be chosen.
pub(crate) async fn choose_node(
    entry: &BunClient,
    app: &str,
    namespace: &str,
    wanted: impl Fn(&InstanceStatus) -> bool,
) -> Result<Option<ChosenNode>, RelishError> {
    // Ready instances first, then by id: an instance `wanted` accepts that
    // isn't serving (exec takes a not-ready one, #3001) is chosen only when
    // no ready one matches.
    let matching = |instances: Vec<InstanceStatus>| {
        let mut found: Vec<(bool, String)> = instances
            .into_iter()
            .filter(|instance| {
                instance.app_name == app && instance.namespace == namespace && wanted(instance)
            })
            .map(|instance| (!instance.is_ready(), instance.id))
            .collect();
        found.sort();
        found
    };
    let chosen = |node: String, client: BunClient, found: Vec<(bool, String)>| ChosenNode {
        node,
        client,
        instances: found.into_iter().map(|(_, id)| id).collect(),
    };
    if let Ok(Ok(local)) = tokio::time::timeout(DISCOVERY_TIMEOUT, entry.status()).await {
        let found = matching(local);
        if !found.is_empty() {
            return Ok(Some(chosen(entry_name(entry).await, entry.clone(), found)));
        }
    }
    let nodes = tokio::time::timeout(DISCOVERY_TIMEOUT, entry.nodes())
        .await
        .map_err(|_| RelishError::RequestTimeout)??;
    let candidates = nodes
        .into_iter()
        .filter(|node| node.state == "alive")
        .filter_map(|node| {
            super::wtf::node_client(entry, &node)
                .ok()
                .map(|client| (node.node_id, client))
        });
    let answers = futures_util::future::join_all(candidates.map(|(node, client)| async move {
        let result = tokio::time::timeout(DISCOVERY_TIMEOUT, client.status()).await;
        (node, client, result)
    }))
    .await;
    Ok(answers
        .into_iter()
        .filter_map(|(node, client, result)| {
            let Ok(Ok(instances)) = result else {
                return None;
            };
            let found = matching(instances);
            // A node with a ready match comes before one without.
            let no_ready = found.first()?.0;
            Some((no_ready, node, client, found))
        })
        .min_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)))
        .map(|(_, node, client, found)| chosen(node, client, found)))
}

/// Where `relish exec` runs its command: one running instance of the app on
/// one node.
pub(crate) struct ExecTarget {
    /// The node's name as the cluster knows it (`local` for a standalone
    /// node).
    pub node: String,
    /// A client whose requests reach that node.
    pub client: BunClient,
    /// The instance the command runs in: the one called `--instance`, or
    /// the lowest id among the node's ready ones, or its not-ready ones
    /// when none is ready.
    pub instance: String,
}

/// Where `relish exec` runs: an instance of `namespace/app` whose process is
/// up, ready or not (#3001), the one
/// `instance` names when that's given (its id, `web-0` or `0`), on the node
/// [`choose_node`]'s rule picks.
pub(crate) async fn exec_client(
    entry: &BunClient,
    app: &str,
    namespace: &str,
    instance: Option<&str>,
) -> Result<ExecTarget, RelishError> {
    // `--instance` takes port-forward's short names too: `web-0`, or `0`.
    let chosen = choose_node(entry, app, namespace, |candidate| {
        candidate.has_live_process()
            && instance.is_none_or(|wanted| {
                crate::bun::port_forward::names_instance(&candidate.id, app, namespace, wanted)
            })
    })
    .await?;
    chosen
        .and_then(|chosen| {
            let instance = chosen.instances.into_iter().next()?;
            Some(ExecTarget {
                node: chosen.node,
                client: chosen.client,
                instance,
            })
        })
        .ok_or_else(|| RelishError::ApiError {
            status: 404,
            body: no_running_instance(app, namespace, instance),
        })
}

/// Why `relish exec` found nowhere to run, and where to look next.
fn no_running_instance(app: &str, namespace: &str, instance: Option<&str>) -> String {
    let apps = format!("`relish apps {app} --namespace {namespace}`");
    match instance {
        Some(instance) => format!(
            "no running instance {instance} of {namespace}/{app} on any reachable node; \
             {apps} lists its instances"
        ),
        None => format!(
            "no running instance of {namespace}/{app} on any reachable node; \
             {apps} shows where it's placed and why"
        ),
    }
}

/// The entry node's own name, from its `/v1/version`.
async fn entry_name(entry: &BunClient) -> String {
    match tokio::time::timeout(DISCOVERY_TIMEOUT, entry.version()).await {
        Ok(Ok(version)) => version.node.unwrap_or_else(|| UNNAMED_NODE.to_string()),
        Ok(Err(_)) | Err(_) => UNNAMED_NODE.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_instance_says_none_runs_and_points_at_relish_apps() {
        assert_eq!(
            no_running_instance("web", "shop", None),
            "no running instance of shop/web on any reachable node; \
             `relish apps web --namespace shop` shows where it's placed and why"
        );
        assert_eq!(
            no_running_instance("web", "shop", Some("2")),
            "no running instance 2 of shop/web on any reachable node; \
             `relish apps web --namespace shop` lists its instances"
        );
    }
}
