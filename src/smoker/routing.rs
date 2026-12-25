//! Cluster routing for workload faults.
//!
//! A workload fault acts on processes, and processes live on one node. The
//! node that receives `POST /v1/fault` therefore has to work out which nodes
//! own the target instances and send each of them its share. This module is
//! the pure half of that: given the cluster's live instance list, it plans
//! one request per owning node, and it counts replicas cluster-wide so the
//! replica-minimum rail judges the whole service rather than one node's
//! slice of it. The API layer gathers the evidence and does the sending.
//!
//! Network faults are the exception. They act where a connection *starts*
//! (the eBPF connect hook, the traffic-control qdisc and the DNS responder
//! all run on the caller's node), so [`plan_network_fault`] sends them to the
//! nodes that run the callers rather than the target.

use std::collections::BTreeMap;

use super::types::{
    FaultRequest, FaultSummary, FaultType, ReplicaEvidence, SettlingKill, WorkloadKind,
};

/// One instance of the target service, as a node reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadInstance {
    /// Node that runs (and can signal) the instance.
    pub node: String,
    /// Node-local instance id, e.g. `default/web-0`.
    pub instance_id: String,
    /// Whether the instance is running and so can be faulted.
    pub running: bool,
    /// The task index, for an attempt of a job or task array.
    pub task_index: Option<u32>,
    /// What kind of workload the instance belongs to.
    pub kind: WorkloadKind,
}

/// A fault request addressed to the node that owns its targets.
#[derive(Debug, Clone, PartialEq)]
pub struct RoutedFault {
    /// Owning node.
    pub node: String,
    /// The request that node applies, with `target_node` set to it.
    pub request: FaultRequest,
}

/// Why a workload fault could not be routed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RoutingError {
    #[error("no running instances of {namespace}/{service} match the fault's target")]
    NoRunningInstances { namespace: String, service: String },
    #[error("no running instances of source app {namespace}/{app} to fault the calls from")]
    NoRunningSources { namespace: String, app: String },
    #[error("node {node} is not a live cluster member that could host a caller")]
    NoSuchCallerNode { node: String },
    #[error("{job} is a job or task array, so --instance takes a task index, not {instance:?}")]
    NotATaskIndex { job: String, instance: String },
    #[error("{service} is an app; a task index only scopes a job or task array")]
    TaskIndexOnApp { service: String },
}

/// Work out from what runs whether a workload fault targets an app or a job,
/// and scope it to match. Returns the candidates to plan with.
///
/// `apps` are the instances of an app with the target's name and namespace;
/// `attempts` are the running attempts of a job with that name and
/// namespace. Apps and jobs can't share a name in one namespace, so at most
/// one list has anything in it. The request's own `workload` is overwritten:
/// a caller can't label an app as a job to step around the replica rail.
///
/// For a job, a numeric `target_instance` (`relish fault --instance 3`) is a
/// task index and moves into `task_index`.
pub fn scope_workload_fault(
    request: &mut FaultRequest,
    apps: Vec<WorkloadInstance>,
    attempts: Vec<WorkloadInstance>,
) -> Result<Vec<WorkloadInstance>, RoutingError> {
    let Some(kind) = attempts
        .first()
        .filter(|_| apps.is_empty())
        .map(|attempt| attempt.kind)
    else {
        request.workload = WorkloadKind::App;
        if request.task_index.is_some() {
            return Err(RoutingError::TaskIndexOnApp {
                service: request.target_service.clone(),
            });
        }
        return Ok(apps);
    };
    request.workload = kind;
    scope_to_task(request)?;
    Ok(attempts)
}

/// Move a job fault's numeric `--instance` into its task index.
pub fn scope_to_task(request: &mut FaultRequest) -> Result<(), RoutingError> {
    if let Some(instance) = request.target_instance.take() {
        let index = instance
            .parse::<u32>()
            .map_err(|_| RoutingError::NotATaskIndex {
                job: request.target_service.clone(),
                instance: instance.clone(),
            })?;
        request.task_index = Some(index);
    }
    Ok(())
}

