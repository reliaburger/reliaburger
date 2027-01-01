//! What a cluster's configuration export holds (#2108).
//!
//! `relish cluster export` asks `POST /v1/cluster/export` for everything a
//! person declared: apps, scheduled jobs, namespaces with their quotas,
//! permissions, policies and failover addresses, each as the spec `relish apply` takes. It's a
//! logical export, not a copy of Raft state, so a fresh cluster on a newer
//! release can apply it whatever its own formats are.
//!
//! Two passes, both pure. [`export_from`] reads desired state, with each
//! secret still sealed to the cluster's keys. [`seal_secrets`] then either
//! drops every secret or opens it and seals it again to a key the operator
//! supplied (maintainer, 6 December 2026). Plaintext lives only inside that
//! second call, so the answer never carries a readable secret. Everything
//! the export can't carry is named in [`ClusterExport::left_out`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::config::job::JobSpec;
use crate::config::{AppSpec, EnvValue, NamespaceSpec, PermissionSpec, PolicySpec};
use crate::council::types::DesiredState;
use crate::meat::job::JobDefinition;
use crate::sesame::secret::{SecretError, decrypt_secret, encrypt_secret};

/// What `POST /v1/cluster/export` takes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportRequest {
    /// The age public key (`age1…`) to seal secrets to. Without one the
    /// export leaves every secret out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seal_to: Option<String>,
}

/// A cluster's configuration, as `POST /v1/cluster/export` answers it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClusterExport {
    /// Declared namespaces, with their quotas.
    pub namespaces: BTreeMap<String, NamespaceSpec>,
    /// Declared permission grants.
    pub permissions: BTreeMap<String, PermissionSpec>,
    /// Declared policies.
    pub policies: BTreeMap<String, PolicySpec>,
    /// Declared failover addresses, without who holds them (#2109).
    #[serde(default)]
    pub addresses: BTreeMap<String, crate::address::AddressSpec>,
    /// Apps by namespace, then name, each as it was declared.
    pub apps: BTreeMap<String, BTreeMap<String, AppSpec>>,
    /// Scheduled jobs by namespace, then name, each as it was declared.
    pub jobs: BTreeMap<String, BTreeMap<String, JobSpec>>,
    /// The public key the secrets are sealed to; `None` when they were
    /// left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_to: Option<String>,
    /// What the export doesn't carry, kind by kind.
    pub left_out: Vec<LeftOut>,
}

/// One kind of thing the export left out, and which ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftOut {
    /// What was left out.
    pub kind: LeftOutKind,
    /// The ones left out, such as `app prod/api env.DB_PASSWORD`. Empty for
    /// a kind of state the export never carries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}

/// The kinds of thing an export leaves out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftOutKind {
    /// Secrets, when the export had no key to seal them to.
    Secret,
    /// Secrets the cluster can't open any more.
    UnreadableSecret,
    /// Jobs without a schedule: applying one runs it again.
    OneShotJob,
    /// `run_before` hooks: the cluster doesn't keep which apps they precede.
    HookJob,
    /// Scheduled work TOML can't describe, such as a scheduled task array.
    UnexpressibleJob,
    /// Apps stopped with `relish stop`, exported with their replicas.
    StoppedApp,
    /// Replica counts the autoscaler set.
    AutoscaleAdjustment,
    /// The GitOps repository and its credentials.
    GitOpsSettings,
    /// API tokens and join tokens.
    Tokens,
    /// Deploy history and rollback targets.
    DeployHistory,
    /// Volumes' data and their snapshots.
    VolumeData,
    /// Images in the built-in registry.
    RegistryImages,
    /// Job runs and their results.
    JobRuns,
    /// Logs, metrics, events and the audit log.
    Observability,
    /// Agent proposals and leases.
    ProposalsAndLeases,
    /// The cluster's CAs, keys and node identities.
    ClusterIdentity,
}

impl LeftOutKind {
    /// Kinds of state the export never carries, listed in every export.
    pub const ALWAYS: [LeftOutKind; 8] = [
        LeftOutKind::Tokens,
        LeftOutKind::DeployHistory,
        LeftOutKind::VolumeData,
        LeftOutKind::RegistryImages,
        LeftOutKind::JobRuns,
        LeftOutKind::Observability,
        LeftOutKind::ProposalsAndLeases,
        LeftOutKind::ClusterIdentity,
    ];

