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
//! `relish agent fault inject` and `clear` (#2845) change workloads, so
//! they need an agent token a person made with `--faults`, and a lease on
//! the app or its namespace to inject; the cluster holds them to the agent
//! rails (`src/bun/api/agent_faults.rs`). Any other token gets the
//! cluster's refusal, as `forbidden`.

use std::time::Duration;

use schemars::JsonSchema;
use serde::Serialize;

use super::budget::Rendered;
use super::context::FaultLine;
use super::envelope::{AgentError, BuildInfo, CommandName, ErrorCode, NextStep};
use super::source::{Answer, render_answer};
use crate::bun::api::ClusterFaultList;
use crate::relish::client::BunClient;
use crate::smoker::types::{AGENT_FAULT_MAX_DURATION, FaultRequest, FaultSummary, FaultType};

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
    /// Inject a workload fault (a --faults agent token, under a lease).
    Inject(InjectArgs),
    /// Clear a fault, or every one in a namespace.
    Clear(ClearArgs),
}

impl FaultCommand {
    /// The name the envelope's `command` field carries.
    pub fn name(&self) -> CommandName {
        match self {
            FaultCommand::List(_) => CommandName::FaultList,
            FaultCommand::Inject(_) => CommandName::FaultInject,
            FaultCommand::Clear(_) => CommandName::FaultClear,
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

/// What `relish agent fault inject` injects. Only workload faults: an
/// agent token never injects a node fault (#2845).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum InjectKind {
    /// Latency on calls to the app; `--value` is how much (`30ms`).
    Delay,
    /// Fail a share of connections to the app; `--value` is the share (`10%`).
    Drop,
    /// Answer NXDOMAIN when anything looks the app up.
    Dns,
    /// SIGKILL instances (`--count`, 1 when left out), under the replica rail.
    Kill,
    /// SIGSTOP instances until the fault ends.
    Pause,
    /// Cap the app's CPU; `--value` is the share it keeps (`50%`).
    Cpu,
    /// Fill the app's memory toward its limit; `--value` is how full (`90%`).
    Memory,
}

/// `relish agent fault inject`'s arguments.
#[derive(Debug, Clone, clap::Args)]
pub struct InjectArgs {
    /// What to inject.
    #[arg(value_enum)]
    pub kind: InjectKind,
    /// The app.
    pub app: String,
    /// The app's namespace, one your token names.
    #[arg(long)]
    pub namespace: String,
    /// How much: a delay (`30ms`), or a share for drop, cpu and memory (`10%`).
    #[arg(long)]
    pub value: Option<String>,
    /// Only calls from this app, in the same namespace (delay only).
    #[arg(long)]
    pub from: Option<String>,
    /// Only this instance.
    #[arg(long)]
    pub instance: Option<String>,
    /// How many instances a kill takes (1 when left out).
    #[arg(long)]
    pub count: Option<u32>,
    /// How long it runs: 5m when left out, at most 15m. Not for a kill.
    #[arg(long, value_parser = parse_agent_fault_duration)]
    pub duration: Option<Duration>,
    /// Why, in a sentence a person can check: it goes in the audit log.
    #[arg(long)]
    pub reason: String,
}

/// `relish agent fault clear`'s arguments.
#[derive(Debug, Clone, clap::Args)]
pub struct ClearArgs {
    /// The fault's id, from `fault list`. Leave it out to clear every
    /// workload fault in `--namespace`.
    pub id: Option<u64>,
    /// Clear every workload fault in this namespace you may clear.
    #[arg(long)]
    pub namespace: Option<String>,
}

/// Parse an agent fault's duration: at most 15 minutes.
fn parse_agent_fault_duration(value: &str) -> Result<Duration, String> {
    let duration =
        crate::relish::fault::parse_duration(value).map_err(|error| error.to_string())?;
    if duration > AGENT_FAULT_MAX_DURATION {
        return Err(format!("{value} is longer than an agent's 15m"));
    }
    Ok(duration)
}

/// `data` for `relish agent fault inject`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct FaultInjectData {
    /// The fault, as `fault list` shows it.
    pub fault: FaultLine,
}

/// `data` for `relish agent fault clear`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct FaultClearData {
    /// What the cluster cleared, node by node, in its own words.
    pub cleared: String,
}