/// Split a workload fault into one request per node that owns a target.
///
/// `instances` must already be restricted to the request's service and
/// namespace. The request's own `target_instance` and `target_node` narrow the
/// candidates further. A kill of `count` replicas picks that many running
/// instances in a stable order (node, then instance id) and sends each owner a
/// kill of its share; every other fault goes to every owner of a candidate.
pub fn plan_workload_fault(
    request: &FaultRequest,
    instances: &[WorkloadInstance],
) -> Result<Vec<RoutedFault>, RoutingError> {
    let mut candidates: Vec<&WorkloadInstance> = instances
        .iter()
        .filter(|instance| instance.running)
        .filter(|instance| match request.task_index {
            Some(index) => instance.task_index == Some(index),
            None => request
                .target_instance
                .as_deref()
                .is_none_or(|target| target == instance.instance_id),
        })
        .filter(|instance| {
            request
                .target_node
                .as_deref()
                .is_none_or(|target| target == instance.node)
        })
        .collect();
    if candidates.is_empty() {
        return Err(RoutingError::NoRunningInstances {
            namespace: request
                .namespace
                .clone()
                .unwrap_or_else(|| "default".to_string()),
            service: request.target_service.clone(),
        });
    }
    candidates.sort_by(|left, right| {
        (&left.node, &left.instance_id).cmp(&(&right.node, &right.instance_id))
    });

    // Per node, how many of its instances this request should touch. `None`
    // means "all candidates there", which is what every fault but a counted
    // kill does.
    let mut shares: BTreeMap<&str, Option<u32>> = BTreeMap::new();
    match request.fault_type {
        FaultType::Kill { count } if count > 0 => {
            for instance in candidates.iter().take(count as usize) {
                let share = shares.entry(instance.node.as_str()).or_insert(Some(0));
                *share = share.map(|taken| taken + 1);
            }
        }
        _ => {
            for instance in &candidates {
                shares.insert(instance.node.as_str(), None);
            }
        }
    }

    Ok(shares
        .into_iter()
        .map(|(node, share)| {
            let mut routed = request.clone();
            routed.target_node = Some(node.to_string());
            if let (FaultType::Kill { .. }, Some(count)) = (&request.fault_type, share) {
                routed.fault_type = FaultType::Kill { count };
            }
            RoutedFault {
                node: node.to_string(),
                request: routed,
            }
        })
        .collect())
}

/// Split a network fault into one request per node that runs a caller.
///
/// A fault limited to one source app (`--from`) goes to every node running
/// that app; `sources` must already be restricted to that app and the fault's
/// namespace. A fault on every caller goes to every live node in `nodes`,
/// because any of them may run, now or later, something that calls the
/// target. The request's `target_node` narrows either set to one node.
pub fn plan_network_fault(
    request: &FaultRequest,
    nodes: &[String],
    sources: &[WorkloadInstance],
) -> Result<Vec<RoutedFault>, RoutingError> {
    let namespace = request
        .namespace
        .clone()
        .unwrap_or_else(|| "default".to_string());
    let mut callers: Vec<&str> = match request.fault_type.source_app() {
        Some(source) => {
            let running: Vec<&str> = sources
                .iter()
                .filter(|instance| instance.running)
                .map(|instance| instance.node.as_str())
                .collect();
            if running.is_empty() {
                return Err(RoutingError::NoRunningSources {
                    namespace,
                    app: source.to_string(),
                });
            }
            running
        }
        None => nodes.iter().map(String::as_str).collect(),
    };
    callers.sort_unstable();
    callers.dedup();
    if let Some(node) = request.target_node.as_deref() {
        if !callers.contains(&node) {
            return Err(match request.fault_type.source_app() {
                Some(source) => RoutingError::NoRunningSources {
                    namespace,
                    app: format!("{source} on {node}"),
                },
                None => RoutingError::NoSuchCallerNode {
                    node: node.to_string(),
                },
            });
        }
        callers.retain(|caller| *caller == node);
    }
    Ok(callers
        .into_iter()
        .map(|node| {
            let mut routed = request.clone();
            routed.target_node = Some(node.to_string());
            RoutedFault {
                node: node.to_string(),
                request: routed,
            }
        })
        .collect())
}