    /// What was left out and why, in a line.
    pub fn reason(self) -> &'static str {
        match self {
            LeftOutKind::Secret => {
                "secrets: no --seal-to key, so these values were dropped from their env"
            }
            LeftOutKind::UnreadableSecret => {
                "secrets the cluster can't decrypt any more, dropped from their env"
            }
            LeftOutKind::OneShotJob => "one-shot jobs: applying one would run it again",
            LeftOutKind::HookJob => {
                "deploy hooks: the cluster doesn't keep which apps they run before; \
                 declare them with their apps again"
            }
            LeftOutKind::UnexpressibleJob => "scheduled work a job table can't describe",
            LeftOutKind::StoppedApp => {
                "stopped apps: exported with their replicas, so they start on the new cluster"
            }
            LeftOutKind::AutoscaleAdjustment => {
                "autoscaler adjustments: apps start from their declared replicas"
            }
            LeftOutKind::GitOpsSettings => {
                "GitOps settings: set them again with `relish gitops set`"
            }
            LeftOutKind::Tokens => "API tokens and join tokens",
            LeftOutKind::DeployHistory => "deploy history and rollback targets",
            LeftOutKind::VolumeData => "volumes' data and snapshots",
            LeftOutKind::RegistryImages => "images in the built-in registry",
            LeftOutKind::JobRuns => "job runs and their results",
            LeftOutKind::Observability => "logs, metrics, events and the audit log",
            LeftOutKind::ProposalsAndLeases => "agent proposals and leases",
            LeftOutKind::ClusterIdentity => "the cluster's CAs, keys and node identities",
        }
    }
}

/// How [`seal_secrets`] treats each secret.
pub enum Sealing<'a> {
    /// Drop every secret and name it.
    LeaveOut,
    /// Open each secret with its namespace's keys and seal it to
    /// `public_key`.
    SealTo {
        /// The operator's age public key.
        public_key: &'a str,
        /// The keys that open each namespace's values, newest first.
        identities: &'a BTreeMap<String, Vec<age::x25519::Identity>>,
    },
}

/// Read the declared configuration out of `desired`, with secrets still
/// sealed to the cluster. Jobs come from the replicated job catalogue.
pub fn collect_export(desired: &DesiredState) -> ClusterExport {
    let jobs = desired.task_arrays.jobs();
    export_from(
        desired,
        jobs.definitions()
            .map(|(key, record)| (key, &record.definition)),
    )
}

/// [`collect_export`] with the job definitions given apart, keyed
/// `namespace/name` as the catalogue keys them.
pub fn export_from<'a>(
    desired: &DesiredState,
    definitions: impl IntoIterator<Item = (&'a str, &'a JobDefinition)>,
) -> ClusterExport {
    let mut export = ClusterExport {
        namespaces: desired.namespaces.clone(),
        permissions: desired.permissions.clone(),
        policies: desired.policies.clone(),
        addresses: desired.addresses.specs(),
        ..ClusterExport::default()
    };
    for (id, stored) in desired.apps.iter() {
        // The declared spec, so policy defaults and digest binding happen
        // again on the new cluster rather than arriving baked in.
        let mut spec = desired.declared_apps.get(id).unwrap_or(stored).clone();
        spec.namespace = Some(id.namespace.clone());
        export
            .apps
            .entry(id.namespace.clone())
            .or_default()
            .insert(id.name.clone(), spec);
    }

    let mut one_shot = Vec::new();
    let mut hooks = Vec::new();
    let mut unexpressible = Vec::new();
    for (key, definition) in definitions {
        let Some((namespace, name)) = key.split_once('/') else {
            unexpressible.push(key.to_string());
            continue;
        };
        if definition.hook {
            hooks.push(format!("job {key}"));
            continue;
        }
        if definition.cron.is_none() {
            one_shot.push(format!("job {key}"));
            continue;
        }
        if !expressible(definition) {
            unexpressible.push(format!("job {key}"));
            continue;
        }
        let mut spec = definition.declared_spec();
        spec.namespace = Some(namespace.to_string());
        export
            .jobs
            .entry(namespace.to_string())
            .or_default()
            .insert(name.to_string(), spec);
    }

    let stopped: Vec<String> = desired
        .stopped_apps
        .iter()
        .map(|id| format!("app {}/{}", id.namespace, id.name))
        .collect();
    let autoscaled: Vec<String> = desired
        .autoscale_overrides
        .iter()
        .map(|scaled| format!("app {} at {} replicas", scaled.app, scaled.replicas))
        .collect();

    let mut left_out = Vec::new();
    push_items(&mut left_out, LeftOutKind::OneShotJob, one_shot);
    push_items(&mut left_out, LeftOutKind::HookJob, hooks);
    push_items(&mut left_out, LeftOutKind::UnexpressibleJob, unexpressible);
    push_items(&mut left_out, LeftOutKind::StoppedApp, stopped);
    push_items(&mut left_out, LeftOutKind::AutoscaleAdjustment, autoscaled);
    if desired.gitops_config.is_some() {
        left_out.push(LeftOut {
            kind: LeftOutKind::GitOpsSettings,
            items: Vec::new(),
        });
    }
    left_out.extend(LeftOutKind::ALWAYS.into_iter().map(|kind| LeftOut {
        kind,
        items: Vec::new(),
    }));
    export.left_out = left_out;
    export
}

