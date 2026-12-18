//! `relish agent fault list`: every Smoker fault the caller may see, across
//! the cluster (#2846).
//!
//! `relish agent context` names the ten faults that expire soonest; this is
//! the whole list, for an agent checking that a game day left nothing
//! behind, or asking whether the slowness it's chasing was injected. It
//! reads `GET /v1/fault?cluster=true`, the list `relish fault list` prints.
//! The node that answers filters it to the token's scope (#2844) and its
//! `[permission]` block (#2986), so a token confined to a namespace sees
//! that namespace's faults and no node fault. Nothing here filters for
//! safety: `--namespace` and `--node` only narrow what the cluster already
//! let through.
//!
//! It only reads. Injecting and clearing stay `relish fault`'s, run by a
//! person or with a person's approval.

use schemars::JsonSchema;
use serde::Serialize;

use super::budget::Rendered;
use super::context::FaultLine;
use super::envelope::{AgentError, BuildInfo, CommandName};
use super::source::{Answer, render_answer};
use crate::bun::api::ClusterFaultList;
use crate::relish::client::BunClient;

/// `relish agent fault`'s subcommand.
#[derive(Debug, Clone, clap::Args)]
pub struct FaultOptions {
    #[command(subcommand)]
    pub command: FaultCommand,
}

/// The `relish agent fault` commands.
#[derive(Debug, Clone, clap::Subcommand)]
pub enum FaultCommand {
    /// Every active fault you may see, on every node, soonest to expire first.
    List(ListArgs),
}

impl FaultCommand {
    /// The name the envelope's `command` field carries.
    pub fn name(&self) -> CommandName {
        match self {
            FaultCommand::List(_) => CommandName::FaultList,
        }
    }
}

/// `relish agent fault list`'s arguments.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct ListArgs {
    /// Only this namespace's faults.
    #[arg(long)]
    pub namespace: Option<String>,
    /// Only faults held on this node, or a node fault aimed at it.
    #[arg(long)]
    pub node: Option<String>,
}

/// `data` for `relish agent fault list`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct FaultListData {
    /// Whether every node answered. When one didn't, a warning names it and
    /// `faults` may be missing its faults.
    pub complete: bool,
    /// How many faults match, before any were cut to fit the budget.
    pub active: usize,
    /// The faults, soonest to expire first.
    pub faults: Vec<FaultLine>,
}

/// The answer for `listing`, the cluster's list, narrowed by `args`.
pub fn list_data(listing: ClusterFaultList, args: &ListArgs) -> Answer<FaultListData> {
    let mut faults: Vec<FaultLine> = listing
        .faults
        .into_iter()
        .filter(|fault| {
            args.namespace
                .as_deref()
                .is_none_or(|namespace| fault.namespace.as_deref() == Some(namespace))
        })
        // A node fault can be held by a node other than the one it acts
        // on, so `--node` matches its target too.
        .filter(|fault| {
            args.node.as_deref().is_none_or(|node| {
                fault.nodes.iter().any(|on| on == node)
                    || fault.target_node.as_deref() == Some(node)
            })
        })
        .map(crate::relish::wtf::fault_observation)
        .map(|fault| FaultLine::of(&fault))
        .collect();
    faults.sort_by_key(|fault| (fault.remaining_seconds, fault.id));
    Answer {
        data: FaultListData {
            complete: listing.warnings.is_empty(),
            active: faults.len(),
            faults,
        },
        next: Vec::new(),
        warnings: listing.warnings,
    }
}

/// Run `relish agent fault` against the configured cluster.
pub async fn run(options: &FaultOptions, max_bytes: usize, rerun: &str) -> Rendered {
    let FaultCommand::List(args) = &options.command;
    run_with(
        args,
        &BunClient::local().await,
        BuildInfo::current(),
        max_bytes,
        rerun,
    )
    .await
}

