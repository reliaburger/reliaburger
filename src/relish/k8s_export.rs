//! Reliaburger TOML → Kubernetes YAML exporter.
//!
//! Converts a Reliaburger Config into multi-document Kubernetes YAML.
//! Each app produces a Deployment (or DaemonSet) and Service, optionally
//! with Ingress and HPA. Jobs produce Job or CronJob. Namespaces produce
//! Namespace and ResourceQuota.

use std::collections::BTreeMap;

use k8s_openapi::api::apps::v1::{
    DaemonSet, DaemonSetSpec, Deployment, DeploymentSpec, DeploymentStrategy,
    RollingUpdateDeployment,
};
use k8s_openapi::api::autoscaling::v2::{
    HorizontalPodAutoscaler, HorizontalPodAutoscalerSpec, MetricSpec, MetricTarget,
    ResourceMetricSource,
};
use k8s_openapi::api::batch::v1::{CronJob, CronJobSpec, Job, JobSpec, JobTemplateSpec};
use k8s_openapi::api::core::v1::{
    Container, ContainerPort, EnvVar, ExecAction, Lifecycle, LifecycleHandler, Namespace, PodSpec,
    PodTemplateSpec, ResourceQuota, ResourceQuotaSpec, ResourceRequirements, SecurityContext,
    Service, ServicePort, ServiceSpec,
};
use k8s_openapi::api::networking::v1::{
    HTTPIngressPath, HTTPIngressRuleValue, Ingress, IngressBackend, IngressRule,
    IngressServiceBackend, IngressSpec, ServiceBackendPort,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;

use crate::config::Config;
use crate::config::app::AppSpec;
use crate::config::job::OverlapPolicy;
use crate::config::types::Replicas;

use super::RelishError;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Result of a Kubernetes export.
#[derive(Debug)]
pub struct ExportResult {
    /// Multi-document YAML (separated by `---`).
    pub yaml: String,
    /// Report of what was created and what's unsupported.
    pub report: ExportReport,
}

/// Export report.
#[derive(Debug, Default, serde::Serialize)]
pub struct ExportReport {
    /// Resources created.
    pub resources_created: Vec<String>,
    /// Features with no K8s equivalent.
    pub unsupported: Vec<String>,
    /// Fields that *do* have a Kubernetes equivalent but this exporter
    /// doesn't translate yet (M28).
    ///
    /// Kept separate from `unsupported` because the two mean different things
    /// to whoever reads the report: "Kubernetes cannot express this" versus
    /// "we haven't written this bit yet". Conflating them tells an operator to
    /// stop looking for a solution that exists.
    pub dropped: Vec<String>,
}

impl std::fmt::Display for ExportReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if !self.resources_created.is_empty() {
            writeln!(f, "Created:")?;
            for r in &self.resources_created {
                writeln!(f, "  + {r}")?;
            }
        }
        if !self.unsupported.is_empty() {
            writeln!(f, "\nUnsupported (no K8s equivalent):")?;
            for u in &self.unsupported {
                writeln!(f, "  - {u}")?;
            }
        }
        if !self.dropped.is_empty() {
            writeln!(f, "\nNot exported yet (a K8s equivalent exists):")?;
            for d in &self.dropped {
                writeln!(f, "  ! {d}")?;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Export entry point
// ---------------------------------------------------------------------------

/// Export a Reliaburger Config to Kubernetes YAML.
pub fn export_kubernetes(config: &Config) -> Result<ExportResult, RelishError> {
    let mut docs = Vec::new();
    let mut report = ExportReport::default();

    for (name, app) in &config.app {
        export_app(name, app, &mut docs, &mut report)?;
    }

    for (name, job) in &config.job {
        export_job(name, job, &mut docs, &mut report)?;
    }

    for (name, ns) in &config.namespace {
        export_namespace(name, ns, &mut docs, &mut report)?;
    }

    let yaml = docs.join("---\n");

    Ok(ExportResult { yaml, report })
}

// ---------------------------------------------------------------------------
// App export
// ---------------------------------------------------------------------------

fn export_app(
    name: &str,
    app: &AppSpec,
    docs: &mut Vec<String>,
    report: &mut ExportReport,
) -> Result<(), RelishError> {
    let labels = BTreeMap::from([("app".to_string(), name.to_string())]);
    let app_namespace = app.namespace.clone();

    // Container
    let mut container = Container {
        name: name.to_string(),
        image: app.image.clone(),
        ..Container::default()
    };

    // M28: `command` was dropped, so an exported app silently ran its image's
    // default entrypoint instead of the command the config specified — a
    // different workload wearing the same name.
    if !app.command.is_empty() {
        container.command = Some(app.command.clone());
    }
    // #703: `args`, the working directory and the user were dropped too, so
    // Redis came back without `--maxmemory 64mb --save ""` and an image
    // running as a fixed user came back as root.
    if !app.args.is_empty() {
        container.args = Some(app.args.clone());
    }
    container.working_dir = app
        .working_dir
        .as_ref()
        .map(|dir| dir.display().to_string());
    if app.run_as_user.is_some() || app.run_as_group.is_some() {
        container.security_context = Some(SecurityContext {
            run_as_user: app.run_as_user.map(i64::from),
            run_as_group: app.run_as_group.map(i64::from),
            ..SecurityContext::default()
        });
    }

    if let Some(port) = app.port {
        container.ports = Some(vec![ContainerPort {
            container_port: port as i32,
            ..ContainerPort::default()
        }]);
    }

    // Env vars — shared with the job path, which used to drop them (M28).
    container.env = env_vars(&format!("app.{name}"), &app.env, report);

    // M28: resource requests were dropped entirely, so an app with a 512Mi
    // memory limit exported as an unlimited pod — the scheduler saw a
    // different workload from the one that was configured.
    container.resources = resource_requirements(app.memory.as_ref(), app.cpu.as_ref(), app.gpu);
    container.lifecycle = stop_lifecycle(app);
    // Kubernetes runs preStop inside terminationGracePeriodSeconds; it has
    // no bound of its own to carry this one.
    if let Some(timeout) = app.pre_stop_timeout {
        report.unsupported.push(format!(
            "[app.{name}] pre_stop_timeout = \"{}\" — Kubernetes bounds preStop by \
             terminationGracePeriodSeconds instead",
            String::from(timeout)
        ));
    }

    let knobs = export_runtime_knobs(name, app, &mut container, report);

    // Kubernetes runs init containers in order and starts a native sidecar
    // when its turn comes, so the ordinary inits go first: Reliaburger
    // starts sidecars after every init has finished.
    let mut init_containers: Vec<Container> = app
        .init
        .iter()
        .enumerate()
        .map(|(index, init)| init_container(name, app, index, init, report))
        .collect();
    for sidecar in &app.sidecar {
        init_containers.push(sidecar_container(name, app, sidecar, report));
    }
    let pod_spec = PodSpec {
        containers: vec![container],
        init_containers: (!init_containers.is_empty()).then_some(init_containers),
        termination_grace_period_seconds: termination_grace(app),
        security_context: knobs.security_context,
        volumes: knobs.volumes,
        ..PodSpec::default()
    };

    let template = PodTemplateSpec {
        metadata: Some(ObjectMeta {
            labels: Some(labels.clone()),
            ..ObjectMeta::default()
        }),
        spec: Some(pod_spec),
    };

    // Deployment or DaemonSet
    if app.replicas == Replicas::DaemonSet {
        let ds = DaemonSet {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                // M28: without this every exported resource lands in
                // `default`, silently collapsing two namespaces' apps of the
                // same name into one — the same class of bug as DEP1.
                namespace: app_namespace.clone(),
                ..ObjectMeta::default()
            },
            spec: Some(DaemonSetSpec {
                selector: label_selector(&labels),
                template,
                ..DaemonSetSpec::default()
            }),
            ..DaemonSet::default()
        };
        docs.push(to_yaml(&ds)?);
        report.resources_created.push(format!("DaemonSet/{name}"));
    } else {
        let replicas = match app.replicas {
            Replicas::Fixed(n) => Some(n as i32),
            Replicas::DaemonSet => None,
        };

        let mut strategy = None;
        if let Some(ref deploy) = app.deploy {
            if deploy.strategy == Some(crate::meat::deploy_types::DeployStrategy::Rolling) {
                let mut rolling = RollingUpdateDeployment::default();
                if let Some(surge) = deploy.max_surge {
                    rolling.max_surge = Some(IntOrString::Int(surge as i32));
                }
                if let Some(unavail) = deploy.max_unavailable {
                    rolling.max_unavailable = Some(IntOrString::Int(unavail as i32));
                }
                strategy = Some(DeploymentStrategy {
                    type_: Some("RollingUpdate".to_string()),
                    rolling_update: Some(rolling),
                });
            }
        }

        let deploy = Deployment {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                // M28: without this every exported resource lands in
                // `default`, silently collapsing two namespaces' apps of the
                // same name into one — the same class of bug as DEP1.
                namespace: app_namespace.clone(),
                ..ObjectMeta::default()
            },
            spec: Some(DeploymentSpec {
                replicas,
                selector: label_selector(&labels),
                template,
                strategy,
                ..DeploymentSpec::default()
            }),
            ..Deployment::default()
        };
        docs.push(to_yaml(&deploy)?);
        report.resources_created.push(format!("Deployment/{name}"));
    }

    // Service (if the app has a port)
    if let Some(port) = app.port {
        let svc = Service {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                // M28: without this every exported resource lands in
                // `default`, silently collapsing two namespaces' apps of the
                // same name into one — the same class of bug as DEP1.
                namespace: app_namespace.clone(),
                ..ObjectMeta::default()
            },
            spec: Some(ServiceSpec {
                selector: Some(labels.clone()),
                ports: Some(vec![ServicePort {
                    port: port as i32,
                    target_port: Some(IntOrString::Int(port as i32)),
                    ..ServicePort::default()
                }]),
                ..ServiceSpec::default()
            }),
            ..Service::default()
        };
        docs.push(to_yaml(&svc)?);
        report.resources_created.push(format!("Service/{name}"));
    }

    // Ingress (if configured)
    if let Some(ref ingress) = app.ingress {
        let ing = Ingress {
            metadata: ObjectMeta {
                name: Some(format!("{name}-ingress")),
                // M28: the Ingress was the one resource that omitted the
                // namespace, so a namespaced app's Ingress landed in
                // `default` where it could not reach its Service.
                namespace: app_namespace.clone(),
                ..ObjectMeta::default()
            },
            spec: Some(IngressSpec {
                rules: Some(vec![IngressRule {
                    host: Some(ingress.host.clone()),
                    http: Some(HTTPIngressRuleValue {
                        paths: vec![HTTPIngressPath {
                            path: ingress.path.clone(),
                            path_type: "Prefix".to_string(),
                            backend: IngressBackend {
                                service: Some(IngressServiceBackend {
                                    name: name.to_string(),
                                    port: Some(ServiceBackendPort {
                                        number: app.port.map(|p| p as i32),
                                        ..ServiceBackendPort::default()
                                    }),
                                }),
                                ..IngressBackend::default()
                            },
                        }],
                    }),
                }]),
                ..IngressSpec::default()
            }),
            ..Ingress::default()
        };
        docs.push(to_yaml(&ing)?);
        report
            .resources_created
            .push(format!("Ingress/{name}-ingress"));
    }

    // HPA (if autoscale configured). A DaemonSet has no scale subresource, so
    // an HPA cannot target it — the old code emitted one anyway, with a
    // scaleTargetRef pointing at a Deployment that doesn't exist.
    if let Some(ref auto) = app.autoscale {
        if app.replicas == Replicas::DaemonSet {
            report.unsupported.push(format!(
                "[app.{name}.autoscale] — a DaemonSet has no scale subresource, no HPA emitted"
            ));
        } else {
            // A target that doesn't convert to a whole percentage must not
            // become `type: Utilization` with no `averageUtilization` — the
            // API server rejects that. Emit the HPA without the metric (the
            // K8s default applies) and say so.
            let average_utilization = parse_target_pct(&auto.target);
            let metrics = average_utilization.map(|pct| {
                vec![MetricSpec {
                    type_: "Resource".to_string(),
                    resource: Some(ResourceMetricSource {
                        name: auto.metric.clone(),
                        target: MetricTarget {
                            type_: "Utilization".to_string(),
                            average_utilization: Some(pct),
                            ..MetricTarget::default()
                        },
                    }),
                    ..MetricSpec::default()
                }]
            });
            if metrics.is_none() {
                report.unsupported.push(format!(
                    "[app.{name}.autoscale] target {:?} — could not convert to a percentage; \
                     HPA emitted without a metric (the K8s default applies)",
                    auto.target
                ));
            }
            let hpa = HorizontalPodAutoscaler {
                metadata: ObjectMeta {
                    name: Some(name.to_string()),
                    // M28: without this every exported resource lands in
                    // `default`, silently collapsing two namespaces' apps of
                    // the same name into one — the same class of bug as DEP1.
                    namespace: app_namespace.clone(),
                    ..ObjectMeta::default()
                },
                spec: HorizontalPodAutoscalerSpec {
                    scale_target_ref:
                        k8s_openapi::api::autoscaling::v2::CrossVersionObjectReference {
                            api_version: Some("apps/v1".to_string()),
                            kind: "Deployment".to_string(),
                            name: name.to_string(),
                        },
                    min_replicas: Some(auto.min as i32),
                    max_replicas: auto.max as i32,
                    metrics,
                    ..HorizontalPodAutoscalerSpec::default()
                },
                ..HorizontalPodAutoscaler::default()
            };
            docs.push(to_yaml(&hpa)?);
            report
                .resources_created
                .push(format!("HorizontalPodAutoscaler/{name}"));
        }
    }

    // Report unsupported features
    if app.firewall.is_some() {
        report.unsupported.push(format!(
            "[app.{name}.firewall] — use NetworkPolicy manually"
        ));
    }
    if app.egress.is_some() {
        report
            .unsupported
            .push(format!("[app.{name}.egress] — use NetworkPolicy manually"));
    }
    if app.exec.is_some() || app.script.is_some() {
        report.unsupported.push(format!(
            "[app.{name}] exec/script process workloads — no K8s equivalent"
        ));
    }
    if app.pids.is_some() {
        report.unsupported.push(format!(
            "[app.{name}] pids — a Pod spec has no process limit; the kubelet sets one per node (podPidsLimit)"
        ));
    }
    for sidecar in app.sidecar.iter().filter(|sidecar| sidecar.pids.is_some()) {
        report.unsupported.push(format!(
            "[app.{name}.sidecar.{}] pids — a Pod spec has no process limit; the kubelet sets one per node (podPidsLimit)",
            sidecar.name
        ));
    }

    // M28: everything below has a perfectly good Kubernetes equivalent and is
    // simply not translated yet. The distinction matters, so these are reported
    // as *dropped* rather than "unsupported": an operator reading "unsupported"
    // concludes Kubernetes can't express it, when in fact this exporter can't.
    // Either way, silence was the real bug — an export that looks complete and
    // has quietly discarded your probes is worse than one that says so.
    for (present, field, equivalent) in [
        (
            app.health.is_some(),
            "health",
            "livenessProbe/readinessProbe",
        ),
        (
            app.metrics.is_some(),
            "metrics",
            "prometheus.io/* pod annotations",
        ),
        (!app.volumes.is_empty(), "volumes", "volumes + volumeMounts"),
        (!app.config_file.is_empty(), "config_file", "ConfigMap"),
        (
            app.placement.is_some(),
            "placement",
            "nodeSelector/affinity",
        ),
    ] {
        if present {
            report.dropped.push(format!(
                "[app.{name}] {field} — has a K8s equivalent ({equivalent}) but is not exported yet"
            ));
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Job export
// ---------------------------------------------------------------------------

fn export_job(
    name: &str,
    job: &crate::config::JobSpec,
    docs: &mut Vec<String>,
    report: &mut ExportReport,
) -> Result<(), RelishError> {
    use crate::config::job::JobRuntime;
    if job.runtime == JobRuntime::Process {
        // A Job needs an image; an image-less one would only fail at apply time.
        report.unsupported.push(format!(
            "[job.{name}] runtime = \"process\" host command — no K8s equivalent, not exported"
        ));
        return Ok(());
    }
    if job.runtime == JobRuntime::SharedRunc {
        // Reuse is an optimisation: a fresh Pod per attempt runs the same
        // commands with at least the same isolation, only slower to start.
        report.unsupported.push(format!(
            "[job.{name}] runtime = \"shared-runc\" container reuse — exported as a Job with a fresh Pod per attempt"
        ));
    }
    if job.pids.is_some() {
        report.unsupported.push(format!(
            "[job.{name}] pids — a Pod spec has no process limit; the kubelet sets one per node (podPidsLimit)"
        ));
    }
    // #1132: these used to vanish without a report line. Firewall and egress
    // read the same as the app exporter's, since they mean the same thing.
    if job.firewall.is_some() {
        report.unsupported.push(format!(
            "[job.{name}.firewall] — use NetworkPolicy manually"
        ));
    }
    if job.egress.is_some() {
        report
            .unsupported
            .push(format!("[job.{name}.egress] — use NetworkPolicy manually"));
    }
    if job.replay_unknown {
        report.unsupported.push(format!(
            "[job.{name}] replay_unknown — a Job retries failed Pods (backoffLimit) but has no switch for runs whose node was lost"
        ));
    }
    let app_namespace = job.namespace.clone();
    // Env and resources go through the same helpers as the app path — the job
    // exporter used to drop both, so a job with a memory limit and database
    // credentials exported as an unlimited pod with no environment.
    let container = Container {
        name: name.to_string(),
        image: job.image.clone(),
        command: job.command.clone(),
        env: env_vars(&format!("job.{name}"), &job.env, report),
        resources: resource_requirements(job.memory.as_ref(), job.cpu.as_ref(), None),
        ..Container::default()
    };

    // Each retry is a fresh Pod, so the Pod's deadline is per attempt, exactly
    // like task_timeout_secs (0 means no deadline, which is Kubernetes'
    // default too).
    let pod_spec = PodSpec {
        containers: vec![container],
        restart_policy: Some("Never".to_string()),
        active_deadline_seconds: job
            .task_timeout_secs
            .filter(|seconds| *seconds > 0)
            .map(i64::from),
        ..PodSpec::default()
    };
    // backoffLimit counts retries; max_attempts counts the first try too.
    let backoff_limit = job
        .max_attempts
        .map(|attempts| i32::from(attempts.saturating_sub(1)));

    let template = PodTemplateSpec {
        spec: Some(pod_spec),
        ..PodTemplateSpec::default()
    };

    if let Some(ref schedule) = job.schedule {
        // CronJob
        let cj = CronJob {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                // M28: without this every exported resource lands in
                // `default`, silently collapsing two namespaces' apps of the
                // same name into one — the same class of bug as DEP1.
                namespace: app_namespace.clone(),
                ..ObjectMeta::default()
            },
            spec: CronJobSpec {
                schedule: schedule.clone(),
                concurrency_policy: Some(concurrency_policy(job.overlap).to_string()),
                job_template: JobTemplateSpec {
                    spec: Some(JobSpec {
                        template,
                        backoff_limit,
                        ..JobSpec::default()
                    }),
                    ..JobTemplateSpec::default()
                },
                ..CronJobSpec::default()
            },
            ..CronJob::default()
        };
        docs.push(to_yaml(&cj)?);
        report.resources_created.push(format!("CronJob/{name}"));
    } else {
        // Job
        let j = Job {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                // M28: without this every exported resource lands in
                // `default`, silently collapsing two namespaces' apps of the
                // same name into one — the same class of bug as DEP1.
                namespace: app_namespace.clone(),
                ..ObjectMeta::default()
            },
            spec: Some(JobSpec {
                template,
                backoff_limit,
                ..JobSpec::default()
            }),
            ..Job::default()
        };
        docs.push(to_yaml(&j)?);
        report.resources_created.push(format!("Job/{name}"));
    }

    if !job.run_before.is_empty() {
        report.unsupported.push(format!(
            "[job.{name}] run_before — use Argo Workflows or init containers"
        ));
    }
    Ok(())
}

/// The CronJob `concurrencyPolicy` for a job's `overlap`.
///
/// Always set, never left to Kubernetes: an omitted `overlap` means `forbid`
/// in Reliaburger but an omitted `concurrencyPolicy` means `Allow`.
fn concurrency_policy(overlap: Option<OverlapPolicy>) -> &'static str {
    match overlap.unwrap_or_default() {
        OverlapPolicy::Allow => "Allow",
        OverlapPolicy::Forbid => "Forbid",
    }
}