/// A scheduled definition a `[job.X]` table describes exactly: turning it
/// back into a job spec and in again gives the same definition.
fn expressible(definition: &JobDefinition) -> bool {
    let mut again = JobDefinition::from_spec(definition.to_spec());
    again.declared_image = definition.declared_image.clone();
    again == *definition
}

fn push_items(left_out: &mut Vec<LeftOut>, kind: LeftOutKind, items: Vec<String>) {
    if !items.is_empty() {
        left_out.push(LeftOut { kind, items });
    }
}

/// Drop every secret in `export`, or seal each one again to the operator's
/// key. A value none of its namespace's keys opens is dropped and named.
///
/// Secrets are the `ENC[AGE:…]` values in an app's, init container's,
/// sidecar's or job's `env`. A provider reference (`PROVIDER[…]`) names
/// where a secret lives, not the secret, so it stays as it is.
pub fn seal_secrets(
    mut export: ClusterExport,
    sealing: &Sealing<'_>,
) -> Result<ClusterExport, SecretError> {
    let mut dropped = Vec::new();
    let mut unreadable = Vec::new();
    let no_identities = Vec::new();
    for (namespace, apps) in &mut export.apps {
        let identities = namespace_keys(sealing, namespace, &no_identities);
        for (name, spec) in apps {
            let label = format!("app {namespace}/{name}");
            let mut reseal = |env: &mut BTreeMap<String, EnvValue>, path: String| {
                reseal_env(
                    env,
                    &path,
                    sealing,
                    identities,
                    &mut dropped,
                    &mut unreadable,
                )
            };
            reseal(&mut spec.env, format!("{label} env"))?;
            for (index, init) in spec.init.iter_mut().enumerate() {
                reseal(&mut init.env, format!("{label} init.{index}.env"))?;
            }
            for sidecar in &mut spec.sidecar {
                let path = format!("{label} sidecar.{}.env", sidecar.name);
                reseal(&mut sidecar.env, path)?;
            }
        }
    }
    for (namespace, jobs) in &mut export.jobs {
        let identities = namespace_keys(sealing, namespace, &no_identities);
        for (name, spec) in jobs {
            let path = format!("job {namespace}/{name} env");
            reseal_env(
                &mut spec.env,
                &path,
                sealing,
                identities,
                &mut dropped,
                &mut unreadable,
            )?;
        }
    }
    export.sealed_to = match sealing {
        Sealing::LeaveOut => None,
        Sealing::SealTo { public_key, .. } => Some((*public_key).to_string()),
    };
    // Secrets lead the report: they're what an operator most needs to see.
    let mut left_out = Vec::new();
    push_items(&mut left_out, LeftOutKind::Secret, dropped);
    push_items(&mut left_out, LeftOutKind::UnreadableSecret, unreadable);
    left_out.append(&mut export.left_out);
    export.left_out = left_out;
    Ok(export)
}

fn namespace_keys<'a>(
    sealing: &'a Sealing<'_>,
    namespace: &str,
    none: &'a Vec<age::x25519::Identity>,
) -> &'a [age::x25519::Identity] {
    match sealing {
        Sealing::LeaveOut => none,
        Sealing::SealTo { identities, .. } => identities.get(namespace).unwrap_or(none),
    }
}