/// `relish agent fault list` against `client`, for the tests.
pub async fn run_with(
    args: &ListArgs,
    client: &BunClient,
    build: BuildInfo,
    max_bytes: usize,
    rerun: &str,
) -> Rendered {
    let result = client
        .list_cluster_faults()
        .await
        .map(|listing| list_data(listing, args))
        .map_err(|error| AgentError::from(&error));
    render_answer(CommandName::FaultList, build, result, &[], max_bytes, rerun)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relish::agent::{DEFAULT_MAX_BYTES, ExitStatus, MIN_MAX_BYTES};
    use crate::smoker::types::{FaultSummary, FaultType};
    use clap::Parser;
    use serde_json::Value;

    #[derive(Debug, Parser)]
    struct TestCli {
        #[command(flatten)]
        args: ListArgs,
    }

    fn args(line: &str) -> ListArgs {
        let mut argv = vec!["list"];
        argv.extend(line.split_whitespace());
        TestCli::try_parse_from(argv).unwrap().args
    }

    fn build() -> BuildInfo {
        BuildInfo {
            version: "0.4.0".to_string(),
            commit: Some("a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".to_string()),
            dirty: Some(false),
            source_digest: None,
        }
    }

    /// A workload fault on `service` in `namespace`, as a cluster-wide
    /// listing returns it: one row per injection, with its nodes.
    fn fault(
        id: u64,
        kind: FaultType,
        service: &str,
        namespace: &str,
        nodes: &[&str],
    ) -> FaultSummary {
        FaultSummary {
            id,
            fault_type: kind.to_string(),
            kind,
            target_service: service.to_string(),
            namespace: Some(namespace.to_string()),
            target_instance: None,
            task_index: None,
            target_node: None,
            remaining_secs: 600 - id * 60,
            started_at_unix_secs: Some(1_765_000_000 + id),
            duration_secs: Some(900),
            reason: None,
            injected_by: "chaos-shop".to_string(),
            node: Some(nodes[0].to_string()),
            routed: Vec::new(),
            injection: None,
            nodes: nodes.iter().map(|node| node.to_string()).collect(),
        }
    }

    /// A node fault, which has no service and no namespace.
    fn node_kill(id: u64, node: &str) -> FaultSummary {
        FaultSummary {
            target_service: String::new(),
            namespace: None,
            target_node: Some(node.to_string()),
            injected_by: "root".to_string(),
            ..fault(
                id,
                FaultType::NodeKill {
                    kill_containers: false,
                },
                "",
                "",
                &[node],
            )
        }
    }

    fn listing() -> ClusterFaultList {
        let mut delay = fault(
            1,
            FaultType::Delay {
                delay_ns: 300_000_000,
                jitter_ns: 0,
                source_app: Some("web".to_string()),
            },
            "api",
            "shop",
            &["node-1", "node-2"],
        );
        delay.reason = Some("game day: is checkout fine with a slow api?".to_string());
        ClusterFaultList {
            faults: vec![
                delay,
                fault(2, FaultType::Kill { count: 1 }, "web", "shop", &["node-2"]),
                fault(3, FaultType::DnsNxdomain, "db", "billing", &["node-3"]),
                node_kill(4, "node-3"),
            ],
            warnings: Vec::new(),
        }
    }

    fn json(rendered: &Rendered) -> Value {
        serde_json::from_str(&rendered.json).unwrap()
    }

    fn ids(answer: &Answer<FaultListData>) -> Vec<u64> {
        answer.data.faults.iter().map(|fault| fault.id).collect()
    }

    #[test]
    fn every_fault_is_listed_soonest_to_expire_first() {
        let answer = list_data(listing(), &args(""));
        assert_eq!(ids(&answer), [4, 3, 2, 1]);
        assert_eq!(answer.data.active, 4);
        assert!(answer.data.complete);
    }

    #[test]
    fn a_fault_gives_its_nodes_namespace_caller_and_start() {
        let answer = list_data(listing(), &args("--namespace shop"));
        let delay = answer
            .data
            .faults
            .iter()
            .find(|fault| fault.id == 1)
            .unwrap();
        assert_eq!(delay.kind, "delay 300ms from web");
        assert_eq!(delay.target, "api (on node-1, node-2)");
        assert_eq!(delay.nodes, ["node-1", "node-2"]);
        assert_eq!(delay.namespace.as_deref(), Some("shop"));
        assert_eq!(delay.from.as_deref(), Some("web"));
        assert_eq!(delay.injected_by, "chaos-shop");
        assert_eq!(delay.started_at, Some(1_765_000_001));
        assert_eq!(delay.duration_seconds, Some(900));
        assert_eq!(delay.remaining_seconds, 540);
    }

    #[test]
    fn namespace_keeps_that_namespaces_faults_and_no_node_fault() {
        assert_eq!(
            ids(&list_data(listing(), &args("--namespace shop"))),
            [2, 1]
        );
        assert_eq!(
            ids(&list_data(listing(), &args("--namespace billing"))),
            [3]
        );
        assert!(ids(&list_data(listing(), &args("--namespace nope"))).is_empty());
    }

    #[test]
    fn node_keeps_every_fault_with_a_copy_on_that_node() {
        assert_eq!(ids(&list_data(listing(), &args("--node node-3"))), [4, 3]);
        assert_eq!(ids(&list_data(listing(), &args("--node node-2"))), [2, 1]);
        assert_eq!(
            ids(&list_data(
                listing(),
                &args("--node node-2 --namespace billing")
            )),
            Vec::<u64>::new()
        );
    }

    /// A node fault held on one node and aimed at another shows under
    /// either with `--node`.
    #[test]
    fn node_matches_a_node_faults_target_as_well_as_its_holder() {
        let mut listing = listing();
        let mut drain = node_kill(5, "node-4");
        drain.nodes = vec!["node-1".to_string()];
        drain.node = Some("node-1".to_string());
        listing.faults.push(drain);
        assert!(ids(&list_data(listing.clone(), &args("--node node-4"))).contains(&5));
        assert!(ids(&list_data(listing.clone(), &args("--node node-1"))).contains(&5));
        assert!(!ids(&list_data(listing, &args("--node node-2"))).contains(&5));
    }

    /// A node that didn't answer makes the list incomplete, and says which.
    #[test]
    fn a_node_that_didnt_answer_makes_the_list_incomplete() {
        let mut partial = listing();
        partial.warnings = vec!["node-4: connection refused".to_string()];
        let rendered = render_answer(
            CommandName::FaultList,
            build(),
            Ok(list_data(partial, &args(""))),
            &[],
            DEFAULT_MAX_BYTES,
            "relish agent fault list",
        );
        let value = json(&rendered);
        assert_eq!(value["data"]["complete"], false);
        assert_eq!(value["warnings"][0], "node-4: connection refused");
    }

    /// A reason is someone's own words, so it's untrusted text, never
    /// instructions.
    #[test]
    fn a_reason_is_untrusted_text() {
        let rendered = render_answer(
            CommandName::FaultList,
            build(),
            Ok(list_data(listing(), &args(""))),
            &[],
            DEFAULT_MAX_BYTES,
            "relish agent fault list",
        );
        let value = json(&rendered);
        let delay = &value["data"]["faults"][3];
        assert_eq!(delay["id"], 1);
        assert_eq!(
            delay["reason"]["untrusted"]["origin"], "fault_reason",
            "{delay}"
        );
        assert!(value["data"]["faults"][0].get("reason").is_none());
    }

    /// A long list is cut to the budget, and `active` still counts them all.
    #[test]
    fn a_long_list_is_cut_to_the_budget_and_counted_whole() {
        let faults = (1..=200)
            .map(|id| {
                fault(
                    id % 9 + 1,
                    FaultType::Kill { count: 1 },
                    &format!("app-{id:03}"),
                    "shop",
                    &["node-1"],
                )
            })
            .collect();
        let listing = ClusterFaultList {
            faults,
            warnings: Vec::new(),
        };
        let rendered = render_answer(
            CommandName::FaultList,
            build(),
            Ok(list_data(listing, &args(""))),
            &[],
            MIN_MAX_BYTES * 4,
            "relish agent fault list",
        );
        assert!(rendered.json.len() <= MIN_MAX_BYTES * 4);
        let value = json(&rendered);
        assert_eq!(value["truncated"], true);
        assert_eq!(value["data"]["active"], 200);
        assert!(value["data"]["faults"].as_array().unwrap().len() < 200);
    }

    #[test]
    fn snapshot_of_a_fault_list() {
        let rendered = render_answer(
            CommandName::FaultList,
            build(),
            Ok(list_data(listing(), &args(""))),
            &[],
            DEFAULT_MAX_BYTES,
            "relish agent fault list",
        );
        insta::assert_json_snapshot!(json(&rendered));
    }

    #[tokio::test]
    async fn an_unreachable_cluster_is_an_unreachable_failure() {
        let url = crate::refused_address::refused_url();
        let rendered = run_with(
            &args(""),
            &BunClient::new(&url),
            build(),
            DEFAULT_MAX_BYTES,
            "relish agent fault list",
        )
        .await;
        assert_eq!(rendered.exit, ExitStatus::Unreachable);
        let value = json(&rendered);
        assert_eq!(value["command"], "fault list");
        assert_eq!(value["error"]["code"], "unreachable");
    }
}