// ---------------------------------------------------------------------------
// Namespace export
// ---------------------------------------------------------------------------

fn export_namespace(
    name: &str,
    ns_spec: &crate::config::NamespaceSpec,
    docs: &mut Vec<String>,
    report: &mut ExportReport,
) -> Result<(), RelishError> {
    let ns = Namespace {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            ..ObjectMeta::default()
        },
        ..Namespace::default()
    };
    docs.push(to_yaml(&ns)?);
    report.resources_created.push(format!("Namespace/{name}"));

    // ResourceQuota for the budget fields (the module doc always promised
    // one; until M28 every quota field was silently dropped). Reliaburger's
    // TOML forms (`8000m`, `16Gi`, bare integers) are already valid K8s
    // quantities, so they pass through verbatim.
    let quantity = |value: String| k8s_openapi::apimachinery::pkg::api::resource::Quantity(value);
    let mut hard: BTreeMap<String, _> = BTreeMap::new();
    if let Some(ref cpu) = ns_spec.cpu {
        hard.insert("limits.cpu".to_string(), quantity(cpu.clone()));
    }
    if let Some(ref memory) = ns_spec.memory {
        hard.insert("limits.memory".to_string(), quantity(memory.clone()));
    }
    if let Some(gpu) = ns_spec.gpu {
        hard.insert(
            "requests.nvidia.com/gpu".to_string(),
            quantity(gpu.to_string()),
        );
    }
    if !hard.is_empty() {
        let quota = ResourceQuota {
            metadata: ObjectMeta {
                name: Some(format!("{name}-quota")),
                namespace: Some(name.to_string()),
                ..ObjectMeta::default()
            },
            spec: Some(ResourceQuotaSpec {
                hard: Some(hard),
                ..ResourceQuotaSpec::default()
            }),
            ..ResourceQuota::default()
        };
        docs.push(to_yaml(&quota)?);
        report
            .resources_created
            .push(format!("ResourceQuota/{name}-quota"));
    }

    // K8s ResourceQuota counts objects per API kind (`count/deployments.apps`),
    // not "distinct apps", and has no total-replica cap at all.
    if ns_spec.max_apps.is_some() {
        report.unsupported.push(format!(
            "[namespace.{name}] max_apps — K8s quotas count objects per kind, not apps"
        ));
    }
    if ns_spec.max_replicas.is_some() {
        report.unsupported.push(format!(
            "[namespace.{name}] max_replicas — no K8s equivalent for a total-replica cap"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// An app's stop signal and pre-stop command as a container lifecycle
/// (#1121). `None` when it sets neither, so the pod keeps Kubernetes'
/// defaults, which are the same as Reliaburger's.
fn stop_lifecycle(app: &AppSpec) -> Option<Lifecycle> {
    lifecycle_of(app.stop_signal, &app.pre_stop)
}

/// A stop signal and pre-stop command as a container lifecycle: an app's
/// or a sidecar's own (#1315). `None` when neither is set.
fn lifecycle_of(
    stop_signal: Option<crate::grill::stop::StopSignal>,
    pre_stop: &[String],
) -> Option<Lifecycle> {
    if stop_signal.is_none() && pre_stop.is_empty() {
        return None;
    }
    Some(Lifecycle {
        stop_signal: stop_signal.map(String::from),
        pre_stop: (!pre_stop.is_empty()).then(|| LifecycleHandler {
            exec: Some(ExecAction {
                command: Some(pre_stop.to_vec()),
            }),
            ..LifecycleHandler::default()
        }),
        ..Lifecycle::default()
    })
}

/// `terminationGracePeriodSeconds` from an app's `stop_grace` (#1121).
/// The pod-level half of an app's runtime knobs: its sysctls and the
/// hostPath volumes behind its devices.
struct PodKnobs {
    security_context: Option<k8s_openapi::api::core::v1::PodSecurityContext>,
    volumes: Option<Vec<k8s_openapi::api::core::v1::Volume>>,
}

/// Export `[app.x.runtime]` (#1122): capabilities to the container's
/// `securityContext.capabilities.add` (without the `CAP_` prefix, as
/// Kubernetes writes them), sysctls to the pod's `securityContext.sysctls`,
/// and each device to a hostPath volume mounted at the same path. That last
/// one is only half a mapping, so it's reported.
fn export_runtime_knobs(
    name: &str,
    app: &AppSpec,
    container: &mut Container,
    report: &mut ExportReport,
) -> PodKnobs {
    use k8s_openapi::api::core::v1::{
        Capabilities, HostPathVolumeSource, PodSecurityContext, Sysctl, Volume, VolumeMount,
    };
    let Some(knobs) = &app.runtime else {
        return PodKnobs {
            security_context: None,
            volumes: None,
        };
    };
    if !knobs.capabilities.is_empty() {
        let added = knobs
            .capabilities
            .iter()
            .map(|capability| capability.name().trim_start_matches("CAP_").to_string())
            .collect();
        container
            .security_context
            .get_or_insert_with(SecurityContext::default)
            .capabilities = Some(Capabilities {
            add: Some(added),
            drop: None,
        });
    }
    let security_context = (!knobs.sysctls.is_empty()).then(|| PodSecurityContext {
        sysctls: Some(
            knobs
                .sysctls
                .iter()
                .map(|(sysctl, value)| Sysctl {
                    name: sysctl.as_str().to_string(),
                    value: value.as_str().to_string(),
                })
                .collect(),
        ),
        ..PodSecurityContext::default()
    });
    if knobs.devices.is_empty() {
        return PodKnobs {
            security_context,
            volumes: None,
        };
    }
    report.unsupported.push(format!(
        "[app.{name}.runtime] devices — Kubernetes grants device access only through a device \
         plugin or a privileged container; exported as hostPath mounts, without their \
         permissions"
    ));
    let mut volumes = Vec::new();
    let mut mounts = Vec::new();
    for (index, device) in knobs.devices.iter().enumerate() {
        let volume = format!("device-{index}");
        let path = device.path.to_string();
        mounts.push(VolumeMount {
            name: volume.clone(),
            mount_path: path.clone(),
            ..VolumeMount::default()
        });
        volumes.push(Volume {
            name: volume,
            host_path: Some(HostPathVolumeSource { path, type_: None }),
            ..Volume::default()
        });
    }
    container.volume_mounts = Some(mounts);
    PodKnobs {
        security_context,
        volumes: Some(volumes),
    }
}

fn termination_grace(app: &AppSpec) -> Option<i64> {
    app.stop_grace
        .map(|grace| i64::try_from(grace.duration().as_secs()).unwrap_or(i64::MAX))
}

fn label_selector(
    labels: &BTreeMap<String, String>,
) -> k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector {
    k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector {
        match_labels: Some(labels.clone()),
        ..Default::default()
    }
}

fn to_yaml<T: serde::Serialize>(resource: &T) -> Result<String, RelishError> {
    yaml_serde::to_string(resource).map_err(|e| RelishError::FormatFailed(e.to_string()))
}

/// The init container at `index` as an ordinary Kubernetes init container
/// named `init-{index}` (#1498). Like a sidecar, it gets the app's image
/// when it names none, and the app's env with its own on top, which
/// Reliaburger gives it implicitly and Kubernetes doesn't.
fn init_container(
    app_name: &str,
    app: &crate::config::app::AppSpec,
    index: usize,
    init: &crate::config::app::InitContainerSpec,
    report: &mut ExportReport,
) -> Container {
    let mut env = app.env.clone();
    env.extend(init.env.clone());
    Container {
        name: format!("init-{index}"),
        image: init.image.clone().or_else(|| app.image.clone()),
        command: (!init.command.is_empty()).then(|| init.command.clone()),
        env: env_vars(&format!("app.{app_name}.init.{index}"), &env, report),
        ..Container::default()
    }
}

/// A sidecar as a Kubernetes native sidecar (#1120): an init container
/// with `restartPolicy: Always`, which starts before the app's container,
/// keeps running beside it and stops after it, as Reliaburger's does. It
/// gets the app's image when it names none, and the app's env with its own
/// on top, which Reliaburger gives it implicitly and Kubernetes doesn't.
fn sidecar_container(
    app_name: &str,
    app: &crate::config::app::AppSpec,
    sidecar: &crate::config::app::SidecarSpec,
    report: &mut ExportReport,
) -> Container {
    let mut env = app.env.clone();
    env.extend(sidecar.env.clone());
    // Kubernetes has one grace per pod and bounds preStop by it, so a
    // sidecar's own grace and pre-stop bound have nowhere to go (#1315).
    let path = format!("app.{app_name}.sidecar.{}", sidecar.name);
    if let Some(grace) = sidecar.stop_grace {
        report.unsupported.push(format!(
            "[{path}] stop_grace = \"{}\" — Kubernetes has one terminationGracePeriodSeconds \
             for the whole pod",
            String::from(grace)
        ));
    }
    if let Some(timeout) = sidecar.pre_stop_timeout {
        report.unsupported.push(format!(
            "[{path}] pre_stop_timeout = \"{}\" — Kubernetes bounds preStop by \
             terminationGracePeriodSeconds instead",
            String::from(timeout)
        ));
    }
    if sidecar.health.is_some() {
        report.dropped.push(format!(
            "[{path}] health — has a K8s equivalent (startupProbe/livenessProbe) but is not \
             exported yet"
        ));
    }
    Container {
        name: sidecar.name.clone(),
        image: sidecar.image.clone().or_else(|| app.image.clone()),
        command: (!sidecar.command.is_empty()).then(|| sidecar.command.clone()),
        args: (!sidecar.args.is_empty()).then(|| sidecar.args.clone()),
        env: env_vars(
            &format!("app.{app_name}.sidecar.{}", sidecar.name),
            &env,
            report,
        ),
        resources: resource_requirements(sidecar.memory.as_ref(), sidecar.cpu.as_ref(), None),
        restart_policy: Some("Always".to_string()),
        lifecycle: lifecycle_of(sidecar.stop_signal, &sidecar.pre_stop),
        ..Container::default()
    }
}

/// Map Reliaburger env vars to Kubernetes `EnvVar`s.
///
/// Encrypted values export as the placeholder `ENCRYPTED_VALUE` — the sealed
/// ciphertext is useless outside the cluster that holds the key, and leaking
/// it would be worse than a placeholder. A placeholder doesn't fail loudly,
/// though: the pod starts with the wrong password. So each one is listed in
/// the report, under `[table]`, as needing a Secret (#703).
fn env_vars(
    table: &str,
    env: &BTreeMap<String, crate::config::types::EnvValue>,
    report: &mut ExportReport,
) -> Option<Vec<EnvVar>> {
    if env.is_empty() {
        return None;
    }
    Some(
        env.iter()
            .map(|(k, v)| {
                let value = match v {
                    crate::config::types::EnvValue::Plain(s) => s.clone(),
                    crate::config::types::EnvValue::Provider(reference) => {
                        report.dropped.push(format!(
                            "[{table}] env {k} — resolved by a secret provider at launch, \
                             exported as the reference; create a Secret and reference it with \
                             valueFrom.secretKeyRef"
                        ));
                        reference.as_str().to_string()
                    }
                    crate::config::types::EnvValue::Encrypted(_) => {
                        report.dropped.push(format!(
                            "[{table}] env {k} — encrypted, exported as the placeholder \
                             ENCRYPTED_VALUE; create a Secret and reference it with \
                             valueFrom.secretKeyRef"
                        ));
                        "ENCRYPTED_VALUE".to_string()
                    }
                };
                EnvVar {
                    name: k.clone(),
                    value: Some(value),
                    ..EnvVar::default()
                }
            })
            .collect(),
    )
}

/// Build Kubernetes resource requests/limits from Reliaburger's ranges.
///
/// `ResourceRange` carries a request and a limit, which map exactly onto
/// Kubernetes' two fields — so unlike most of this exporter the translation
/// is lossless. Reliaburger stores CPU in millicores, which is also
/// Kubernetes' `m` suffix, so the numbers carry across unchanged.
fn resource_requirements(
    memory: Option<&crate::config::types::ResourceRange>,
    cpu: Option<&crate::config::types::ResourceRange>,
    gpu: Option<u32>,
) -> Option<ResourceRequirements> {
    let quantity = |value: String| k8s_openapi::apimachinery::pkg::api::resource::Quantity(value);
    let mut requests: BTreeMap<String, _> = BTreeMap::new();
    let mut limits: BTreeMap<String, _> = BTreeMap::new();
    if let Some(memory) = memory {
        requests.insert("memory".to_string(), quantity(memory.request.to_string()));
        limits.insert("memory".to_string(), quantity(memory.limit.to_string()));
    }
    if let Some(cpu) = cpu {
        requests.insert("cpu".to_string(), quantity(format!("{}m", cpu.request)));
        limits.insert("cpu".to_string(), quantity(format!("{}m", cpu.limit)));
    }
    if let Some(gpu) = gpu.filter(|count| *count > 0) {
        requests.insert("nvidia.com/gpu".to_string(), quantity(gpu.to_string()));
        limits.insert("nvidia.com/gpu".to_string(), quantity(gpu.to_string()));
    }
    if limits.is_empty() {
        return None;
    }
    Some(ResourceRequirements {
        limits: Some(limits),
        requests: Some(requests),
        ..ResourceRequirements::default()
    })
}

/// Parse an autoscale target into a whole percentage for the HPA's
/// `averageUtilization`.
///
/// Accepts the same forms config validation does (`parse_percentage` in
/// `meat::autoscaler`): `"70%"` and the raw fraction `"0.7"` both mean 70.
/// Anything that doesn't land in 1-100 after conversion returns `None` — the
/// caller reports it instead of emitting a `Utilization` metric with no
/// `averageUtilization`, which the API server rejects.
fn parse_target_pct(target: &str) -> Option<i32> {
    let s = target.trim();
    let fraction = if let Some(pct) = s.strip_suffix('%') {
        pct.trim().parse::<f64>().ok().map(|v| v / 100.0)
    } else {
        s.parse::<f64>().ok()
    }?;
    let pct = (fraction * 100.0).round() as i32;
    (1..=100).contains(&pct).then_some(pct)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn parse_config(toml: &str) -> Config {
        Config::parse(toml).unwrap()
    }

    #[test]
    fn export_app_to_deployment_service() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1"
            replicas = 3
            port = 8080
            "#,
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(result.yaml.contains("kind: Deployment"));
        assert!(result.yaml.contains("kind: Service"));
        assert!(result.yaml.contains("myapp:v1"));
        assert!(result.yaml.contains("replicas: 3"));
        assert!(
            result
                .report
                .resources_created
                .iter()
                .any(|r| r.contains("Deployment/web"))
        );
        assert!(
            result
                .report
                .resources_created
                .iter()
                .any(|r| r.contains("Service/web"))
        );
    }

    #[test]
    fn export_daemonset_from_star_replicas() {
        let config = parse_config(
            r#"
            [app.monitoring]
            image = "monitor:v1"
            replicas = "*"
            "#,
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(result.yaml.contains("kind: DaemonSet"));
        assert!(!result.yaml.contains("kind: Deployment"));
    }

    #[test]
    fn export_app_with_ingress() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1"
            port = 8080

            [app.web.ingress]
            host = "myapp.com"
            "#,
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(result.yaml.contains("kind: Ingress"));
        assert!(result.yaml.contains("myapp.com"));
    }

    #[test]
    fn export_app_with_autoscale_produces_hpa() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1"
            replicas = 3

            [app.web.autoscale]
            metric = "cpu"
            target = "70%"
            min = 2
            max = 10
            "#,
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(result.yaml.contains("kind: HorizontalPodAutoscaler"));
        assert!(
            result
                .report
                .resources_created
                .iter()
                .any(|r| r.contains("HorizontalPodAutoscaler"))
        );
    }

    #[test]
    fn export_job_and_cronjob() {
        let config = parse_config(
            r#"
            [job.migrate]
            image = "migrate:v1"
            command = ["npm", "run", "migrate"]

            [job.cleanup]
            image = "cleanup:latest"
            schedule = "0 3 * * *"
            "#,
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(result.yaml.contains("kind: Job"));
        assert!(result.yaml.contains("kind: CronJob"));
    }

    #[test]
    fn export_reports_unsupported_features() {
        let config = parse_config(
            r#"
            [app.web]
            image = "myapp:v1"
            exec = "/usr/bin/myapp"
            "#,
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(
            result
                .report
                .unsupported
                .iter()
                .any(|u| u.contains("exec/script"))
        );
    }

    #[test]
    fn shared_runc_jobs_export_as_ordinary_jobs_and_say_so() {
        let config = parse_config("[job.worker]\nimage='fixture:v1'\nruntime='shared-runc'");
        let result = export_kubernetes(&config).unwrap();
        assert_eq!(result.report.resources_created, vec!["Job/worker"]);
        assert!(result.yaml.contains("image: fixture:v1"));
        assert!(
            result
                .report
                .unsupported
                .iter()
                .any(|u| u.contains("shared-runc") && u.contains("fresh Pod"))
        );
    }

    #[test]
    fn an_apps_and_a_sidecars_pids_limit_are_reported() {
        let config = parse_config(
            "[app.web]\nimage='fixture:v1'\npids=512\n[[app.web.sidecar]]\nname='proxy'\npids=64",
        );
        let unsupported = export_kubernetes(&config).unwrap().report.unsupported;
        assert!(
            unsupported.iter().any(|u| u.starts_with("[app.web] pids")),
            "{unsupported:?}"
        );
        assert!(
            unsupported
                .iter()
                .any(|u| u.starts_with("[app.web.sidecar.proxy] pids")),
            "{unsupported:?}"
        );
    }

    #[test]
    fn a_jobs_pids_limit_is_reported_because_a_pod_spec_cannot_carry_one() {
        let config = parse_config("[job.worker]\nimage='fixture:v1'\npids=512");
        let result = export_kubernetes(&config).unwrap();
        assert_eq!(result.report.resources_created, vec!["Job/worker"]);
        assert!(
            result
                .report
                .unsupported
                .iter()
                .any(|u| u.contains("[job.worker] pids") && u.contains("podPidsLimit")),
            "{:?}",
            result.report.unsupported
        );
        let plain = export_kubernetes(&parse_config("[job.worker]\nimage='fixture:v1'")).unwrap();
        assert!(plain.report.unsupported.is_empty());
    }

    /// #1132: a job's firewall and egress have no field on a Job or its Pod
    /// (NetworkPolicy is a separate resource), so they must be reported, not
    /// silently dropped as they used to be.
    #[test]
    fn a_jobs_firewall_and_egress_are_reported_as_unsupported() {
        let config = parse_config(
            r#"
            [job.fetch]
            image = "fetcher:v1"

            [job.fetch.firewall]
            allow_from = ["web"]

            [job.fetch.egress]
            allow = ["api.example.com:443"]
            "#,
        );
        let result = export_kubernetes(&config).unwrap();
        assert_eq!(result.report.resources_created, vec!["Job/fetch"]);
        let unsupported = &result.report.unsupported;
        for field in ["firewall", "egress"] {
            assert!(
                unsupported
                    .iter()
                    .any(|u| u.contains(&format!("[job.fetch.{field}]"))
                        && u.contains("NetworkPolicy")),
                "{field} missing from {unsupported:?}"
            );
        }
    }

    /// #1132: `overlap` is a CronJob's `concurrencyPolicy`. Reliaburger's
    /// default is `forbid` and Kubernetes' is `Allow`, so an omitted overlap
    /// must still export as `Forbid` or the CronJob would start overlapping.
    #[test]
    fn a_cron_jobs_overlap_exports_as_its_concurrency_policy() {
        for (overlap, expected) in [
            ("overlap = \"allow\"\n", "Allow"),
            ("overlap = \"forbid\"\n", "Forbid"),
            ("", "Forbid"),
        ] {
            let config = parse_config(&format!(
                "[job.cleanup]\nimage = \"cleanup:v1\"\nschedule = \"0 3 * * *\"\n{overlap}"
            ));
            let result = export_kubernetes(&config).unwrap();
            let cron: CronJob = yaml_serde::from_str(&result.yaml).unwrap();
            assert_eq!(
                cron.spec.concurrency_policy.as_deref(),
                Some(expected),
                "overlap {overlap:?}"
            );
            assert!(
                result.report.unsupported.is_empty() && result.report.dropped.is_empty(),
                "{:?}",
                result.report
            );
        }
    }

    /// #1132: Kubernetes has no "replay a run whose worker vanished" switch,
    /// so `replay_unknown` is reported rather than lost.
    #[test]
    fn a_jobs_replay_unknown_is_reported_as_unsupported() {
        let config = parse_config("[job.worker]\nimage='fixture:v1'\nreplay_unknown=true");
        let result = export_kubernetes(&config).unwrap();
        assert!(
            result
                .report
                .unsupported
                .iter()
                .any(|u| u.contains("[job.worker] replay_unknown")),
            "{:?}",
            result.report.unsupported
        );
    }

    #[test]
    fn host_process_jobs_are_reported_but_not_exported_without_an_image() {
        let config = parse_config("[job.backup]\nruntime='process'\nexec='/usr/bin/backup'");
        let result = export_kubernetes(&config).unwrap();
        assert!(result.report.resources_created.is_empty());
        assert!(result.yaml.is_empty(), "{}", result.yaml);
        assert!(
            result
                .report
                .unsupported
                .iter()
                .any(|u| u.contains("[job.backup]") && u.contains("not exported"))
        );
    }

    // -- export fidelity (M28) ------------------------------------------------

    /// M28: `namespace` was dropped, so every exported resource landed in
    /// `default`. Two namespaces' apps of the same name collapsed into one —
    /// the same collision DEP1 fixed inside Reliaburger, reintroduced on the
    /// way out.
    #[test]
    fn export_carries_the_namespace_onto_every_resource() {
        let config = parse_config(
            "[app.web]\nimage = \"web:v1\"\nport = 8080\nnamespace = \"team-a\"\n\n\
             [app.web.ingress]\nhost = \"web.example.com\"\n",
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(
            result.yaml.contains("namespace: team-a"),
            "no namespace in the exported YAML:\n{}",
            result.yaml
        );
        // Deployment, Service AND Ingress must carry it — the Ingress was the
        // one resource that didn't, so it landed in `default` where it could
        // not reach its Service.
        assert_eq!(
            result.yaml.matches("namespace: team-a").count(),
            3,
            "expected the namespace on Deployment, Service and Ingress:\n{}",
            result.yaml
        );
    }

    /// M28: `command` was dropped, so the exported pod ran the image's default
    /// entrypoint — a different workload under the same name.
    #[test]
    fn export_carries_the_command() {
        let config = parse_config(
            "[app.web]\nimage = \"web:v1\"\ncommand = [\"./server\", \"--port=8080\"]\n",
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(
            result.yaml.contains("./server") && result.yaml.contains("--port=8080"),
            "command missing from the export:\n{}",
            result.yaml
        );
    }

    /// M28: resource requests were dropped, so a memory-limited app exported as
    /// an unlimited pod and the K8s scheduler saw a different workload.
    #[test]
    fn export_carries_resource_requests_and_limits() {
        let config = parse_config(
            "[app.web]\nimage = \"web:v1\"\nmemory = \"256Mi-512Mi\"\ncpu = \"100m-500m\"\n",
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(
            result.yaml.contains("resources:"),
            "no resources block:\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("limits:") && result.yaml.contains("requests:"),
            "a range must export both bounds, not one:\n{}",
            result.yaml
        );
        assert!(
            result.yaml.contains("500m"),
            "cpu limit missing:\n{}",
            result.yaml
        );
    }

    /// #1315: a sidecar's health check isn't exported yet, and says so.
    #[test]
    fn a_sidecars_health_check_is_reported_as_dropped() {
        let config = parse_config(
            "[app.web]\nimage = \"web:v1\"\n[[app.web.sidecar]]\nname = \"proxy\"\n\
             [app.web.sidecar.health]\nprotocol = \"tcp\"\nport = 9901\n",
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(
            result
                .report
                .dropped
                .iter()
                .any(|d| d.contains("sidecar.proxy") && d.contains("health")),
            "a sidecar's dropped health check went unreported: {:?}",
            result.report.dropped
        );
    }

    /// What the exporter still can't do must be *said*, not silently omitted —
    /// and said as "not written yet" rather than "Kubernetes can't", which
    /// would send an operator looking for a workaround they don't need.
    #[test]
    fn fields_with_a_k8s_equivalent_are_reported_as_dropped() {
        let config = parse_config(
            "[app.web]\nimage = \"web:v1\"\nport = 8080\n\n[app.web.health]\npath = \"/healthz\"\n",
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(
            result.report.dropped.iter().any(|d| d.contains("health")),
            "a dropped health check went unreported: {:?}",
            result.report.dropped
        );
        assert!(
            !result
                .report
                .unsupported
                .iter()
                .any(|u| u.contains("health")),
            "health has a K8s equivalent, so it must not be called unsupported"
        );
        // The report renders both sections distinctly.
        let rendered = result.report.to_string();
        assert!(rendered.contains("Not exported yet"), "{rendered}");
    }

    #[test]
    fn a_fully_exportable_app_reports_nothing_dropped() {
        let config = parse_config("[app.web]\nimage = \"web:v1\"\nport = 8080\n");
        let result = export_kubernetes(&config).unwrap();
        assert!(
            result.report.dropped.is_empty(),
            "reported drops for an app that exports cleanly: {:?}",
            result.report.dropped
        );
    }

    /// The module doc always promised "Namespaces produce Namespace and
    /// ResourceQuota"; until this test every quota field was silently dropped.
    #[test]
    fn namespace_quota_fields_export_as_a_resource_quota() {
        let config = parse_config(
            r#"
            [namespace.team-a]
            cpu = "8000m"
            memory = "16Gi"
            gpu = 2
            max_apps = 5
            max_replicas = 20
            "#,
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(
            result.yaml.contains("kind: ResourceQuota"),
            "no ResourceQuota emitted:\n{}",
            result.yaml
        );
        assert!(result.yaml.contains("limits.cpu"), "{}", result.yaml);
        assert!(result.yaml.contains("8000m"), "{}", result.yaml);
        assert!(result.yaml.contains("limits.memory"), "{}", result.yaml);
        assert!(result.yaml.contains("16Gi"), "{}", result.yaml);
        assert!(
            result.yaml.contains("requests.nvidia.com/gpu"),
            "{}",
            result.yaml
        );
        // The quota itself must live inside the namespace it constrains.
        assert!(
            result.yaml.contains("namespace: team-a"),
            "the ResourceQuota must be namespaced:\n{}",
            result.yaml
        );
        // The two caps K8s genuinely cannot express are said, not dropped.
        assert!(
            result
                .report
                .unsupported
                .iter()
                .any(|u| u.contains("max_apps")),
            "{:?}",
            result.report.unsupported
        );
        assert!(
            result
                .report
                .unsupported
                .iter()
                .any(|u| u.contains("max_replicas")),
            "{:?}",
            result.report.unsupported
        );
    }

    #[test]
    fn namespace_without_quota_fields_emits_no_resource_quota() {
        let config = parse_config("[namespace.team-b]\n");
        let result = export_kubernetes(&config).unwrap();
        assert!(result.yaml.contains("kind: Namespace"));
        assert!(
            !result.yaml.contains("kind: ResourceQuota"),
            "an empty namespace must not emit a quota:\n{}",
            result.yaml
        );
    }

    /// The job exporter used to keep only image + command: a job with a memory
    /// limit and database credentials exported as an unlimited pod with no
    /// environment.
    #[test]
    fn job_export_carries_env_and_resources() {
        let config = parse_config(
            r#"
            [job.migrate]
            image = "migrate:v1"
            command = ["npm", "run", "migrate"]
            memory = "128Mi-256Mi"
            cpu = "100m-200m"

            [job.migrate.env]
            DATABASE_URL = "postgres://db/main"
            "#,
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(result.yaml.contains("DATABASE_URL"), "{}", result.yaml);
        assert!(
            result.yaml.contains("postgres://db/main"),
            "{}",
            result.yaml
        );
        // ResourceRange stores memory in bytes; 256Mi = 268435456 (a valid
        // K8s quantity, matching what the app path exports).
        assert!(result.yaml.contains("268435456"), "{}", result.yaml);
        assert!(result.yaml.contains("200m"), "{}", result.yaml);
    }

    /// A DaemonSet has no scale subresource — the old export emitted an HPA
    /// whose scaleTargetRef pointed at a Deployment that doesn't exist.
    #[test]
    fn daemonset_autoscale_reports_instead_of_emitting_an_hpa() {
        let config = parse_config(
            r#"
            [app.monitor]
            image = "monitor:v1"
            replicas = "*"

            [app.monitor.autoscale]
            metric = "cpu"
            target = "70%"
            min = 1
            max = 5
            "#,
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(
            !result.yaml.contains("kind: HorizontalPodAutoscaler"),
            "an HPA cannot target a DaemonSet:\n{}",
            result.yaml
        );
        assert!(
            result
                .report
                .unsupported
                .iter()
                .any(|u| u.contains("scale subresource")),
            "{:?}",
            result.report.unsupported
        );
    }

    /// Config validation accepts both "70%" and the raw fraction "0.7"
    /// (`parse_percentage`); the exporter used to emit `type: Utilization`
    /// with no `averageUtilization` for the fraction form, which the API
    /// server rejects.
    #[test]
    fn autoscale_target_forms_both_export_average_utilization() {
        for target in ["\"70%\"", "\"0.7\""] {
            let config = parse_config(&format!(
                "[app.web]\nimage = \"web:v1\"\nreplicas = 3\n\n\
                 [app.web.autoscale]\nmetric = \"cpu\"\ntarget = {target}\nmin = 2\nmax = 10\n",
            ));
            let result = export_kubernetes(&config).unwrap();
            assert!(
                result.yaml.contains("averageUtilization: 70"),
                "target {target} must export averageUtilization 70:\n{}",
                result.yaml
            );
        }
    }

    #[test]
    fn unparseable_autoscale_target_omits_the_metric_and_reports() {
        let config = parse_config(
            "[app.web]\nimage = \"web:v1\"\nreplicas = 3\n\n\
             [app.web.autoscale]\nmetric = \"cpu\"\ntarget = \"banana\"\nmin = 2\nmax = 10\n",
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(result.yaml.contains("kind: HorizontalPodAutoscaler"));
        assert!(
            !result.yaml.contains("Utilization"),
            "no metric may be emitted for an unconvertible target:\n{}",
            result.yaml
        );
        assert!(
            result
                .report
                .unsupported
                .iter()
                .any(|u| u.contains("could not convert")),
            "{:?}",
            result.report.unsupported
        );
    }

    /// #703: only `command` used to reach the container, so Redis's
    /// `--maxmemory 64mb --save ""` vanished and the image's user and
    /// directory came back as the image defaults.
    #[test]
    fn export_keeps_args_working_dir_and_user() {
        let config = parse_config(
            r#"
            [app.redis]
            image = "redis:8"
            command = ["redis-server"]
            args = ["--maxmemory", "64mb", "--save", ""]
            working_dir = "/data"
            run_as_user = 999
            run_as_group = 1000
            "#,
        );
        let result = export_kubernetes(&config).unwrap();
        let deployment: Deployment = yaml_serde::from_str(&result.yaml).unwrap();
        let pod = deployment.spec.unwrap().template.spec.unwrap();
        let container = &pod.containers[0];
        assert_eq!(container.command, Some(vec!["redis-server".to_string()]));
        assert_eq!(
            container.args,
            Some(vec![
                "--maxmemory".to_string(),
                "64mb".to_string(),
                "--save".to_string(),
                String::new(),
            ])
        );
        assert_eq!(container.working_dir.as_deref(), Some("/data"));
        let security = container.security_context.as_ref().unwrap();
        assert_eq!(security.run_as_user, Some(999));
        assert_eq!(security.run_as_group, Some(1000));
    }

    #[test]
    fn export_reports_encrypted_values() {
        let config = parse_config(
            r#"
            [app.web]
            image = "web:v1"
            env = { DB_PASSWORD = "ENC[AGE:abc123]", MODE = "fast" }

            [job.backup]
            image = "backup:v1"
            env = { S3_SECRET = "ENC[AGE:def456]" }
            "#,
        );
        let result = export_kubernetes(&config).unwrap();
        assert!(!result.yaml.contains("abc123"), "ciphertext never leaks");
        for (table, variable) in [("app.web", "DB_PASSWORD"), ("job.backup", "S3_SECRET")] {
            assert!(
                result
                    .report
                    .dropped
                    .iter()
                    .any(|d| d.contains(&format!("[{table}]"))
                        && d.contains(variable)
                        && d.contains("Secret")),
                "{variable} must be reported as needing a Secret: {:?}",
                result.report.dropped
            );
        }
        assert!(
            !result.report.dropped.iter().any(|d| d.contains("MODE")),
            "{:?}",
            result.report.dropped
        );
    }

    #[test]
    fn export_maps_job_attempts_and_timeout() {
        let config = parse_config(
            r#"
            [job.migrate]
            image = "migrate:v1"
            command = ["migrate"]
            max_attempts = 3
            task_timeout_secs = 300
            "#,
        );
        let result = export_kubernetes(&config).unwrap();
        let job: Job = yaml_serde::from_str(&result.yaml).unwrap();
        let spec = job.spec.unwrap();
        assert_eq!(spec.backoff_limit, Some(2));
        let pod = spec.template.spec.unwrap();
        assert_eq!(pod.active_deadline_seconds, Some(300));
    }
}