/// The request `args` describe. Always acknowledged: running the command
/// is the agent's consent, and through MCP the client's prompt is the
/// person's.
pub fn inject_request(args: &InjectArgs) -> Result<FaultRequest, AgentError> {
    let usage = |message: String| AgentError::new(ErrorCode::Usage, message);
    let value = || {
        args.value
            .as_deref()
            .ok_or_else(|| usage(format!("{:?} needs --value", args.kind).to_lowercase()))
    };
    let percentage = |value: &str| {
        crate::relish::fault::parse_percentage(value).map_err(|error| usage(error.to_string()))
    };
    if args.from.is_some() && args.kind != InjectKind::Delay {
        return Err(usage("--from is for a delay".to_string()));
    }
    if args.count.is_some() && args.kind != InjectKind::Kill {
        return Err(usage("--count is for a kill".to_string()));
    }
    let fault_type = match args.kind {
        InjectKind::Delay => FaultType::Delay {
            delay_ns: crate::relish::fault::parse_delay_ns(value()?)
                .map_err(|error| usage(error.to_string()))?,
            jitter_ns: 0,
            source_app: args.from.clone(),
        },
        InjectKind::Drop => FaultType::Drop {
            probability: percentage(value()?)?,
        },
        InjectKind::Dns => FaultType::DnsNxdomain,
        InjectKind::Kill => FaultType::Kill {
            count: args.count.unwrap_or(1),
        },
        InjectKind::Pause => FaultType::Pause,
        InjectKind::Cpu => FaultType::CpuStress {
            percentage: percentage(value()?)?,
            cores: None,
        },
        InjectKind::Memory => FaultType::MemoryPressure {
            percentage: percentage(value()?)?,
        },
    };
    if fault_type.is_instantaneous() && args.duration.is_some() {
        return Err(usage(
            "a kill is instantaneous: it takes no --duration".to_string(),
        ));
    }
    Ok(FaultRequest {
        fault_type,
        target_service: args.app.clone(),
        namespace: Some(args.namespace.clone()),
        target_instance: args.instance.clone(),
        workload: Default::default(),
        task_index: None,
        target_node: None,
        // Zero asks the cluster for an agent's default, five minutes.
        duration: args.duration.unwrap_or_default(),
        // The cluster fills both in from the token.
        injected_by: String::new(),
        author: None,
        reason: Some(args.reason.clone()),
        include_leader: false,
        override_safety: false,
        acknowledged: true,
    })
}

/// The answer for an injected `fault`.
pub fn inject_data(fault: FaultSummary) -> Answer<FaultInjectData> {
    let id = fault.id;
    let line = FaultLine::of(&crate::relish::wtf::fault_observation(fault));
    let next = vec![
        NextStep {
            run: format!("relish agent fault clear {id}"),
            why: "clear it as soon as you've measured what you came for".to_string(),
            read_only: false,
        },
        NextStep {
            run: "relish agent fault list".to_string(),
            why: "check what's still running before you finish".to_string(),
            read_only: true,
        },
    ];
    Answer {
        data: FaultInjectData { fault: line },
        next,
        warnings: Vec::new(),
    }
}

pub(crate) async fn inject(
    client: &BunClient,
    args: &InjectArgs,
) -> Result<Answer<FaultInjectData>, AgentError> {
    let request = inject_request(args)?;
    let summary = client
        .inject_fault(&request)
        .await
        .map_err(|error| AgentError::from(&error))?;
    Ok(inject_data(summary))
}

pub(crate) async fn clear(
    client: &BunClient,
    args: &ClearArgs,
) -> Result<Answer<FaultClearData>, AgentError> {
    let cleared = match (args.id, args.namespace.as_deref()) {
        (Some(id), _) => {
            crate::relish::fault::clear_with(client, Some(id.to_string()), None, None, true).await
        }
        (None, Some(namespace)) => client.clear_all_faults(Some(namespace), None).await,
        (None, None) => {
            return Err(AgentError::new(
                ErrorCode::Usage,
                "name a fault's id, or --namespace to clear every fault in it",
            ));
        }
    }
    .map_err(|error| AgentError::from(&error))?;
    Ok(Answer {
        data: FaultClearData { cleared },
        next: vec![NextStep {
            run: "relish agent fault list".to_string(),
            why: "check nothing's left".to_string(),
            read_only: true,
        }],
        warnings: Vec::new(),
    })
}