/// Count the target service's replicas and already-faulted replicas across
/// the whole cluster, for the replica-minimum rail.
///
/// `instances` is the same service-restricted list the planner takes;
/// `faults` is every node's active fault list. Pauses and recent kills count:
/// a paused replica is out of service for the fault's lifetime, and a killed
/// one may still read `running` until its node's sweep sees it exit, so a
/// kill stays listed for [`crate::smoker::types::KILL_SETTLE`] (#2151). A
/// network or resource fault leaves the replica running; it's also installed
/// on every caller's node, so counting it would count one fault several
/// times.
pub fn replica_evidence(
    request: &FaultRequest,
    instances: &[WorkloadInstance],
    faults: &[FaultSummary],
) -> ReplicaEvidence {
    let replicas = instances.iter().filter(|instance| instance.running).count() as u32;
    let faulted_replicas = faults
        .iter()
        .filter(|fault| {
            fault.target_service == request.target_service && fault.namespace == request.namespace
        })
        .map(|fault| crate::smoker::types::replicas_out_of_service(&fault.kind))
        .fold(0, u32::saturating_add);
    ReplicaEvidence {
        replicas,
        faulted_replicas,
    }
}

/// The recent kills among the faults [`replica_evidence`] counts, for a
/// replica-minimum refusal to name (#2833). Pauses aren't listed: a paused
/// replica doesn't read as healthy, and `relish fault list` shows it for as
/// long as it lasts.
pub fn settling_kills(request: &FaultRequest, faults: &[FaultSummary]) -> Vec<SettlingKill> {
    faults
        .iter()
        .filter(|fault| {
            fault.target_service == request.target_service && fault.namespace == request.namespace
        })
        .filter_map(SettlingKill::from_summary)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn request(fault_type: FaultType) -> FaultRequest {
        FaultRequest {
            author: None,
            workload: Default::default(),
            task_index: None,
            fault_type,
            target_service: "web".to_string(),
            namespace: Some("default".to_string()),
            target_instance: None,
            target_node: None,
            duration: Duration::from_secs(0),
            injected_by: String::new(),
            reason: None,
            include_leader: false,
            override_safety: false,
            acknowledged: true,
        }
    }

    fn instance(node: &str, id: &str) -> WorkloadInstance {
        WorkloadInstance {
            node: node.to_string(),
            instance_id: id.to_string(),
            running: true,
            task_index: None,
            kind: WorkloadKind::App,
        }
    }

    fn spread() -> Vec<WorkloadInstance> {
        vec![
            instance("node-3", "default/web-0"),
            instance("node-1", "default/web-0"),
            instance("node-2", "default/web-0"),
        ]
    }

    #[test]
    fn a_single_kill_goes_to_exactly_one_owner() {
        let plan = plan_workload_fault(&request(FaultType::Kill { count: 1 }), &spread()).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].node, "node-1");
        assert_eq!(plan[0].request.target_node.as_deref(), Some("node-1"));
        assert_eq!(plan[0].request.fault_type, FaultType::Kill { count: 1 });
    }

    #[test]
    fn a_counted_kill_is_split_by_how_many_each_owner_holds() {
        let mut instances = spread();
        instances.push(instance("node-1", "default/web-1"));
        let plan = plan_workload_fault(&request(FaultType::Kill { count: 3 }), &instances).unwrap();
        let shares: Vec<_> = plan
            .iter()
            .map(|routed| (routed.node.as_str(), routed.request.fault_type.clone()))
            .collect();
        assert_eq!(
            shares,
            vec![
                ("node-1", FaultType::Kill { count: 2 }),
                ("node-2", FaultType::Kill { count: 1 }),
            ]
        );
    }

    #[test]
    fn uncounted_faults_reach_every_owner() {
        let plan = plan_workload_fault(&request(FaultType::Pause), &spread()).unwrap();
        let nodes: Vec<_> = plan.iter().map(|routed| routed.node.as_str()).collect();
        assert_eq!(nodes, vec!["node-1", "node-2", "node-3"]);
        assert!(
            plan.iter()
                .all(|routed| routed.request.fault_type == FaultType::Pause)
        );
    }

    #[test]
    fn an_instance_and_node_target_narrow_to_that_owner() {
        let mut targeted = request(FaultType::Kill { count: 0 });
        targeted.target_instance = Some("default/web-0".to_string());
        targeted.target_node = Some("node-2".to_string());
        let plan = plan_workload_fault(&targeted, &spread()).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].node, "node-2");
        assert_eq!(
            plan[0].request.target_instance.as_deref(),
            Some("default/web-0")
        );
    }

    #[test]
    fn stopped_instances_are_neither_targets_nor_counted_replicas() {
        let mut instances = spread();
        instances[1].running = false;
        let plan = plan_workload_fault(&request(FaultType::Kill { count: 1 }), &instances).unwrap();
        assert_eq!(plan[0].node, "node-2");
        let evidence = replica_evidence(&request(FaultType::Kill { count: 1 }), &instances, &[]);
        assert_eq!(evidence.replicas, 2);
    }

    #[test]
    fn nothing_to_target_is_an_error_not_an_empty_plan() {
        let mut missing = request(FaultType::Kill { count: 1 });
        missing.target_node = Some("node-9".to_string());
        assert_eq!(
            plan_workload_fault(&missing, &spread()),
            Err(RoutingError::NoRunningInstances {
                namespace: "default".to_string(),
                service: "web".to_string(),
            })
        );
    }

    fn nodes() -> Vec<String> {
        ["node-1", "node-2", "node-3"].map(str::to_string).to_vec()
    }

    #[test]
    fn a_fault_on_every_caller_goes_to_every_live_node() {
        let plan = plan_network_fault(&request(FaultType::DnsNxdomain), &nodes(), &[]).unwrap();
        let routed: Vec<_> = plan
            .iter()
            .map(|routed| (routed.node.as_str(), routed.request.target_node.as_deref()))
            .collect();
        assert_eq!(
            routed,
            vec![
                ("node-1", Some("node-1")),
                ("node-2", Some("node-2")),
                ("node-3", Some("node-3")),
            ]
        );
    }

    #[test]
    fn a_fault_from_one_source_goes_only_where_the_source_runs() {
        let partition = request(FaultType::Partition {
            source_app: Some("frontend".to_string()),
        });
        let mut stopped = instance("node-1", "default/frontend-1");
        stopped.running = false;
        let sources = vec![
            instance("node-3", "default/frontend-0"),
            instance("node-3", "default/frontend-2"),
            stopped,
        ];
        let plan = plan_network_fault(&partition, &nodes(), &sources).unwrap();
        let routed: Vec<_> = plan.iter().map(|routed| routed.node.as_str()).collect();
        assert_eq!(routed, vec!["node-3"]);
    }

    #[test]
    fn a_source_that_runs_nowhere_is_an_error() {
        let delay = request(FaultType::Delay {
            delay_ns: 1,
            jitter_ns: 0,
            source_app: Some("frontend".to_string()),
        });
        assert_eq!(
            plan_network_fault(&delay, &nodes(), &[]),
            Err(RoutingError::NoRunningSources {
                namespace: "default".to_string(),
                app: "frontend".to_string(),
            })
        );
    }

    #[test]
    fn a_named_node_narrows_a_network_fault_to_that_node() {
        let mut drop = request(FaultType::Drop { probability: 50 });
        drop.target_node = Some("node-2".to_string());
        let plan = plan_network_fault(&drop, &nodes(), &[]).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].node, "node-2");

        drop.target_node = Some("node-9".to_string());
        assert_eq!(
            plan_network_fault(&drop, &nodes(), &[]),
            Err(RoutingError::NoSuchCallerNode {
                node: "node-9".to_string()
            })
        );
    }

    #[test]
    fn network_faults_do_not_count_as_unavailable_replicas() {
        let fault = |kind: FaultType| FaultSummary {
            author: None,
            task_index: None,
            id: 1,
            fault_type: kind.to_string(),
            kind,
            target_service: "web".to_string(),
            namespace: Some("default".to_string()),
            target_instance: None,
            target_node: None,
            remaining_secs: 30,
            started_at_unix_secs: None,
            duration_secs: None,
            reason: None,
            injected_by: "ops".to_string(),
            node: None,
            routed: Vec::new(),
            injection: None,
            nodes: Vec::new(),
        };
        let evidence = replica_evidence(
            &request(FaultType::Kill { count: 1 }),
            &spread(),
            &[
                fault(FaultType::Delay {
                    delay_ns: 300_000_000,
                    jitter_ns: 0,
                    source_app: None,
                }),
                fault(FaultType::DnsNxdomain),
                fault(FaultType::Pause),
            ],
        );
        assert_eq!(evidence.faulted_replicas, 1);
    }

    /// A kill a moment ago still counts: its replicas may read `running`
    /// until their node's sweep sees them exit (#2151). Without this, a
    /// second kill right after the first could take the last replica.
    #[test]
    fn a_recent_kill_counts_as_unavailable_replicas() {
        let fault = |kind: FaultType| FaultSummary {
            author: None,
            task_index: None,
            id: 1,
            fault_type: kind.to_string(),
            kind,
            target_service: "web".to_string(),
            namespace: Some("default".to_string()),
            target_instance: None,
            target_node: None,
            remaining_secs: 9,
            started_at_unix_secs: None,
            duration_secs: None,
            reason: None,
            injected_by: "ops".to_string(),
            node: None,
            routed: Vec::new(),
            injection: None,
            nodes: Vec::new(),
        };
        let one = FaultType::Kill { count: 1 };
        let two = FaultType::Kill { count: 2 };
        let all = FaultType::Kill { count: 0 };
        let counted = |faults: &[FaultSummary]| {
            replica_evidence(&request(FaultType::Kill { count: 1 }), &spread(), faults)
                .faulted_replicas
        };
        assert_eq!(counted(&[fault(one.clone())]), 1);
        assert_eq!(counted(&[fault(one.clone()), fault(two)]), 3);
        assert!(counted(&[fault(all)]) > 1_000, "a kill of every replica");
        assert_eq!(counted(&[fault(FaultType::Resume)]), 0, "not a kill");

        // Two replicas, one just killed: a second kill would leave none.
        let two_replicas = &spread()[..2];
        let evidence = replica_evidence(
            &request(FaultType::Kill { count: 1 }),
            two_replicas,
            &[fault(one.clone())],
        );
        let context = crate::smoker::types::SafetyContext {
            workload: crate::smoker::types::WorkloadKind::App,
            council_size: 0,
            council_nodes_with_active_faults: 0,
            leader_node_id: String::new(),
            total_nodes: 0,
            nodes_with_active_faults: 0,
            target_service_replicas: evidence.replicas,
            target_service_faulted_replicas: evidence.faulted_replicas,
            settling_kills: settling_kills(&request(FaultType::Kill { count: 1 }), &[fault(one)]),
        };
        let check = crate::smoker::safety::evaluate_safety(
            &request(FaultType::Kill { count: 1 }),
            &context,
        );
        assert!(!check.approved, "{evidence:?}");
        // #2833: the refusal names the kill it counted and when it settles.
        let refusal = check.violation.unwrap().to_string();
        assert!(refusal.contains("fault 1 killed 1 replica"), "{refusal}");
        assert!(refusal.contains("settles in 10s"), "{refusal}");
    }

    #[test]
    fn settling_kills_are_the_target_services_recent_kills() {
        let fault = |id: u64, kind: FaultType, service: &str, namespace: &str| FaultSummary {
            author: None,
            task_index: None,
            id,
            fault_type: kind.to_string(),
            kind,
            target_service: service.to_string(),
            namespace: Some(namespace.to_string()),
            target_instance: Some("default/web-0".to_string()),
            target_node: Some("node-2".to_string()),
            remaining_secs: 4,
            injected_by: "ops".to_string(),
            node: Some("node-2".to_string()),
            routed: Vec::new(),
            started_at_unix_secs: None,
            duration_secs: None,
            reason: None,
            injection: None,
            nodes: Vec::new(),
        };
        let faults = [
            fault(1, FaultType::Kill { count: 1 }, "web", "default"),
            fault(2, FaultType::Pause, "web", "default"),
            fault(3, FaultType::Kill { count: 1 }, "api", "default"),
            fault(4, FaultType::Kill { count: 1 }, "web", "team-a"),
            fault(
                5,
                FaultType::Delay {
                    delay_ns: 200_000_000,
                    jitter_ns: 0,
                    source_app: None,
                },
                "web",
                "default",
            ),
        ];
        let kills = settling_kills(&request(FaultType::Kill { count: 1 }), &faults);
        assert_eq!(kills.len(), 1, "{kills:?}");
        assert_eq!(kills[0].fault_id, 1);
        assert_eq!(kills[0].instance.as_deref(), Some("default/web-0"));
        assert_eq!(kills[0].node.as_deref(), Some("node-2"));
        assert_eq!(kills[0].settles_in_secs, 5);
        assert_eq!(kills[0].ago_secs, 5);
    }

    #[test]
    fn replica_evidence_counts_faults_from_every_node() {
        let fault = |service: &str| FaultSummary {
            author: None,
            task_index: None,
            id: 1,
            fault_type: "pause".to_string(),
            kind: FaultType::Pause,
            target_service: service.to_string(),
            namespace: Some("default".to_string()),
            target_instance: None,
            target_node: None,
            remaining_secs: 30,
            started_at_unix_secs: None,
            duration_secs: None,
            reason: None,
            injected_by: "ops".to_string(),
            node: None,
            routed: Vec::new(),
            injection: None,
            nodes: Vec::new(),
        };
        let evidence = replica_evidence(
            &request(FaultType::Kill { count: 1 }),
            &spread(),
            &[fault("web"), fault("web"), fault("api")],
        );
        assert_eq!(
            evidence,
            ReplicaEvidence {
                replicas: 3,
                faulted_replicas: 2,
            }
        );
    }

    #[test]
    fn replica_evidence_ignores_pauses_in_another_namespace() {
        let pause = |namespace: &str| FaultSummary {
            author: None,
            task_index: None,
            id: 1,
            fault_type: "pause".to_string(),
            kind: FaultType::Pause,
            target_service: "web".to_string(),
            namespace: Some(namespace.to_string()),
            target_instance: None,
            target_node: None,
            remaining_secs: 30,
            started_at_unix_secs: None,
            duration_secs: None,
            reason: None,
            injected_by: "ops".to_string(),
            node: None,
            routed: Vec::new(),
            injection: None,
            nodes: Vec::new(),
        };
        let evidence = replica_evidence(
            &request(FaultType::Kill { count: 1 }),
            &spread(),
            &[pause("team-b"), pause("team-b"), pause("default")],
        );
        assert_eq!(evidence.faulted_replicas, 1);
    }

    fn attempt(node: &str, index: u32) -> WorkloadInstance {
        WorkloadInstance {
            node: node.to_string(),
            instance_id: format!("render[{index}]"),
            running: true,
            task_index: Some(index),
            kind: WorkloadKind::TaskArray,
        }
    }

    #[test]
    fn cluster_router_routes_a_task_fault_to_the_node_running_it() {
        let mut targeted = request(FaultType::Pause);
        targeted.target_service = "render".to_string();
        targeted.target_instance = Some("2".to_string());
        let attempts = vec![
            attempt("node-1", 0),
            attempt("node-1", 1),
            attempt("node-2", 2),
        ];

        let candidates = scope_workload_fault(&mut targeted, Vec::new(), attempts).unwrap();
        let plan = plan_workload_fault(&targeted, &candidates).unwrap();

        assert_eq!(targeted.workload, WorkloadKind::TaskArray);
        assert_eq!(targeted.task_index, Some(2));
        assert_eq!(targeted.target_instance, None);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].node, "node-2");
        assert_eq!(plan[0].request.task_index, Some(2));
        assert_eq!(plan[0].request.workload, WorkloadKind::TaskArray);
    }

    #[test]
    fn a_caller_cannot_label_an_app_as_a_job() {
        let mut relabelled = request(FaultType::Kill { count: 0 });
        relabelled.workload = WorkloadKind::Job;
        scope_workload_fault(&mut relabelled, spread(), Vec::new()).unwrap();
        assert_eq!(relabelled.workload, WorkloadKind::App);
    }

    #[test]
    fn a_task_fault_needs_a_numeric_task_index() {
        let mut targeted = request(FaultType::Kill { count: 1 });
        targeted.target_service = "render".to_string();
        targeted.target_instance = Some("default/render-0".to_string());
        assert!(matches!(
            scope_workload_fault(&mut targeted, Vec::new(), vec![attempt("node-1", 0)]),
            Err(RoutingError::NotATaskIndex { .. })
        ));
    }

    #[test]
    fn a_task_index_on_an_app_is_refused() {
        let mut targeted = request(FaultType::Kill { count: 1 });
        targeted.task_index = Some(0);
        assert!(matches!(
            scope_workload_fault(&mut targeted, spread(), Vec::new()),
            Err(RoutingError::TaskIndexOnApp { .. })
        ));
    }

    /// A fault as another node's list carries it: built from its rule, so
    /// its type travels as data, then given display text a person might
    /// have reworded.
    fn listed_as(fault_type: FaultType, text: &str) -> FaultSummary {
        let mut rule = crate::smoker::types::FaultRule::new(
            crate::smoker::types::FaultId(1),
            fault_type,
            "web".to_string(),
            Duration::from_secs(10),
            "ops".to_string(),
        );
        rule.namespace = Some("default".to_string());
        let mut fault = FaultSummary::from(&rule);
        fault.node = Some("node-2".to_string());
        fault.fault_type = text.to_string();
        fault
    }

    /// The rail reads the fault's type as data, not its words: rewording a
    /// fault's display text neither hides a kill or a pause from it nor
    /// makes it count a fault that leaves replicas serving (#2353).
    #[test]
    fn rewording_the_display_text_does_not_change_the_rail() {
        let faults = [
            listed_as(FaultType::Kill { count: 1 }, "SIGKILL x1 (settling)"),
            listed_as(FaultType::Pause, "frozen"),
            listed_as(FaultType::DnsNxdomain, "pause"),
            listed_as(FaultType::Resume, "kill 5"),
            listed_as(
                FaultType::NodeKill {
                    kill_containers: false,
                },
                "kill (all)",
            ),
        ];
        let evidence = replica_evidence(&request(FaultType::Kill { count: 1 }), &spread(), &faults);
        assert_eq!(evidence.faulted_replicas, 2, "{evidence:?}");

        let kills = settling_kills(&request(FaultType::Kill { count: 1 }), &faults);
        assert_eq!(kills.len(), 1, "{kills:?}");
        assert_eq!(kills[0].replicas, Some(1));
    }

    /// The console's double tap (#2151), with the first kill held on
    /// another node and its display text reworded: a two-replica app, one
    /// replica killed a moment ago on node-2, both still reading `running`.
    /// The second kill is refused on node-2's listed evidence alone.
    #[test]
    fn the_rail_refuses_a_second_quick_kill_from_evidence_on_another_node() {
        let two_replicas = vec![
            instance("node-1", "default/web-0"),
            instance("node-2", "default/web-1"),
        ];
        let kill = request(FaultType::Kill { count: 1 });
        let allowed = |faults: &[FaultSummary]| {
            let evidence = replica_evidence(&kill, &two_replicas, faults);
            let context = crate::smoker::types::SafetyContext {
                workload: WorkloadKind::App,
                council_size: 0,
                council_nodes_with_active_faults: 0,
                leader_node_id: String::new(),
                total_nodes: 0,
                nodes_with_active_faults: 0,
                target_service_replicas: evidence.replicas,
                target_service_faulted_replicas: evidence.faulted_replicas,
                settling_kills: settling_kills(&kill, faults),
            };
            crate::smoker::safety::evaluate_safety(&kill, &context).approved
        };
        assert!(allowed(&[]));

        let mut first = listed_as(FaultType::Kill { count: 1 }, "terminated one replica");
        first.target_instance = Some("default/web-1".to_string());
        assert!(!allowed(&[first]));
    }
}