fn reseal_env(
    env: &mut BTreeMap<String, EnvValue>,
    path: &str,
    sealing: &Sealing<'_>,
    identities: &[age::x25519::Identity],
    dropped: &mut Vec<String>,
    unreadable: &mut Vec<String>,
) -> Result<(), SecretError> {
    let secrets: Vec<String> = env
        .iter()
        .filter(|(_, value)| value.is_encrypted())
        .map(|(key, _)| key.clone())
        .collect();
    for key in secrets {
        let Some(EnvValue::Encrypted(sealed)) = env.remove(&key) else {
            continue;
        };
        let Sealing::SealTo { public_key, .. } = sealing else {
            dropped.push(format!("{path}.{key}"));
            continue;
        };
        let Some(plaintext) = identities
            .iter()
            .find_map(|identity| decrypt_secret(&sealed, identity).ok())
        else {
            unreadable.push(format!("{path}.{key}"));
            continue;
        };
        env.insert(
            key,
            EnvValue::Encrypted(encrypt_secret(&plaintext, public_key)?),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::types::AppId;

    fn desired_with(manifest: &str) -> DesiredState {
        let config = crate::config::Config::parse(manifest).unwrap();
        let mut desired = DesiredState {
            namespaces: config.namespace,
            permissions: config.permission,
            policies: config.policy,
            ..DesiredState::default()
        };
        for (name, spec) in config.app {
            let id = AppId::new(&name, spec.namespace.as_deref().unwrap_or("default"));
            desired.apps.insert(id, spec);
        }
        desired
    }

    fn definitions(manifest: &str) -> Vec<(String, JobDefinition)> {
        crate::config::Config::parse(manifest)
            .unwrap()
            .job
            .into_iter()
            .map(|(name, spec)| {
                let namespace = spec.namespace.clone().unwrap_or_else(|| "default".into());
                (
                    format!("{namespace}/{name}"),
                    JobDefinition::from_spec(spec),
                )
            })
            .collect()
    }

    fn export(desired: &DesiredState, jobs: &[(String, JobDefinition)]) -> ClusterExport {
        export_from(desired, jobs.iter().map(|(key, def)| (key.as_str(), def)))
    }

    fn kinds(export: &ClusterExport) -> Vec<LeftOutKind> {
        export.left_out.iter().map(|entry| entry.kind).collect()
    }

    fn items(export: &ClusterExport, kind: LeftOutKind) -> Vec<String> {
        export
            .left_out
            .iter()
            .find(|entry| entry.kind == kind)
            .map(|entry| entry.items.clone())
            .unwrap_or_default()
    }

    #[test]
    fn every_declared_kind_goes_in_with_apps_grouped_by_namespace() {
        let desired = desired_with(
            "[namespace.prod]\ncpu = '8000m'\nmax_apps = 10\n\
             [permission.deployers]\nactions = ['deploy']\nnamespaces = ['prod']\n\
             [policy.no-latest]\ndeny = \"app.image.endsWith(':latest')\"\nmessage = 'pin it'\n\
             [app.web]\nimage = 'web:v1'\nnamespace = 'prod'\n\
             [app.api]\nimage = 'api:v1'\n",
        );
        let export = export(&desired, &[]);
        assert_eq!(export.namespaces["prod"].max_apps, Some(10));
        assert!(export.permissions.contains_key("deployers"));
        assert!(export.policies.contains_key("no-latest"));
        assert_eq!(export.apps["prod"]["web"].image.as_deref(), Some("web:v1"));
        // An app with no namespace of its own is written with `default`.
        assert_eq!(
            export.apps["default"]["api"].namespace.as_deref(),
            Some("default")
        );
    }

    /// #2109: failover addresses are cluster facts `relish apply` takes,
    /// so they go in; who holds one doesn't, and one being removed is
    /// already gone as far as the operator is concerned.
    #[test]
    fn failover_addresses_go_in_without_their_holders() {
        use crate::address::{AddressChange, AddressSpec};
        let mut desired = DesiredState::default();
        for (name, network) in [("front", "192.168.1.50/24"), ("old", "192.168.1.60/24")] {
            desired
                .addresses
                .apply(&AddressChange::Declare {
                    name: name.parse().unwrap(),
                    spec: AddressSpec {
                        network: network.parse().unwrap(),
                        serves: crate::address::AddressPurpose::Ingress,
                    },
                })
                .unwrap();
        }
        desired
            .addresses
            .apply(&AddressChange::Grant {
                name: "old".parse().unwrap(),
                node: crate::meat::NodeId("n1".into()),
                generation: 0,
                at_unix_ms: 0,
            })
            .unwrap();
        desired
            .addresses
            .apply(&AddressChange::Remove {
                name: "old".parse().unwrap(),
            })
            .unwrap();
        let export = export(&desired, &[]);
        assert_eq!(
            export.addresses.keys().collect::<Vec<_>>(),
            ["front"],
            "an address being removed was exported"
        );
        assert_eq!(
            export.addresses["front"].network.to_string(),
            "192.168.1.50/24"
        );
    }

    #[test]
    fn an_app_is_exported_as_declared_not_as_the_cluster_filled_it_in() {
        let mut desired = desired_with("[app.web]\nimage = 'web:v1'\n");
        let id = AppId::new("web", "default");
        let declared = desired.apps.get(&id).unwrap().clone();
        let mut stored = declared.clone();
        stored.image = Some(format!("web:v1@sha256:{}", "a".repeat(64)));
        desired.apps.insert(id.clone(), stored);
        desired.declared_apps.insert(id, declared);
        let export = export(&desired, &[]);
        assert_eq!(
            export.apps["default"]["web"].image.as_deref(),
            Some("web:v1")
        );
    }

    #[test]
    fn a_scheduled_job_goes_in_and_one_shot_jobs_and_hooks_are_named() {
        let jobs = definitions(
            "[job.nightly]\nimage = 'report:v1'\nschedule = '0 3 * * *'\nnamespace = 'prod'\n\
             [job.migrate]\nimage = 'migrate:v1'\n\
             [job.seed]\nimage = 'seed:v1'\nrun_before = ['app.web']\n",
        );
        let export = export(&DesiredState::default(), &jobs);
        let nightly = &export.jobs["prod"]["nightly"];
        assert_eq!(nightly.schedule.as_deref(), Some("0 3 * * *"));
        assert_eq!(nightly.namespace.as_deref(), Some("prod"));
        assert_eq!(export.jobs.len(), 1, "{:?}", export.jobs);
        assert_eq!(
            items(&export, LeftOutKind::OneShotJob),
            ["job default/migrate"]
        );
        assert_eq!(items(&export, LeftOutKind::HookJob), ["job default/seed"]);
    }

    #[test]
    fn a_scheduled_task_array_is_named_rather_than_squeezed_into_a_job() {
        let mut jobs = definitions("[job.fan]\nimage = 'fan:v1'\nschedule = '0 * * * *'\n");
        jobs[0].1.tasks = crate::meat::task_array::TaskArraySpec::with_count(8);
        let export = export(&DesiredState::default(), &jobs);
        assert!(export.jobs.is_empty());
        assert_eq!(
            items(&export, LeftOutKind::UnexpressibleJob),
            ["job default/fan"]
        );
    }

    #[test]
    fn stopped_and_autoscaled_apps_are_named_and_state_is_always_listed() {
        let mut desired = desired_with("[app.web]\nimage = 'web:v1'\n");
        desired.stopped_apps.insert(AppId::new("web", "default"));
        desired
            .autoscale_overrides
            .push(crate::council::types::AutoscaleOverride {
                app: AppId::new("web", "default"),
                replicas: 5,
                reason: "cpu above target".into(),
            });
        let export = export(&desired, &[]);
        assert_eq!(items(&export, LeftOutKind::StoppedApp), ["app default/web"]);
        assert_eq!(
            items(&export, LeftOutKind::AutoscaleAdjustment),
            ["app default/web at 5 replicas"]
        );
        for kind in LeftOutKind::ALWAYS {
            assert!(kinds(&export).contains(&kind), "{kind:?} missing");
        }
        assert!(!kinds(&export).contains(&LeftOutKind::GitOpsSettings));
    }

    const SECRET: &str = "correct-horse-battery-staple";

    fn sealed_app_state(cluster_key: &str) -> DesiredState {
        let sealed = encrypt_secret(SECRET, cluster_key).unwrap();
        desired_with(&format!(
            "[app.api]\nimage = 'api:v1'\nnamespace = 'prod'\n\
             [app.api.env]\nLOG_LEVEL = 'debug'\nDB_PASSWORD = '{sealed}'\n\
             VAULT = 'PROVIDER[vault:kv/api]'\n\
             [[app.api.init]]\nimage = 'init:v1'\n\
             [app.api.init.env]\nINIT_TOKEN = '{sealed}'\n\
             [[app.api.sidecar]]\nname = 'proxy'\nimage = 'proxy:v1'\n\
             [app.api.sidecar.env]\nPROXY_KEY = '{sealed}'\n"
        ))
    }

    #[test]
    fn without_a_key_every_secret_is_dropped_and_named_and_the_rest_stays() {
        let cluster = crate::sesame::age_classic::generate_identity();
        let desired = sealed_app_state(&cluster.to_public().to_string());
        let export = seal_secrets(export(&desired, &[]), &Sealing::LeaveOut).unwrap();
        let api = &export.apps["prod"]["api"];
        assert!(!api.env.contains_key("DB_PASSWORD"));
        assert_eq!(api.env["LOG_LEVEL"], EnvValue::Plain("debug".into()));
        assert!(api.env["VAULT"].is_provider());
        assert!(api.init[0].env.is_empty());
        assert!(api.sidecar[0].env.is_empty());
        assert_eq!(export.sealed_to, None);
        assert_eq!(
            items(&export, LeftOutKind::Secret),
            [
                "app prod/api env.DB_PASSWORD",
                "app prod/api init.0.env.INIT_TOKEN",
                "app prod/api sidecar.proxy.env.PROXY_KEY",
            ]
        );
        assert_eq!(kinds(&export)[0], LeftOutKind::Secret);
    }

    #[test]
    fn with_a_key_every_secret_is_sealed_to_it_and_no_plaintext_is_in_the_answer() {
        let cluster = crate::sesame::age_classic::generate_identity();
        let operator = crate::sesame::age_classic::generate_identity();
        let operator_key = operator.to_public().to_string();
        let desired = sealed_app_state(&cluster.to_public().to_string());
        let identities = BTreeMap::from([("prod".to_string(), vec![cluster])]);
        let export = seal_secrets(
            export(&desired, &[]),
            &Sealing::SealTo {
                public_key: &operator_key,
                identities: &identities,
            },
        )
        .unwrap();
        let api = &export.apps["prod"]["api"];
        for value in [
            &api.env["DB_PASSWORD"],
            &api.init[0].env["INIT_TOKEN"],
            &api.sidecar[0].env["PROXY_KEY"],
        ] {
            assert_eq!(decrypt_secret(value.as_str(), &operator).unwrap(), SECRET);
        }
        assert_eq!(export.sealed_to.as_deref(), Some(operator_key.as_str()));
        assert!(items(&export, LeftOutKind::Secret).is_empty());
        let answer = serde_json::to_string(&export).unwrap();
        assert!(!answer.contains(SECRET));
    }

    #[test]
    fn a_secret_no_key_opens_is_named_as_unreadable() {
        let lost = crate::sesame::age_classic::generate_identity();
        let operator = crate::sesame::age_classic::generate_identity();
        let operator_key = operator.to_public().to_string();
        let desired = sealed_app_state(&lost.to_public().to_string());
        let identities = BTreeMap::from([(
            "prod".to_string(),
            vec![crate::sesame::age_classic::generate_identity()],
        )]);
        let export = seal_secrets(
            export(&desired, &[]),
            &Sealing::SealTo {
                public_key: &operator_key,
                identities: &identities,
            },
        )
        .unwrap();
        assert!(!export.apps["prod"]["api"].env.contains_key("DB_PASSWORD"));
        assert_eq!(
            items(&export, LeftOutKind::UnreadableSecret)[0],
            "app prod/api env.DB_PASSWORD"
        );
    }

    #[test]
    fn a_scheduled_jobs_secret_is_sealed_too() {
        let cluster = crate::sesame::age_classic::generate_identity();
        let operator = crate::sesame::age_classic::generate_identity();
        let operator_key = operator.to_public().to_string();
        let sealed = encrypt_secret(SECRET, &cluster.to_public().to_string()).unwrap();
        let jobs = definitions(&format!(
            "[job.nightly]\nimage = 'report:v1'\nschedule = '0 3 * * *'\n\
             [job.nightly.env]\nTOKEN = '{sealed}'\n"
        ));
        let identities = BTreeMap::from([("default".to_string(), vec![cluster])]);
        let export = seal_secrets(
            export(&DesiredState::default(), &jobs),
            &Sealing::SealTo {
                public_key: &operator_key,
                identities: &identities,
            },
        )
        .unwrap();
        let token = &export.jobs["default"]["nightly"].env["TOKEN"];
        assert_eq!(decrypt_secret(token.as_str(), &operator).unwrap(), SECRET);
    }
}