/// Run `relish agent fault` against the configured cluster.
pub async fn run(options: &FaultOptions, max_bytes: usize, rerun: &str) -> Rendered {
    let client = BunClient::local().await;
    let build = BuildInfo::current();
    let command = options.command.name();
    match &options.command {
        FaultCommand::List(args) => run_with(args, &client, build, max_bytes, rerun).await,
        FaultCommand::Inject(args) => {
            let result = inject(&client, args).await;
            render_answer(command, build, result, &[], max_bytes, rerun)
        }
        FaultCommand::Clear(args) => {
            let result = clear(&client, args).await;
            render_answer(command, build, result, &[], max_bytes, rerun)
        }
    }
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
            author: None,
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

    #[derive(Debug, Parser)]
    struct InjectCli {
        #[command(flatten)]
        args: InjectArgs,
    }

    fn inject_args(line: &str) -> Result<InjectArgs, clap::Error> {
        let mut argv = vec!["inject"];
        argv.extend(line.split_whitespace());
        InjectCli::try_parse_from(argv).map(|cli| cli.args)
    }

    /// The game day's first step: a delay on one caller, acknowledged by
    /// the command itself, and no duration, so the cluster's five minutes.
    #[test]
    fn a_delay_from_one_caller_is_an_acknowledged_request() {
        let args =
            inject_args("delay api --namespace shop-staging --value 30ms --from web --reason r")
                .unwrap();
        let request = inject_request(&args).unwrap();
        assert_eq!(
            request.fault_type,
            FaultType::Delay {
                delay_ns: 30_000_000,
                jitter_ns: 0,
                source_app: Some("web".to_string()),
            }
        );
        assert_eq!(request.namespace.as_deref(), Some("shop-staging"));
        assert!(request.acknowledged);
        assert!(!request.include_leader && !request.override_safety);
        assert_eq!(request.duration, Duration::ZERO);
        assert_eq!(request.reason.as_deref(), Some("r"));
    }

    #[test]
    fn a_kill_takes_one_instance_unless_told_and_no_duration() {
        let request =
            inject_request(&inject_args("kill web --namespace s --reason r").unwrap()).unwrap();
        assert_eq!(request.fault_type, FaultType::Kill { count: 1 });
        let refused = inject_request(
            &inject_args("kill web --namespace s --duration 1m --reason r").unwrap(),
        )
        .unwrap_err();
        assert_eq!(refused.code, ErrorCode::Usage);
    }

    #[test]
    fn a_fault_that_needs_a_value_is_refused_without_one() {
        for kind in ["delay", "drop", "cpu", "memory"] {
            let refused = inject_request(
                &inject_args(&format!("{kind} web --namespace s --reason r")).unwrap(),
            )
            .unwrap_err();
            assert_eq!(refused.code, ErrorCode::Usage, "{kind}");
            assert!(
                refused.message.contains("--value"),
                "{kind}: {}",
                refused.message
            );
        }
        let refused = inject_request(
            &inject_args("drop web --namespace s --value 10% --from api --reason r").unwrap(),
        )
        .unwrap_err();
        assert!(refused.message.contains("--from"), "{}", refused.message);
    }

    /// The cluster refuses an agent fault over 15 minutes; the command
    /// refuses it first, and it needs a namespace and a reason.
    #[test]
    fn a_long_fault_or_one_without_a_namespace_or_reason_is_a_usage_error() {
        assert!(inject_args("dns web --namespace s --duration 16m --reason r").is_err());
        assert!(inject_args("dns web --namespace s --duration 15m --reason r").is_ok());
        assert!(inject_args("dns web --reason r").is_err());
        assert!(inject_args("dns web --namespace s").is_err());
    }

    #[test]
    fn the_inject_answer_names_the_clear_to_run_next() {
        let answer = inject_data(fault(7, FaultType::DnsNxdomain, "web", "shop", &["node-1"]));
        assert_eq!(answer.data.fault.id, 7);
        assert_eq!(answer.next[0].run, "relish agent fault clear 7");
        assert!(!answer.next[0].read_only);
        assert!(answer.next[1].read_only);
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
