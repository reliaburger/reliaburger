use super::Config;
/// Validation for parsed configuration.
///
/// Validation runs as a separate pass after TOML parsing succeeds.
/// This separation gives TOML errors line numbers and domain errors
/// meaningful context.
use super::error::ConfigError;
use super::node::NodeConfig;
use super::types::{parse_byte_size, parse_cpu_millicores};

/// Whether a workload or namespace is a non-empty lowercase DNS label.
pub(crate) fn valid_workload_label(value: &str) -> bool {
    let bytes = value.as_bytes();
    let edge = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    !bytes.is_empty()
        && bytes.len() <= 63
        && edge(bytes[0])
        && edge(bytes[bytes.len() - 1])
        && bytes.iter().all(|byte| edge(*byte) || *byte == b'-')
}

fn validate_label(value: &str, context: &str, field: &str) -> Result<(), ConfigError> {
    if valid_workload_label(value) {
        return Ok(());
    }
    Err(ConfigError::Validation {
        field: field.into(),
        context: context.into(),
        reason: format!(
            "{value:?} must be a lowercase DNS label of 1–63 bytes, with letters or digits at both ends and only letters, digits or hyphens within"
        ),
    })
}

impl Config {
    /// Validate the parsed configuration.
    ///
    /// Returns the first error found. Call after `from_str` or `from_file`.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.validate_against(&[])
    }

    /// Check all local semantics before a request reaches live admission.
    /// Namespace existence is resolved from authoritative cluster state later.
    pub fn validate_intrinsic(&self) -> Result<(), ConfigError> {
        self.validate_with_namespace_context(None)
    }

    /// Validate identity labels and refuse app/job runtime identity collisions.
    pub(crate) fn validate_workload_names(&self) -> Result<(), ConfigError> {
        for name in self.namespace.keys() {
            validate_label(name, "namespace declaration", "name")?;
        }
        for (name, job) in &self.job {
            validate_label(name, "job", "name")?;
            validate_label(
                job.namespace.as_deref().unwrap_or("default"),
                name,
                "namespace",
            )?;
        }
        for (name, app) in &self.app {
            validate_label(name, "app", "name")?;
            let namespace = app.namespace.as_deref().unwrap_or("default");
            validate_label(namespace, name, "namespace")?;
            if let Some(job) = self.job.get(name)
                && job.namespace.as_deref().unwrap_or("default") == namespace
            {
                return Err(ConfigError::Validation {
                    field: format!("job.{name}"),
                    context: namespace.into(),
                    reason: "apps and jobs must use distinct names within a namespace".into(),
                });
            }
        }
        Ok(())
    }

    /// A prerequisite must gate an app in this same submission and namespace.
    fn validate_prerequisites(&self) -> Result<(), ConfigError> {
        for (name, job) in &self.job {
            for target in &job.run_before {
                let app = target
                    .strip_prefix("app.")
                    .and_then(|name| self.app.get(name));
                if job.schedule.is_some()
                    || !app.is_some_and(|app| {
                        app.namespace.as_deref().unwrap_or("default")
                            == job.namespace.as_deref().unwrap_or("default")
                    })
                {
                    return Err(ConfigError::Validation {
                        field: "run_before".into(), context: name.clone(),
                        reason: "prerequisites must name app.<name> in the same apply and namespace, and cannot have a schedule".into(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Validate this config, treating `known_namespaces` (from committed
    /// desired state) as also declared. Permissions and builds may target
    /// a namespace created by an earlier apply, not just one in this file.
    pub fn validate_against(&self, known_namespaces: &[String]) -> Result<(), ConfigError> {
        let mut declared: Vec<String> = self.namespace.keys().cloned().collect();
        declared.extend(known_namespaces.iter().cloned());
        self.validate_with_namespace_context(Some(&declared))
    }

    /// Things in a valid config that will probably go wrong on a node, one
    /// line each. `relish lint` and `relish apply` print them and carry on.
    ///
    /// Today that's a host app's image-less init container whose command
    /// starts with a bare name such as `echo` (#1044). It runs on the host
    /// (#935), and `[process_workloads] allowed_binaries` names binaries by
    /// full path, so the node or the scheduler refuses it unless that bare
    /// name is allowlisted word for word. That's possible, so this warns
    /// rather than refuses.
    ///
    /// It's also a health check that looks like a probe of a dependency
    /// and still restarts the instance when it fails (#2971): see
    /// [`super::health_lint`].
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        for (name, app) in &self.app {
            let namespace = app.namespace.as_deref().unwrap_or("default");
            warnings.extend(super::health_lint::dependency_check_warning(
                namespace, name, app,
            ));
            for binary in crate::meat::filter::host_init_binaries(app) {
                let binary = binary.to_string_lossy();
                if binary.contains('/') {
                    continue;
                }
                warnings.push(format!(
                    "app {namespace}/{name}: init container command {binary:?} is a bare name, \
                     but it runs on the host, where allowed_binaries names binaries by full \
                     path; use the full path (`command -v {binary}` on the node prints it)"
                ));
            }
        }
        warnings
    }

    /// Things in a valid config worth knowing that are probably meant, one
    /// line each. Only `relish lint -o json` (or `-o yaml`) carries them:
    /// printed, they'd be a line for nearly every app on every deploy.
    ///
    /// Today that's an app with a `port` and no `[health]`, which gets the
    /// implicit TCP check: it decides traffic but never restarts a hung
    /// instance (#2971).
    pub fn advice(&self) -> Vec<String> {
        self.app
            .iter()
            .filter_map(|(name, app)| {
                let namespace = app.namespace.as_deref().unwrap_or("default");
                super::health_lint::implicit_check_advice(namespace, name, app)
            })
            .collect()
    }

    /// Refuse an app whose env value, inline config file, or command,
    /// argument, script or pre-stop word is exactly the placeholder
    /// `GET /v1/apps/{app}/{namespace}/spec` writes in place of a secret
    /// (#2296). A controller that applies that answer back would otherwise
    /// replace the real values with the text `[redacted]`.
    ///
    /// Only the apply entry points call this (`relish apply`, `relish lint`,
    /// `POST /v1/apply` and GitOps), not [`Config::validate_against`]: the
    /// council's state machine runs that one on every node, and a rule it
    /// gained mid-release would let nodes of two versions disagree.
    pub fn refuse_redaction_placeholders(&self) -> Result<(), ConfigError> {
        for (name, app) in &self.app {
            if let Some(field) = redaction_placeholder_field(app) {
                return Err(ConfigError::RedactionPlaceholder {
                    app: name.clone(),
                    field,
                });
            }
        }
        Ok(())
    }

    fn validate_with_namespace_context(
        &self,
        namespaces: Option<&[String]>,
    ) -> Result<(), ConfigError> {
        // Templates expand in the compiler and on the apply endpoint before
        // anything validates; a `use` left here would vanish silently.
        if let Some(instance) = self.uses.keys().next() {
            return Err(ConfigError::Validation {
                field: format!("use.{instance}"),
                context: "config".into(),
                reason: "templates must be expanded before the config is validated".into(),
            });
        }
        self.validate_workload_names()?;
        for (name, app) in &self.app {
            validate_app(name, app)?;
        }
        for (name, job) in &self.job {
            validate_job(name, job)?;
        }
        self.validate_prerequisites()?;
        for (name, ns) in &self.namespace {
            validate_namespace(name, ns)?;
        }
        for (name, permission) in &self.permission {
            validate_permission(name, permission, namespaces)?;
        }
        for (name, build) in &self.build {
            validate_build(name, build, namespaces)?;
        }
        for (name, policy) in &self.policy {
            crate::policy::check_policy(name, policy).map_err(|source| {
                ConfigError::InvalidPolicy {
                    name: name.clone(),
                    cause: source,
                }
            })?;
        }
        self.validate_addresses()
    }

    /// `[address.<name>]` tables (#2109): DNS-label names, at most
    /// [`crate::address::MAX_ADDRESSES`], no IP declared twice. The
    /// council checks the same again against what is already declared.
    fn validate_addresses(&self) -> Result<(), ConfigError> {
        let refuse = |name: &str, reason: String| ConfigError::Validation {
            field: format!("address.{name}"),
            context: "address".into(),
            reason,
        };
        if self.address.len() > crate::address::MAX_ADDRESSES {
            return Err(refuse(
                "*",
                format!(
                    "a cluster may declare at most {} addresses",
                    crate::address::MAX_ADDRESSES
                ),
            ));
        }
        let mut seen = std::collections::BTreeMap::new();
        for (name, spec) in &self.address {
            name.parse::<crate::address::AddressName>()
                .map_err(|error| refuse(name, error.to_string()))?;
            if let Some(other) = seen.insert(spec.network.address, name) {
                return Err(refuse(
                    name,
                    format!("{} is already address.{other}", spec.network.address),
                ));
            }
        }
        Ok(())
    }
}

/// The first field of `app` that is exactly [`crate::redact::REDACTED`],
/// named for the error: `env DB_PASSWORD`, `command word 2`,
/// `init container 0 env PGPASSWORD`, `sidecar proxy args word 0`.
fn redaction_placeholder_field(app: &super::app::AppSpec) -> Option<String> {
    use crate::redact::REDACTED;
    let in_env = |env: &std::collections::BTreeMap<String, super::types::EnvValue>| {
        env.iter().find_map(|(key, value)| {
            matches!(value, super::types::EnvValue::Plain(text) if text == REDACTED)
                .then(|| format!("env {key}"))
        })
    };
    let in_words = |field: &str, words: &[String]| {
        words
            .iter()
            .position(|word| word == REDACTED)
            .map(|index| format!("{field} word {index}"))
    };
    let script = app
        .script
        .as_deref()
        .and_then(|script| script.split_whitespace().position(|word| word == REDACTED))
        .map(|index| format!("script word {index}"));
    let config_file = app.config_file.iter().find_map(|file| {
        (file.content.as_deref() == Some(REDACTED))
            .then(|| format!("config_file {}", file.path.display()))
    });
    let init = app.init.iter().enumerate().find_map(|(index, init)| {
        in_env(&init.env)
            .or_else(|| in_words("command", &init.command))
            .map(|field| format!("init container {index} {field}"))
    });
    let sidecar = app.sidecar.iter().find_map(|sidecar| {
        in_env(&sidecar.env)
            .or_else(|| in_words("command", &sidecar.command))
            .or_else(|| in_words("args", &sidecar.args))
            .or_else(|| in_words("pre_stop", &sidecar.pre_stop))
            .map(|field| format!("sidecar {} {field}", sidecar.name))
    });
    in_env(&app.env)
        .or_else(|| in_words("command", &app.command))
        .or_else(|| in_words("args", &app.args))
        .or(script)
        .or_else(|| in_words("pre_stop", &app.pre_stop))
        .or(config_file)
        .or(init)
        .or(sidecar)
}

/// Actions a `[[permission]]` may grant. Mirrors `permission.rs`'s doc.
const KNOWN_PERMISSION_ACTIONS: &[&str] = &[
    "deploy",
    "scale",
    "logs",
    "metrics",
    "exec",
    "host-exec",
    "fault",
    "admin",
    "secret-read",
    "secret-write",
];

fn validate_namespace(name: &str, ns: &super::namespace::NamespaceSpec) -> Result<(), ConfigError> {
    // Resource budgets must parse as non-negative resource values. A
    // negative or overflowing CPU/memory budget is a typo, not a quota.
    if let Some(cpu) = &ns.cpu {
        parse_cpu_millicores(cpu).map_err(|_| ConfigError::Validation {
            field: "cpu".to_string(),
            context: format!("namespace {name:?}"),
            reason: format!("invalid resource value {cpu:?}"),
        })?;
    }
    if let Some(memory) = &ns.memory {
        parse_byte_size(memory).map_err(|_| ConfigError::Validation {
            field: "memory".to_string(),
            context: format!("namespace {name:?}"),
            reason: format!("invalid resource value {memory:?}"),
        })?;
    }
    // A zero cap means "admit nothing", which is never what an operator
    // wants and almost always a mistake. Omit the field for "no limit".
    for (field, value) in [
        ("max_apps", ns.max_apps),
        ("max_replicas", ns.max_replicas),
        ("gpu", ns.gpu),
    ] {
        if value == Some(0) {
            return Err(ConfigError::Validation {
                field: field.to_string(),
                context: format!("namespace {name:?}"),
                reason: format!("{field} must be positive; omit it for no limit"),
            });
        }
    }
    Ok(())
}

fn validate_permission(
    name: &str,
    perm: &super::permission::PermissionSpec,
    known_namespaces: Option<&[String]>,
) -> Result<(), ConfigError> {
    for action in &perm.actions {
        if !KNOWN_PERMISSION_ACTIONS.contains(&action.as_str()) {
            return Err(ConfigError::Validation {
                field: "actions".to_string(),
                context: format!("permission {name:?}"),
                reason: format!(
                    "unknown action {action:?}; valid actions are {}",
                    KNOWN_PERMISSION_ACTIONS.join(", ")
                ),
            });
        }
    }
    // A permission scoped to a namespace that doesn't exist grants nothing
    // and hides a typo. `default` always exists implicitly.
    if let Some(namespaces) = &perm.namespaces {
        for ns in namespaces {
            validate_label(ns, name, "namespaces")?;
            if ns != "default"
                && known_namespaces.is_some_and(|known| !known.iter().any(|n| n == ns))
            {
                return Err(ConfigError::Validation {
                    field: "namespaces".to_string(),
                    context: format!("permission {name:?}"),
                    reason: format!("references unknown namespace {ns:?}"),
                });
            }
        }
    }
    Ok(())
}

fn validate_build(
    name: &str,
    build: &super::build::BuildSpec,
    known_namespaces: Option<&[String]>,
) -> Result<(), ConfigError> {
    // The context is a path on the client's disk, so only a command that
    // builds looks for it (`relish::commands::check_section`).
    super::build::check_destination_namespace(build)?;
    // A build's namespace must exist. `default` is implicit.
    if let Some(ns) = &build.namespace {
        validate_label(ns, name, "namespace")?;
    }
    if let Some(ns) = &build.namespace
        && ns != "default"
        && known_namespaces.is_some_and(|known| !known.iter().any(|n| n == ns))
    {
        return Err(ConfigError::Validation {
            field: "namespace".to_string(),
            context: format!("build {name:?}"),
            reason: format!("references unknown namespace {ns:?}"),
        });
    }
    Ok(())
}

/// The built-in checks one app must pass, on their own. Policies run them
/// again on an app their defaults filled in (#1118), so validation sees
/// the final spec.
/// Why a runc container with this memory range can't start, if it can't.
///
/// Refuses a limit below [`RUNC_INIT_MEMORY_BYTES`]: `runc init`
/// runs in the container's cgroup first and is OOM-killed under it (#1959).
/// Only the limit counts; a request is a reservation and sets no cgroup
/// file (#1955).
///
/// [`RUNC_INIT_MEMORY_BYTES`]: crate::grill::oci::RUNC_INIT_MEMORY_BYTES
pub(crate) fn runc_memory_floor_refusal(
    memory: Option<&super::types::ResourceRange>,
) -> Option<String> {
    use crate::grill::oci::{RUNC_INIT_MEMORY_BYTES, render_memory};
    let limit = memory?.limit;
    (limit < RUNC_INIT_MEMORY_BYTES).then(|| {
        format!(
            "memory limit {} is below the {} a container needs to start: runc init \
             runs inside the container's cgroup first and is OOM-killed under it",
            render_memory(limit),
            render_memory(RUNC_INIT_MEMORY_BYTES),
        )
    })
}

/// Refuse a container app or sidecar whose memory limit is below the runc floor.
fn validate_app_memory_floor(name: &str, app: &super::app::AppSpec) -> Result<(), ConfigError> {
    // A host app (exec or script, no image) runs without runc.
    if app.image.is_none() {
        return Ok(());
    }
    if let Some(reason) = runc_memory_floor_refusal(app.memory.as_ref()) {
        return Err(ConfigError::Validation {
            field: "memory".to_string(),
            context: format!("app {name:?}"),
            reason,
        });
    }
    for sidecar in &app.sidecar {
        if let Some(reason) = runc_memory_floor_refusal(sidecar.memory.as_ref()) {
            return Err(ConfigError::Validation {
                field: format!("sidecar.{}.memory", sidecar.name),
                context: format!("app {name:?}"),
                reason,
            });
        }
    }
    Ok(())
}

pub(crate) fn validate_app_spec(name: &str, app: &super::app::AppSpec) -> Result<(), ConfigError> {
    validate_app(name, app)
}

/// A rehearsal copy's `restore_from` (#632): one archive for each managed
/// volume it declares, and nothing else.
fn validate_restore_from(
    app: &super::app::AppSpec,
    restore_from: &super::app::RestoreFrom,
) -> Result<(), String> {
    crate::rehearsal::check_restore_from(restore_from)?;
    if !valid_workload_label(&restore_from.app) || !valid_workload_label(&restore_from.namespace) {
        return Err("names the app its archives were taken of".to_string());
    }
    let managed: Vec<String> = app
        .volumes
        .iter()
        .filter(|volume| volume.source.is_none())
        .map(|volume| volume.path.display().to_string())
        .collect();
    if restore_from.archives.len() != managed.len() {
        return Err(format!(
            "has {} archives for {} managed volumes; it needs one for each",
            restore_from.archives.len(),
            managed.len()
        ));
    }
    for (index, archive) in restore_from.archives.iter().enumerate() {
        if !managed.contains(&archive.volume) {
            return Err(format!(
                "names volume {}, which the app doesn't declare",
                archive.volume
            ));
        }
        if restore_from.archives[..index]
            .iter()
            .any(|earlier| earlier.volume == archive.volume)
        {
            return Err(format!("names volume {} twice", archive.volume));
        }
        if archive.manifest.is_empty() || archive.manifest.len() > 512 {
            return Err("names each archive's manifest in at most 512 bytes".to_string());
        }
    }
    Ok(())
}

fn validate_app(name: &str, app: &super::app::AppSpec) -> Result<(), ConfigError> {
    // An app needs something to run: an image, or a host `exec` or
    // `script`. A `command` alone has neither a root filesystem nor a host
    // binary policy to run under, so no runtime could start it.
    if app.image.is_none() && app.exec.is_none() && app.script.is_none() {
        if !app.command.is_empty() {
            return Err(ConfigError::Validation {
                field: "command".to_string(),
                context: format!("app {name:?}"),
                reason: "a command needs something to run it in: add `image` for a container, \
                         or use `exec` (with `command` as its arguments) or `script` for a host \
                         process"
                    .to_string(),
            });
        }
        return Err(ConfigError::MissingImage {
            name: name.to_string(),
        });
    }
    validate_app_replicas(name, app)?;
    validate_app_resilience(name, app)?;
    // The writer lease fences only the main container (#2114).
    if crate::moves::writer_lease::standby_protected(app)
        && let Some(reason) = crate::moves::writer_lease::unfenced_containers(app)
    {
        return Err(ConfigError::Validation {
            field: "standby".to_string(),
            context: format!("app {name:?}"),
            reason,
        });
    }
    validate_network_policy(
        &format!("app {name:?}"),
        app.firewall.as_ref(),
        app.egress.as_ref(),
    )?;
    validate_app_ingress(name, app)?;
    validate_app_honoured_fields(name, app)?;
    validate_app_memory_floor(name, app)?;

    if let Some(owner) = &app.owner
        && let Err(reason) = crate::council::owner::validate_owner(owner)
    {
        return Err(ConfigError::Validation {
            field: "owner".to_string(),
            context: format!("app {name:?}"),
            reason,
        });
    }

    if let Some(restore_from) = &app.restore_from
        && let Err(reason) = validate_restore_from(app, restore_from)
    {
        return Err(ConfigError::Validation {
            field: "restore_from".to_string(),
            context: format!("app {name:?}"),
            reason,
        });
    }

    // Ordinals come from the leader's placements, never from a config file.
    if app.ordinals.is_some() {
        return Err(ConfigError::Validation {
            field: "ordinals".to_string(),
            context: format!("app {name:?}"),
            reason: "ordinals are assigned by the cluster's placements, not set in config"
                .to_string(),
        });
    }

    // exec and image are mutually exclusive
    if app.exec.is_some() && app.image.is_some() {
        return Err(ConfigError::Validation {
            field: "exec".to_string(),
            context: format!("app {name:?}"),
            reason: "exec and image are mutually exclusive".to_string(),
        });
    }

    // script and image are mutually exclusive
    if app.script.is_some() && app.image.is_some() {
        return Err(ConfigError::Validation {
            field: "script".to_string(),
            context: format!("app {name:?}"),
            reason: "script and image are mutually exclusive".to_string(),
        });
    }

    // exec and script are mutually exclusive
    if app.exec.is_some() && app.script.is_some() {
        return Err(ConfigError::Validation {
            field: "exec/script".to_string(),
            context: format!("app {name:?}"),
            reason: "exec and script are mutually exclusive".to_string(),
        });
    }

    // `args` and `working_dir` describe a container's process against its
    // image config; a process workload has no image to resolve them against.
    if (app.exec.is_some() || app.script.is_some())
        && (!app.args.is_empty() || app.working_dir.is_some())
    {
        return Err(ConfigError::Validation {
            field: "args/working_dir".to_string(),
            context: format!("app {name:?}"),
            reason: "args and working_dir apply to image workloads, not exec or script".to_string(),
        });
    }
    // A host app runs on the node, outside any container cgroup (#2386).
    if (app.exec.is_some() || app.script.is_some()) && app.pids.is_some() {
        return Err(ConfigError::Validation {
            field: "pids".to_string(),
            context: format!("app {name:?}"),
            reason: "pids limits an image container's processes; an exec or script app runs \
                     on the node, where there's no container cgroup to hold it"
                .to_string(),
        });
    }
    if let Some(dir) = &app.working_dir
        && !dir.is_absolute()
    {
        return Err(ConfigError::Validation {
            field: "working_dir".to_string(),
            context: format!("app {name:?}"),
            reason: format!("{:?} must be absolute", dir.display()),
        });
    }

    // Port range
    if let Some(port) = app.port
        && port == 0
    {
        return Err(ConfigError::InvalidPort {
            name: name.to_string(),
            port,
        });
    }

    // Metrics: the scrape needs a port (its own or the app's) and a path.
    if let Some(metrics) = &app.metrics {
        let metrics_error = |reason: String| ConfigError::Validation {
            field: "metrics".to_string(),
            context: format!("app {name:?}"),
            reason,
        };
        match metrics.port.or(app.port) {
            None => {
                return Err(metrics_error(
                    "no port to scrape: set metrics.port or the app's port".to_string(),
                ));
            }
            Some(0) => return Err(metrics_error("port must not be 0".to_string())),
            Some(_) => {}
        }
        if let Err(reason) = check_http_path(&metrics.path) {
            return Err(metrics_error(reason));
        }
    }

    // Config files: exactly one of content/source
    for cf in &app.config_file {
        match (&cf.content, &cf.source) {
            (Some(_), Some(_)) | (None, None) => {
                return Err(ConfigError::InvalidConfigFile {
                    name: name.to_string(),
                });
            }
            _ => {}
        }
    }

    // Volumes: paths must be absolute
    for vol in &app.volumes {
        if !vol.path.is_absolute() {
            return Err(ConfigError::InvalidVolume {
                name: name.to_string(),
                reason: format!("mount path {:?} must be absolute", vol.path.display()),
            });
        }
        // A managed-volume host path is derived by joining the mount path
        // under the node's volumes directory, so a `..` component escapes that
        // directory — an absolute `/../../etc/cron.d` passes the check above
        // yet lets a deploy create and read-write bind-mount an arbitrary host
        // directory as root. Reject traversal outright.
        if vol
            .path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(ConfigError::InvalidVolume {
                name: name.to_string(),
                reason: format!(
                    "mount path {:?} must not contain '..' components",
                    vol.path.display()
                ),
            });
        }
        if let Some(ref source) = vol.source
            && !source.is_absolute()
        {
            return Err(ConfigError::InvalidVolume {
                name: name.to_string(),
                reason: format!("source path {:?} must be absolute", source.display()),
            });
        }
        // `holds_devices` lifts `nosuid,nodev` from an operator's directory. A
        // managed volume holds what the app, an archive or a moved copy
        // wrote, so it never does (#3336).
        if vol.holds_devices && vol.source.is_none() {
            return Err(ConfigError::InvalidVolume {
                name: name.to_string(),
                reason: format!(
                    "volume {:?} sets holds_devices, which only a host-path volume (with a source) may",
                    vol.path.display()
                ),
            });
        }
    }

    crate::grill::volume::validate_managed_volume_layout(&app.volumes).map_err(|reason| {
        ConfigError::InvalidVolume {
            name: name.to_string(),
            reason,
        }
    })?;

    // Deploy block: `max_surge = 0` with `max_unavailable = 0` leaves a rolling
    // deploy no legal move in either direction, so reject it here rather than
    // let the rollout wedge (M7). A timeout that doesn't parse is refused
    // too, rather than replaced by the default (#692).
    if let Some(deploy) = &app.deploy
        && let Err(reason) = crate::meat::deploy_types::DeployConfig::parse(deploy)
    {
        return Err(ConfigError::Validation {
            field: "deploy".to_string(),
            context: format!("app {name:?}"),
            reason,
        });
    }

    validate_deploy_against_health(name, app)?;
    validate_app_stop(name, app)?;
    // A standby needs one replica with a managed volume and no host path
    // (#2114). Whether its nodes are on Btrfs is the leader's to say.
    if let Some(reason) = crate::standby::spec::refusal(app) {
        return Err(ConfigError::Validation {
            field: "standby".to_string(),
            context: format!("app {name:?}"),
            reason,
        });
    }
    validate_app_inits(name, app)?;
    validate_app_sidecars(name, app)?;

    // Runtime knobs change a container's own kernel settings (#1122). A
    // host app runs on the node itself, so there is no container for them
    // to change.
    if crate::meat::filter::host_binary(app).is_some() && app.runtime_knob_uses().next().is_some() {
        return Err(ConfigError::Validation {
            field: "runtime".to_string(),
            context: format!("app {name:?}"),
            reason: "runtime knobs apply to a container; an exec or script app runs on the \
                     host, so give it an image or drop [runtime]"
                .to_string(),
        });
    }

    // Autoscale block: bounds, windows and threshold are validated up front
    // so a bad `[autoscale]` fails the deploy instead of silently clamping
    // at runtime (DEP8). An unsupported metric, or one the app has no request
    // for, is refused here too: it would otherwise never scale.
    if let Some(autoscale) = &app.autoscale
        && let Err(e) =
            crate::meat::autoscaler::AutoscaleConfig::from_spec(autoscale, app.cpu, app.memory)
    {
        return Err(ConfigError::Validation {
            field: "autoscale".to_string(),
            context: format!("app {name:?}"),
            reason: e.to_string(),
        });
    }

    Ok(())
}

/// Refuse a replica count, fixed or autoscaled, above
/// [`MAX_REPLICAS`](super::MAX_REPLICAS) (#2368). The leader plans every
/// replica of a pass in memory, so one absurd count committed to desired
/// state would take down each leader in turn.
fn validate_app_replicas(name: &str, app: &super::app::AppSpec) -> Result<(), ConfigError> {
    let max = super::MAX_REPLICAS;
    let refuse = |field: &str, what: &str, count: u32| ConfigError::Validation {
        field: field.to_string(),
        context: format!("app {name:?}"),
        reason: format!("{what} ({count}) must be at most {max}"),
    };
    if let super::Replicas::Fixed(count) = app.replicas
        && count > max
    {
        return Err(refuse("replicas", "replicas", count));
    }
    if let Some(autoscale) = &app.autoscale
        && autoscale.max > max
    {
        return Err(refuse("autoscale", "max", autoscale.max));
    }
    Ok(())
}

/// Refuse a `spread_across` goal that can't name a node label key (#631):
/// empty, or written as `key=value`, which is a `required` selector.
fn validate_app_resilience(name: &str, app: &super::app::AppSpec) -> Result<(), ConfigError> {
    let Some(label) = app
        .placement
        .as_ref()
        .and_then(|placement| placement.spread_across.as_deref())
    else {
        return Ok(());
    };
    let reason = if label.is_empty() {
        Some("must name a node label key, such as \"zone\"".to_string())
    } else if label.contains('=') {
        Some(format!(
            "{label:?} must be a node label key alone, such as \"zone\", not key=value"
        ))
    } else if label.chars().any(char::is_whitespace) {
        Some(format!(
            "{label:?} must be a node label key, without spaces"
        ))
    } else {
        None
    };
    match reason {
        Some(reason) => Err(ConfigError::Validation {
            field: "spread_across".to_string(),
            context: format!("app {name:?}"),
            reason,
        }),
        None => Ok(()),
    }
}

/// Refuse stop hooks that parse but can't work (#1121). The signal and the
/// durations are checked as they parse; what's left is how the fields fit
/// together: a pre-stop bound needs a pre-stop command, the command needs
/// a program, and a host app's program is named by its full path, because
/// the node's `allowed_binaries` must name it.
fn validate_app_stop(name: &str, app: &super::app::AppSpec) -> Result<(), ConfigError> {
    let refuse = |field: &str, reason: &str| ConfigError::Validation {
        field: field.to_string(),
        context: format!("app {name:?}"),
        reason: reason.to_string(),
    };
    if app.pre_stop_timeout.is_some() && app.pre_stop.is_empty() {
        return Err(refuse(
            "pre_stop_timeout",
            "pre_stop_timeout bounds a pre_stop command, and this app has none",
        ));
    }
    let Some(program) = app.pre_stop.first() else {
        return Ok(());
    };
    if program.trim().is_empty() {
        return Err(refuse(
            "pre_stop",
            "the first word must be the program to run",
        ));
    }
    if crate::meat::filter::host_binary(app).is_some() && !program.starts_with('/') {
        return Err(refuse(
            "pre_stop",
            "an exec or script app's pre_stop runs on the host, where allowed_binaries \
             names programs by full path; start it with an absolute path",
        ));
    }
    Ok(())
}

/// Refuse a sidecar's stop hooks that parse but can't work (#1315), as
/// [`validate_app_stop`] does an app's: a pre-stop bound needs a pre-stop
/// command, and the command needs a program. A sidecar always runs in a
/// container, so its program needn't be a full path.
fn validate_sidecar_stop(
    context: &str,
    sidecar: &super::app::SidecarSpec,
) -> Result<(), ConfigError> {
    let refuse = |field: &str, reason: &str| ConfigError::Validation {
        field: format!("sidecar.{}.{field}", sidecar.name),
        context: context.to_string(),
        reason: reason.to_string(),
    };
    if sidecar.pre_stop_timeout.is_some() && sidecar.pre_stop.is_empty() {
        return Err(refuse(
            "pre_stop_timeout",
            "pre_stop_timeout bounds a pre_stop command, and this sidecar has none",
        ));
    }
    if sidecar
        .pre_stop
        .first()
        .is_some_and(|program| program.trim().is_empty())
    {
        return Err(refuse(
            "pre_stop",
            "the first word must be the program to run",
        ));
    }
    Ok(())
}

/// Refuse a sidecar's health check that can't probe or can only fail
/// (#1315), as [`validate_health`] does an app's. A sidecar has no port of
/// its own, so an `http`, `https` or `tcp` check names the one it probes.
fn validate_sidecar_health(
    context: &str,
    sidecar: &super::app::SidecarSpec,
) -> Result<(), ConfigError> {
    let Some(health) = &sidecar.health else {
        return Ok(());
    };
    let refuse = |field: &str, reason: String| ConfigError::Validation {
        field: format!("sidecar.{}.{field}", sidecar.name),
        context: context.to_string(),
        reason,
    };
    if health.protocol != super::app::HealthProtocol::Exec && health.port.is_none() {
        return Err(refuse(
            "health.port",
            format!(
                "a sidecar's {} health check needs a port: a sidecar has none of its own",
                health.protocol
            ),
        ));
    }
    validate_health(health, None, refuse)
}

/// Refuse an encrypted value in an init container's own `env` (#1498). The
/// init's environment is built from the app's finished one, whose secrets
/// are already decrypted, so its own values have no decryption step. One
/// belongs in the app's `env`, which every init container inherits.
fn validate_app_inits(name: &str, app: &super::app::AppSpec) -> Result<(), ConfigError> {
    for (index, init) in app.init.iter().enumerate() {
        if let Some(variable) = init
            .env
            .iter()
            .find_map(|(variable, value)| value.is_encrypted().then_some(variable))
        {
            return Err(ConfigError::Validation {
                field: "init".to_string(),
                context: format!("app {name:?}"),
                reason: format!(
                    "init container {index} env {variable:?} is encrypted; put it in the \
                     app's env, which every init container inherits"
                ),
            });
        }
    }
    Ok(())
}

/// Refuse sidecars that can't run as declared (#1120): a name that isn't a
/// DNS label or appears twice, a host app (whose network is the node's, so
/// there's no namespace to share) and an encrypted value in a
/// sidecar's own `env`. An egress allowlist binds every sidecar's cgroup
/// as well as the app's (#1315).
fn validate_app_sidecars(name: &str, app: &super::app::AppSpec) -> Result<(), ConfigError> {
    if app.sidecar.is_empty() {
        return Ok(());
    }
    let context = format!("app {name:?}");
    let refuse = |reason: String| ConfigError::Validation {
        field: "sidecar".to_string(),
        context: context.clone(),
        reason,
    };
    if app.exec.is_some() || app.script.is_some() {
        return Err(refuse(
            "a sidecar joins a container's network namespace, and an exec or script app \
             runs in the node's own"
                .to_string(),
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for sidecar in &app.sidecar {
        validate_label(&sidecar.name, &context, "sidecar.name")?;
        if !seen.insert(sidecar.name.as_str()) {
            return Err(refuse(format!("two sidecars are named {:?}", sidecar.name)));
        }
        validate_sidecar_stop(&context, sidecar)?;
        validate_sidecar_health(&context, sidecar)?;
        if let Some(variable) = sidecar
            .env
            .iter()
            .find_map(|(variable, value)| value.is_encrypted().then_some(variable))
        {
            return Err(refuse(format!(
                "sidecar {:?} env {variable:?} is encrypted; put it in the app's env, which \
                 every sidecar inherits",
                sidecar.name
            )));
        }
    }
    Ok(())
}

/// Refuse a `[deploy] health_timeout` shorter than the deploy's gate needs
/// to see `threshold_healthy` passes (its first probe at `initial_delay`,
/// the rest at its cadence): every deploy would roll back before its check
/// could pass (review of #2958).
fn validate_deploy_against_health(
    name: &str,
    app: &super::app::AppSpec,
) -> Result<(), ConfigError> {
    let Some(written) = app
        .deploy
        .as_ref()
        .and_then(|deploy| deploy.health_timeout.as_deref())
        .and_then(crate::meat::deploy_types::parse_duration)
    else {
        return Ok(());
    };
    let Some(check) = crate::bun::health::HealthCheckConfig::for_app(app) else {
        return Ok(());
    };
    // The gate's cadence (`wait_instance_healthy`): its own interval for an
    // exec check, at most half a second for the others.
    let cadence = match check.kind {
        crate::bun::health::ProbeKind::Exec { .. } => check.interval,
        _ => check.interval.min(std::time::Duration::from_millis(500)),
    };
    let needed = check
        .initial_delay
        .saturating_add(cadence.saturating_mul(check.threshold_healthy.saturating_sub(1)));
    if written < needed {
        return Err(ConfigError::Validation {
            field: "deploy.health_timeout".to_string(),
            context: format!("app {name:?}"),
            reason: format!(
                "health_timeout ({}s) is shorter than its health check can first pass: \
                 initial_delay and threshold_healthy probes take {}s",
                written.as_secs(),
                needed.as_secs()
            ),
        });
    }
    Ok(())
}

/// Refuse an ingress route every node's routing rebuild would skip, so a
/// typo like `tls = "acme"` fails at apply and lint instead of silently
/// serving no route (#700).
fn validate_app_ingress(name: &str, app: &super::app::AppSpec) -> Result<(), ConfigError> {
    let Some(ingress) = &app.ingress else {
        return Ok(());
    };
    crate::wrapper::routing::validate_ingress(ingress).map_err(|reason| ConfigError::Validation {
        field: "ingress".to_string(),
        context: format!("app {name:?}"),
        reason,
    })
}

/// Refuse app fields that would parse and then be ignored or half-honoured,
/// so a valid-looking config can't quietly run something else (#701): a GPU
/// request no node can back, mounts and a user a process workload never
/// applies, and a health check that can't probe or can only fail.
fn validate_app_honoured_fields(name: &str, app: &super::app::AppSpec) -> Result<(), ConfigError> {
    let refuse = |field: &str, reason: String| ConfigError::Validation {
        field: field.to_string(),
        context: format!("app {name:?}"),
        reason,
    };

    // D41: no device passthrough or cluster GPU accounting yet (#359).
    if app.gpu.is_some_and(|gpu| gpu > 0) {
        return Err(refuse(
            "gpu",
            "GPU workloads aren't supported yet".to_string(),
        ));
    }

    // ProcessGrill runs the host binary as it is: no mounts, no user switch.
    // Placement asks the same question through `host_binary`.
    if crate::meat::filter::host_binary(app).is_some() {
        let ignored = [
            ("volumes", !app.volumes.is_empty()),
            ("config_file", !app.config_file.is_empty()),
            ("run_as_user", app.run_as_user.is_some()),
            ("run_as_group", app.run_as_group.is_some()),
        ];
        if let Some((field, _)) = ignored.iter().find(|(_, set)| *set) {
            return Err(refuse(
                field,
                format!("{field} applies to image workloads; an exec or script app can't use it"),
            ));
        }
    }

    let Some(health) = &app.health else {
        return Ok(());
    };
    validate_health(health, app.port, refuse)
}

/// Check an app's `[health]` block: the fields its `protocol` needs are
/// there and the ones it can't use aren't, and every timing is in range.
/// `refuse` builds the error for a field and a reason.
fn validate_health(
    health: &super::app::HealthSpec,
    app_port: Option<u16>,
    refuse: impl Fn(&str, String) -> ConfigError,
) -> Result<(), ConfigError> {
    use super::app::HealthProtocol;
    let protocol = health.protocol;
    match protocol {
        HealthProtocol::Http | HealthProtocol::Https => {
            let Some(path) = &health.path else {
                return Err(refuse(
                    "health.path",
                    format!("a {protocol} health check needs a path"),
                ));
            };
            // The probe URL is the instance's address followed by this
            // path, so a path starting with `@` or `//` would move the
            // probe to another host (#2401).
            if let Err(reason) = check_http_path(path) {
                return Err(refuse("health.path", reason));
            }
        }
        HealthProtocol::Tcp | HealthProtocol::Exec => {
            if health.path.is_some() {
                return Err(refuse(
                    "health.path",
                    format!("a {protocol} health check has no path: path is for http and https"),
                ));
            }
        }
    }
    match (protocol, &health.command) {
        (HealthProtocol::Exec, None) => {
            return Err(refuse(
                "health.command",
                "an exec health check needs a command".to_string(),
            ));
        }
        (HealthProtocol::Exec, Some(command))
            if command
                .first()
                .is_none_or(|program| program.trim().is_empty()) =>
        {
            return Err(refuse(
                "health.command",
                "an exec health check's command needs a program to run".to_string(),
            ));
        }
        (HealthProtocol::Exec, Some(_)) => {}
        (_, Some(_)) => {
            return Err(refuse(
                "health.command",
                format!("a {protocol} health check has no command: command is for exec"),
            ));
        }
        (_, None) => {}
    }
    if protocol != HealthProtocol::Exec && health.port.or(app_port).is_none() {
        return Err(refuse(
            "health",
            "no port to probe: set health.port or the app's port".to_string(),
        ));
    }
    let zero = [
        ("health.interval", health.interval == Some(0)),
        ("health.timeout", health.timeout == Some(0)),
        (
            "health.threshold_unhealthy",
            health.threshold_unhealthy == Some(0),
        ),
        (
            "health.threshold_healthy",
            health.threshold_healthy == Some(0),
        ),
        ("health.startup_timeout", health.startup_timeout == Some(0)),
        ("health.restart_after", health.restart_after == Some(0)),
    ];
    if let Some((field, _)) = zero.iter().find(|(_, is_zero)| *is_zero) {
        return Err(refuse(field, format!("{field} must be at least 1")));
    }
    // A delay near u64::MAX seconds overflows the probe scheduler's clock.
    let max = crate::bun::health::MAX_HEALTH_DELAY_SECS;
    let long = [
        ("health.interval", health.interval),
        ("health.initial_delay", health.initial_delay),
        ("health.startup_timeout", health.startup_timeout),
        ("health.restart_after", health.restart_after),
    ];
    if let Some((field, Some(value))) = long.iter().find(|(_, v)| v.is_some_and(|v| v > max)) {
        return Err(refuse(
            field,
            format!("{field} ({value}s) must be at most {max}s (one day)"),
        ));
    }
    let interval = health
        .interval
        .unwrap_or(crate::bun::health::DEFAULT_HEALTH_INTERVAL_SECS);
    // Each exec probe starts a process, on runc a `runc exec` too (#634).
    let min_exec = crate::bun::health::MIN_EXEC_INTERVAL_SECS;
    if protocol == HealthProtocol::Exec && interval < min_exec {
        return Err(refuse(
            "health.interval",
            format!(
                "an exec health check's interval ({interval}s) must be at least {min_exec}s: \
                 each probe starts a process"
            ),
        ));
    }
    let timeout = crate::bun::health::timeout_secs(health.timeout, interval);
    let max_exec_timeout = crate::bun::health::MAX_EXEC_TIMEOUT_SECS;
    if protocol == HealthProtocol::Exec && timeout > max_exec_timeout {
        return Err(refuse(
            "health.timeout",
            format!(
                "an exec health check's timeout ({timeout}s) must be at most \
                 {max_exec_timeout}s: a running probe holds one of the node's exec slots"
            ),
        ));
    }
    // A probe that may outlast the interval overlaps the next one. Equal is
    // allowed: seconds are whole, so a 1 s interval needs a 1 s timeout.
    // Only a timeout the user wrote can fail this: the default is cut to the
    // interval.
    if timeout > interval {
        return Err(refuse(
            "health.timeout",
            format!("timeout ({timeout}s) must not be longer than interval ({interval}s)"),
        ));
    }
    // The startup window has to hold the first probe, or every instance is
    // given up before it's asked. Only a window the user wrote can fail
    // this: the default stretches to cover it.
    let initial_delay = health.initial_delay.unwrap_or(0);
    if let Some(startup_timeout) = health.startup_timeout
        && startup_timeout < initial_delay.saturating_add(timeout)
    {
        return Err(refuse(
            "health.startup_timeout",
            format!(
                "startup_timeout ({startup_timeout}s) must cover initial_delay \
                 ({initial_delay}s) plus one probe's timeout ({timeout}s)"
            ),
        ));
    }
    if let Some(restart_after) = health.restart_after {
        if health.restart == Some(false) {
            return Err(refuse(
                "health.restart_after",
                "restart_after has no effect with restart = false: set one or the other"
                    .to_string(),
            ));
        }
        if restart_after < interval {
            return Err(refuse(
                "health.restart_after",
                format!(
                    "restart_after ({restart_after}s) must be at least one interval \
                     ({interval}s)"
                ),
            ));
        }
    }
    Ok(())
}

/// Check a path Bun appends to an instance's `host:port` to build a probe
/// or scrape URL: it starts with one `/` and holds no whitespace or control
/// character, so it can't end the URL's authority early or name another
/// host. A query string after it is fine.
pub(crate) fn check_http_path(path: &str) -> Result<(), String> {
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.contains(|c: char| c.is_whitespace() || c.is_control())
    {
        return Err(format!(
            "path {path:?} must start with '/' (not '//') and contain no whitespace or \
             control characters"
        ));
    }
    Ok(())
}

/// Check the network policy apps and jobs share: every egress entry parses
/// (without resolving names), and every `allow_from` source is `app` or
/// `namespace/app` made of workload labels.
fn validate_network_policy(
    context: &str,
    firewall: Option<&super::app::FirewallSpec>,
    egress: Option<&super::app::EgressSpec>,
) -> Result<(), ConfigError> {
    // Cross-cluster egress (Franchise) doesn't exist: every node would refuse
    // the workload, so refuse it here, at apply and lint (#701).
    if egress.is_some_and(|egress| !egress.allow_franchise.is_empty()) {
        return Err(ConfigError::Validation {
            field: "egress.allow_franchise".to_string(),
            context: context.to_string(),
            reason: "cross-cluster egress isn't implemented".to_string(),
        });
    }
    for entry in egress.map_or(&[][..], |egress| egress.allow.as_slice()) {
        crate::sesame::egress::validate_egress_entry(entry).map_err(|error| {
            ConfigError::Validation {
                field: "egress".to_string(),
                context: context.to_string(),
                reason: error.to_string(),
            }
        })?;
    }
    for source in firewall.map_or(&[][..], |firewall| firewall.allow_from.as_slice()) {
        let valid = match source.split_once('/') {
            Some((namespace, app)) => valid_workload_label(namespace) && valid_workload_label(app),
            None => valid_workload_label(source),
        };
        if !valid {
            return Err(ConfigError::Validation {
                field: "firewall.allow_from".to_string(),
                context: context.to_string(),
                reason: format!(
                    "{source:?} must be an app name or namespace/app, each a lowercase DNS label"
                ),
            });
        }
    }
    Ok(())
}

pub(crate) fn validate_job(name: &str, job: &super::job::JobSpec) -> Result<(), ConfigError> {
    validate_label(name, "job", "name")?;
    validate_network_policy(
        &format!("job {name:?}"),
        job.firewall.as_ref(),
        job.egress.as_ref(),
    )?;
    // Providers resolve where an app's instance launches; the job runtimes
    // don't call them yet, and a job must not run with the reference as its
    // value (#1123).
    if let Some(key) = job
        .env
        .iter()
        .find_map(|(key, value)| value.is_provider().then_some(key))
    {
        return Err(ConfigError::Validation {
            field: format!("env.{key}"),
            context: format!("job {name:?}"),
            reason: "PROVIDER[...] secrets resolve for apps only; a job can't use one yet"
                .to_string(),
        });
    }
    validate_label(
        job.namespace.as_deref().unwrap_or("default"),
        name,
        "namespace",
    )?;
    if let Some(expression) = &job.schedule {
        crate::meat::cron::CronSchedule::parse(expression).map_err(|error| {
            ConfigError::Validation {
                field: "schedule".to_string(),
                context: format!("job {name:?}"),
                reason: error.to_string(),
            }
        })?;
    }
    // Must have at least one of image, exec, or script
    if job.image.is_none() && job.exec.is_none() && job.script.is_none() {
        return Err(ConfigError::MissingImage {
            name: name.to_string(),
        });
    }

    // exec and image are mutually exclusive
    if job.exec.is_some() && job.image.is_some() {
        return Err(ConfigError::Validation {
            field: "exec".to_string(),
            context: format!("job {name:?}"),
            reason: "exec and image are mutually exclusive".to_string(),
        });
    }

    // script and image are mutually exclusive
    if job.script.is_some() && job.image.is_some() {
        return Err(ConfigError::Validation {
            field: "script".to_string(),
            context: format!("job {name:?}"),
            reason: "script and image are mutually exclusive".to_string(),
        });
    }

    // exec and script are mutually exclusive
    if job.exec.is_some() && job.script.is_some() {
        return Err(ConfigError::Validation {
            field: "exec/script".to_string(),
            context: format!("job {name:?}"),
            reason: "exec and script are mutually exclusive".to_string(),
        });
    }

    job.validate_runtime()
        .map_err(|reason| ConfigError::Validation {
            field: "runtime".into(),
            context: format!("job {name:?}"),
            reason: reason.into(),
        })?;
    if let Some(reason) = job.memory_floor_refusal() {
        return Err(ConfigError::Validation {
            field: "memory".into(),
            context: format!("job {name:?}"),
            reason,
        });
    }
    validate_job_policy(name, job)
}

/// Check a TOML job's run policy against the same limits a manifest has.
fn validate_job_policy(name: &str, job: &super::job::JobSpec) -> Result<(), ConfigError> {
    let refuse = |field: &str, reason: String| ConfigError::Validation {
        field: field.into(),
        context: format!("job {name:?}"),
        reason,
    };
    if job.overlap.is_some() && job.schedule.is_none() {
        return Err(refuse(
            "overlap",
            "only applies to a job with a schedule".into(),
        ));
    }
    if job.replay_unknown && !job.run_before.is_empty() {
        return Err(refuse(
            "replay_unknown",
            "a run_before hook can't replay an unknown outcome automatically; acknowledge it with relish batch replay".into(),
        ));
    }
    // The definition is where the policy lands, so its limits are the ones to check.
    let tasks = crate::meat::job::JobDefinition::from_spec(job.clone()).tasks;
    tasks.validate().map_err(|error| {
        let field = match error {
            crate::meat::task_array::TaskArraySpecError::AttemptsOutOfRange { .. } => {
                "max_attempts"
            }
            crate::meat::task_array::TaskArraySpecError::TimeoutOutOfRange { .. } => {
                "task_timeout_secs"
            }
            _ => "job",
        };
        refuse(field, error.to_string())
    })
}

impl NodeConfig {
    /// `[security] leaf_lifetime_override_secs` exists to qualify renewal in a
    /// soak run. It must never reach a cluster whose class is production or
    /// undeclared, and it may only shorten both leaf classes it touches.
    fn validate_leaf_lifetime_override(&self) -> Result<(), ConfigError> {
        use crate::sesame::ca::{INGRESS_LEAF_LIFETIME, MIN_LEAF_LIFETIME_OVERRIDE};
        use crate::testkit::safety::ClusterSafetyClass;
        let Some(seconds) = self.security.leaf_lifetime_override_secs else {
            return Ok(());
        };
        let refuse = |reason: String| ConfigError::Validation {
            field: "security.leaf_lifetime_override_secs".to_string(),
            context: "node config".to_string(),
            reason,
        };
        if self.testing.safety_class != ClusterSafetyClass::Development {
            return Err(refuse(
                "is a development-only soak setting; it requires \
                 [testing] safety_class = \"development\""
                    .to_string(),
            ));
        }
        let minimum = MIN_LEAF_LIFETIME_OVERRIDE.as_secs();
        let maximum = INGRESS_LEAF_LIFETIME.as_secs();
        if !(minimum..=maximum).contains(&seconds) {
            return Err(refuse(format!(
                "must be between {minimum} and {maximum} seconds, got {seconds}"
            )));
        }
        Ok(())
    }

    /// Validate the parsed node configuration.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.reporting_tree.max_events_per_report
            != crate::reporting::transport::MAX_EVENTS_PER_REPORT
        {
            return Err(ConfigError::Validation {
                field: "reporting_tree.max_events_per_report".into(),
                context: "node config".into(),
                reason: "0.1.0 supports a fixed 100-event admission limit; custom limits are not supported".into(),
            });
        }
        self.node.validate()?;
        self.alerts.validate()?;
        self.images.trust_policy.validate()?;
        // Storage paths must be absolute
        let paths = [
            ("storage.data", &self.storage.data),
            ("storage.images", &self.storage.images),
            ("storage.logs", &self.storage.logs),
            ("storage.metrics", &self.storage.metrics),
            ("storage.volumes", &self.storage.volumes),
        ];
        let allowed_host_paths = self
            .storage
            .allowed_host_paths
            .iter()
            .map(|path| ("storage.allowed_host_paths", path));
        for (field, path) in paths.into_iter().chain(allowed_host_paths) {
            if !path.is_absolute() {
                return Err(ConfigError::NonAbsolutePath {
                    field: field.to_string(),
                    path: path.clone(),
                });
            }
        }

        // Each secret provider runs an absolute binary within bounds (#1123).
        for (name, provider) in &self.secret_providers {
            provider
                .validate()
                .map_err(|reason| ConfigError::Validation {
                    field: format!("secret_providers.{name}"),
                    context: "node config".to_string(),
                    reason,
                })?;
        }

        // Port range validation
        if self.network.port_range.start >= self.network.port_range.end {
            return Err(ConfigError::InvalidPortRange {
                value: format!(
                    "{}-{}",
                    self.network.port_range.start, self.network.port_range.end
                ),
                reason: "start must be less than end".to_string(),
            });
        }

        // Upgrade keys must parse; retention must keep at least one version
        let upgrade_validation = |field: &str, reason: String| ConfigError::Validation {
            field: field.to_string(),
            context: "node config".to_string(),
            reason,
        };
        if let Some(key) = &self.upgrades.external_signing_key {
            crate::upgrade::signing::parse_public_key(key)
                .map_err(|e| upgrade_validation("upgrades.external_signing_key", e.to_string()))?;
        }
        for key in self.upgrades.release_keys_override.iter().flatten() {
            crate::upgrade::signing::parse_public_key(key)
                .map_err(|e| upgrade_validation("upgrades.release_keys_override", e.to_string()))?;
        }
        if self.upgrades.retain_versions == 0 {
            return Err(upgrade_validation(
                "upgrades.retain_versions",
                "must retain at least one version".to_string(),
            ));
        }
        if self.upgrades.max_boot_attempts == 0 {
            // With a zero budget, startup reverts every upgrade on its first
            // boot (`boot_attempts + 1 > 0`), so no upgrade can ever commit.
            return Err(upgrade_validation(
                "upgrades.max_boot_attempts",
                "must allow at least one boot attempt".to_string(),
            ));
        }
        if let Some(dir) = &self.upgrades.binary_dir
            && !dir.is_absolute()
        {
            return Err(ConfigError::NonAbsolutePath {
                field: "upgrades.binary_dir".to_string(),
                path: dir.clone(),
            });
        }

        // A log smaller than a few records would drop each record as soon
        // as the next arrived, which is no audit trail at all (#685).
        if self.storage.audit_max_bytes < crate::bun::audit::MIN_AUDIT_MAX_BYTES {
            return Err(ConfigError::Validation {
                field: "storage.audit_max_bytes".into(),
                context: "node config".into(),
                reason: format!(
                    "must be at least {} bytes",
                    crate::bun::audit::MIN_AUDIT_MAX_BYTES
                ),
            });
        }

        // Retaining zero would delete every snapshot the moment it was
        // taken (or, with an upload destination, the moment it shipped).
        let snapshots = &self.storage.snapshots;
        if snapshots.interval_secs > 0 && snapshots.retain == 0 {
            return Err(ConfigError::Validation {
                field: "storage.snapshots.retain".into(),
                context: "node config".into(),
                reason: "must retain at least one snapshot when interval_secs is set".into(),
            });
        }
        // A zero deadline would abandon every export before it started.
        if snapshots.upload_url.is_some() && snapshots.upload_timeout_secs == 0 {
            return Err(ConfigError::Validation {
                field: "storage.snapshots.upload_timeout_secs".into(),
                context: "node config".into(),
                reason: "must be greater than zero when upload_url is set".into(),
            });
        }

        // A zero deadline would fail every stop before the runtime answered,
        // leaving every workload owned and unstoppable.
        if self.runtime.stop_confirmation_timeout_secs == 0 {
            return Err(ConfigError::Validation {
                field: "runtime.stop_confirmation_timeout_secs".into(),
                context: "node config".into(),
                reason: "must be greater than zero".into(),
            });
        }

        self.validate_leaf_lifetime_override()?;

        // A bad operator CIDR would otherwise surface only as a warning when
        // the firewall reconciles, leaving the operator locked out with no
        // clear cause.
        for value in &self.security.operator_cidrs {
            crate::firewall::rules::parse_cidr(value).map_err(|error| ConfigError::Validation {
                field: "security.operator_cidrs".to_string(),
                context: "node config".to_string(),
                reason: error.to_string(),
            })?;
        }
        for value in &self.security.bootstrap_peers {
            crate::firewall::rules::parse_cidr(value).map_err(|error| ConfigError::Validation {
                field: "security.bootstrap_peers".to_string(),
                context: "node config".to_string(),
                reason: error.to_string(),
            })?;
        }

        self.testing
            .validate()
            .map_err(|error| ConfigError::Validation {
                field: "testing".to_string(),
                context: "node config".to_string(),
                reason: error.to_string(),
            })?;

        // Service discovery needs the eBPF data path. A VIP the DNS
        // responder hands out only routes because the eBPF connect hook
        // rewrites it to a live backend. With `[dns] enabled` but `[ebpf]`
        // off, every resolved VIP is a black hole: the deploy would look
        // fine and silently never route. Reject that up front rather than
        // failing opaquely at connect time (12b.4, non-eBPF fallback).
        if self.dns.enabled && !self.ebpf.enabled {
            return Err(ConfigError::Validation {
                field: "dns.enabled".to_string(),
                context: "node config".to_string(),
                reason: "service discovery needs the eBPF data path; \
                         set [ebpf] enabled = true or disable [dns]"
                    .to_string(),
            });
        }

        // Reserved resources must parse
        parse_cpu_millicores(&self.resources.reserved_cpu).map_err(|_| {
            ConfigError::Validation {
                field: "resources.reserved_cpu".to_string(),
                context: "node config".to_string(),
                reason: format!("invalid resource value {:?}", self.resources.reserved_cpu),
            }
        })?;
        parse_byte_size(&self.resources.reserved_memory).map_err(|_| ConfigError::Validation {
            field: "resources.reserved_memory".to_string(),
            context: "node config".to_string(),
            reason: format!(
                "invalid resource value {:?}",
                self.resources.reserved_memory
            ),
        })?;

        // The registry storage cap must parse (M23): the binary reads it with
        // `unwrap_or(0)`, and 0 means "unlimited", so a typo like "10GBB" would
        // silently disable the cap. Fail here instead. `0` (explicit unlimited)
        // parses fine.
        parse_byte_size(&self.images.max_storage).map_err(|_| ConfigError::Validation {
            field: "images.max_storage".to_string(),
            context: "node config".to_string(),
            reason: format!("invalid resource value {:?}", self.images.max_storage),
        })?;

        // Periodic intervals feed `tokio::time::interval`, which panics on a
        // zero period (OBS4). The runtime also clamps these defensively, but
        // reject zero here so the operator gets a clear error rather than a
        // silent 1-second fallback.
        for (field, value) in [
            (
                "metrics.collection_interval_secs",
                self.metrics.collection_interval_secs,
            ),
            (
                "metrics.rollup_interval_secs",
                self.metrics.rollup_interval_secs,
            ),
            (
                "metrics.app_scrape_interval_secs",
                self.metrics.app_scrape_interval_secs,
            ),
            ("logs.export_interval_secs", self.logs.export_interval_secs),
            (
                "reporting_tree.report_interval_secs",
                self.reporting_tree.report_interval_secs,
            ),
        ] {
            if value == 0 {
                return Err(ConfigError::Validation {
                    field: field.to_string(),
                    context: "node config".to_string(),
                    reason: "must be greater than zero".to_string(),
                });
            }
        }

        self.validate_stale_report_timeout()?;
        if self.reporting_tree.stale_node_grace_secs == 0 {
            return Err(ConfigError::Validation {
                field: "reporting_tree.stale_node_grace_secs".to_string(),
                context: "node config".to_string(),
                reason: "must be greater than zero".to_string(),
            });
        }
        self.validate_smoker_durations()
    }

    /// Fault durations must satisfy `0 < default <= max <= 1 day`. A default
    /// above the maximum refuses every fault injected without `--duration`,
    /// a zero refuses every timed fault, and `FaultRule::new` would silently
    /// cut anything over a day to 24 h.
    fn validate_smoker_durations(&self) -> Result<(), ConfigError> {
        let smoker = &self.smoker;
        let max_secs = crate::smoker::types::MAX_FAULT_DURATION_NS / 1_000_000_000;
        let (field, reason) = if smoker.default_duration_secs == 0 {
            (
                "default_duration_secs",
                "must be greater than zero".to_string(),
            )
        } else if smoker.default_duration_secs > smoker.max_duration_secs {
            (
                "default_duration_secs",
                format!(
                    "must be at most smoker.max_duration_secs ({}s)",
                    smoker.max_duration_secs
                ),
            )
        } else if smoker.max_duration_secs > max_secs {
            (
                "max_duration_secs",
                format!("must be at most {max_secs}s (one day)"),
            )
        } else {
            return Ok(());
        };
        Err(ConfigError::Validation {
            field: format!("smoker.{field}"),
            context: "node config".to_string(),
            reason,
        })
    }

    /// A stale timeout at or below the report interval marks every node
    /// stale between two of its own reports, and the report worker
    /// multiplies the timeout into a `Duration`, which overflows near
    /// u64::MAX seconds.
    fn validate_stale_report_timeout(&self) -> Result<(), ConfigError> {
        let tree = &self.reporting_tree;
        let max = super::node::MAX_STALE_REPORT_TIMEOUT_SECS;
        let reason = if tree.stale_report_timeout_secs <= tree.report_interval_secs {
            format!(
                "must be greater than reporting_tree.report_interval_secs ({}s)",
                tree.report_interval_secs
            )
        } else if tree.stale_report_timeout_secs > max {
            format!("must be at most {max}s (one day)")
        } else {
            return Ok(());
        };
        Err(ConfigError::Validation {
            field: "reporting_tree.stale_report_timeout_secs".to_string(),
            context: "node config".to_string(),
            reason,
        })
    }

    /// The ports this node serves on from its config: the cluster ports, the
    /// registry, and ingress and DNS when they run. Port 0 (ask the OS) is
    /// left out. Bun keeps the host-port allocator off these, together with
    /// the API port from `--listen`, so a workload is never published on one.
    pub fn service_ports(&self) -> Vec<u16> {
        let mut ports = vec![
            self.cluster.gossip_port,
            self.cluster.raft_port,
            self.cluster.reporting_port,
            self.images.registry_port,
        ];
        if self.ingress.enabled {
            ports.extend([self.ingress.http_port, self.ingress.https_port]);
        }
        if self.dns.enabled
            && let Ok(listen) = self.dns.listen.parse::<std::net::SocketAddr>()
        {
            ports.push(listen.port());
        }
        ports.retain(|port| *port != 0);
        ports
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::app::AppSpec;
    use crate::config::types::ConfigFileSpec;
    use std::path::PathBuf;

    fn config_with_app(name: &str, app: AppSpec) -> Config {
        let mut config = Config::default();
        config.app.insert(name.to_string(), app);
        config
    }

    fn minimal_app() -> AppSpec {
        toml::from_str(r#"image = "test:v1""#).unwrap()
    }

    fn app_with_metrics(extra: &str) -> AppSpec {
        toml::from_str(&format!("image = \"test:v1\"\n{extra}")).unwrap()
    }

    /// #1044: a host app's image-less init runs its command on the host,
    /// where the allowlist names binaries by their full path.
    fn host_app_with_init(init: &str) -> Config {
        config_with_app(
            "worker",
            toml::from_str(&format!(
                "exec = \"/usr/bin/python3\"\ncommand = [\"worker.py\"]\n[[init]]\n{init}"
            ))
            .unwrap(),
        )
    }

    #[test]
    fn a_host_apps_init_with_a_bare_command_name_is_warned() {
        let config = host_app_with_init("command = [\"echo\", \"hi\"]");
        config.validate().unwrap();

        let warnings = config.warnings();

        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("default/worker")
                && warnings[0].contains("\"echo\"")
                && warnings[0].contains("full path"),
            "{}",
            warnings[0]
        );
    }

    /// #2114: a standby the spec alone shows can't work is refused when
    /// the config is validated, naming the field and the fix.
    #[test]
    fn a_standby_on_an_app_with_three_replicas_is_refused() {
        let app: AppSpec = toml::from_str(
            "image = 'postgres:17'\nreplicas = 3\n[[volumes]]\npath = '/data'\n\
             [standby]\nmax_loss = '5m'\n",
        )
        .unwrap();
        let error = config_with_app("db", app)
            .validate()
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("standby") && error.contains("replicas = 1"),
            "{error}"
        );
        let ok: AppSpec = toml::from_str(
            "image = 'postgres:17'\n[[volumes]]\npath = '/data'\n[standby]\nmax_loss = '5m'\n",
        )
        .unwrap();
        config_with_app("db", ok).validate().unwrap();
    }

    #[test]
    fn a_host_app_cannot_set_a_pids_limit() {
        let app: AppSpec = toml::from_str("exec = \"/usr/bin/true\"\npids = 64").unwrap();
        let error = config_with_app("worker", app).validate().unwrap_err();
        assert!(error.to_string().contains("pids"), "{error}");
    }

    #[test]
    fn a_host_apps_init_with_a_full_path_is_not_warned() {
        let config = host_app_with_init("command = [\"/bin/echo\", \"hi\"]");

        assert!(config.warnings().is_empty(), "{:?}", config.warnings());
    }

    #[test]
    fn an_init_with_its_own_image_is_never_warned() {
        let host = host_app_with_init("image = \"busybox:1\"\ncommand = [\"echo\", \"hi\"]");
        let container = config_with_app(
            "web",
            toml::from_str("image = \"web:v1\"\n[[init]]\ncommand = [\"echo\", \"hi\"]").unwrap(),
        );

        assert!(host.warnings().is_empty(), "{:?}", host.warnings());
        assert!(
            container.warnings().is_empty(),
            "{:?}",
            container.warnings()
        );
    }

    #[test]
    fn a_config_cannot_choose_instance_ordinals() {
        let config = config_with_app("web", app_with_metrics("replicas = 2\nordinals = [4, 7]"));
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, .. } if field == "ordinals"),
            "{err:?}"
        );
    }

    #[test]
    fn an_owner_must_look_like_a_token_name() {
        let config = config_with_app("web", app_with_metrics("owner = 'pg-failover'"));
        config.validate().unwrap();
        for bad in ["owner = ''", "owner = 'two words'"] {
            let err = config_with_app("web", app_with_metrics(bad))
                .validate()
                .unwrap_err();
            assert!(
                matches!(err, ConfigError::Validation { ref field, .. } if field == "owner"),
                "{bad}: {err:?}"
            );
        }
    }

    #[test]
    fn metrics_on_the_app_port_is_valid() {
        let config = config_with_app("web", app_with_metrics("port = 8080\nmetrics = {}"));
        config.validate().unwrap();
    }

    #[test]
    fn metrics_without_any_port_is_rejected() {
        let config = config_with_app("web", app_with_metrics("metrics = {}"));
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, ref reason, .. }
                if field == "metrics" && reason.contains("no port")),
            "{err:?}"
        );
    }

    #[test]
    fn metrics_port_zero_is_rejected() {
        let config = config_with_app("web", app_with_metrics("metrics = { port = 0 }"));
        assert!(config.validate().is_err());
    }

    #[test]
    fn metrics_path_must_be_absolute() {
        let config = config_with_app(
            "web",
            app_with_metrics("metrics = { port = 9797, path = \"metrics\" }"),
        );
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref reason, .. }
                if reason.contains("start with '/'")),
            "{err:?}"
        );
    }

    #[test]
    fn node_config_defaults_are_valid() {
        // H1: the whole-config validator now runs at startup, so the shipped
        // defaults must pass it (absolute paths, sane ranges, non-zero
        // intervals, dns-off-by-default so the dns/ebpf rail is inert).
        crate::config::NodeConfig::default().validate().unwrap();
    }

    fn labels_error(labels: &[(&str, String)]) -> Option<String> {
        let mut node = crate::config::NodeConfig::default();
        node.node.labels = labels
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect();
        node.validate().err().map(|error| error.to_string())
    }

    /// #3454: gossip carries at most 16 labels, of 64 bytes a part and 512
    /// bytes together, and used to drop the rest in silence. An app that
    /// requires a dropped label could never run on the node.
    #[test]
    fn node_labels_over_what_gossip_carries_are_refused() {
        let keys: Vec<String> = (0..17).map(|index| format!("key-{index:02}")).collect();
        let many: Vec<(&str, String)> = keys.iter().map(|key| (key.as_str(), "v".into())).collect();
        assert_eq!(labels_error(&many[..16]), None);
        let error = labels_error(&many).unwrap();
        assert!(
            error.contains("17 labels") && error.contains("at most 16"),
            "{error}"
        );

        assert_eq!(labels_error(&[("zone", "v".repeat(64))]), None);
        let error = labels_error(&[("rack", "r1".into()), ("zone", "v".repeat(65))]).unwrap();
        assert!(
            error.contains("\"zone\"")
                && error.contains("65 bytes")
                && error.contains("at most 64"),
            "{error}"
        );
        let (fits, long) = ("k".repeat(64), "k".repeat(65));
        assert_eq!(labels_error(&[(&fits, "v".into())]), None);
        let error = labels_error(&[(&long, "v".into())]).unwrap();
        assert!(
            error.contains(&long) && error.contains("65 bytes"),
            "{error}"
        );

        // Eight labels of 6 and 58 bytes are 512 bytes together.
        let mut full: Vec<(&str, String)> = keys[..8]
            .iter()
            .map(|key| (key.as_str(), "v".repeat(58)))
            .collect();
        assert_eq!(labels_error(&full), None);
        full[7].1.push('v');
        let error = labels_error(&full).unwrap();
        assert!(
            error.contains("513 bytes") && error.contains("at most 512"),
            "{error}"
        );
    }

    /// Every label a node may have, beside the longest node name, still fits
    /// every probe with the largest leader hint, recovery id and job summary.
    #[test]
    fn the_longest_node_name_with_the_most_labels_is_accepted() {
        let mut node = crate::config::NodeConfig::default();
        node.node.name = Some("n".repeat(crate::config::node::MAX_NODE_NAME_BYTES));
        node.node.labels = (0..16)
            .map(|index| (format!("{index:0>16}"), "v".repeat(16)))
            .collect();
        node.validate().unwrap();
    }

    #[test]
    fn node_config_rejects_a_zero_metric_interval() {
        let mut node = crate::config::NodeConfig::default();
        node.metrics.collection_interval_secs = 0;
        let err = node.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, .. }
                if field == "metrics.collection_interval_secs"),
            "expected a collection-interval validation error, got {err:?}"
        );
    }

    #[test]
    fn node_config_rejects_a_zero_report_interval() {
        // `tokio::time::interval` panics on a zero period, which would take
        // the report worker down as soon as it starts.
        let mut node = crate::config::NodeConfig::default();
        node.reporting_tree.report_interval_secs = 0;
        let err = node.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, .. }
                if field == "reporting_tree.report_interval_secs"),
            "expected a report-interval validation error, got {err:?}"
        );
    }

    fn stale_report_timeout_error(stale: u64, interval: u64) -> Option<ConfigError> {
        let mut node = crate::config::NodeConfig::default();
        node.reporting_tree.report_interval_secs = interval;
        node.reporting_tree.stale_report_timeout_secs = stale;
        node.validate().err()
    }

    fn is_stale_timeout_error(error: Option<ConfigError>) -> bool {
        matches!(error, Some(ConfigError::Validation { ref field, .. })
            if field == "reporting_tree.stale_report_timeout_secs")
    }

    #[test]
    fn node_config_rejects_a_zero_stale_report_timeout() {
        assert!(is_stale_timeout_error(stale_report_timeout_error(0, 5)));
    }

    #[test]
    fn stale_report_timeout_must_be_longer_than_the_report_interval() {
        // A timeout at or below the interval marks every node stale between
        // two of its own reports.
        assert!(is_stale_timeout_error(stale_report_timeout_error(5, 5)));
        assert!(is_stale_timeout_error(stale_report_timeout_error(4, 5)));
        assert!(stale_report_timeout_error(6, 5).is_none());
    }

    #[test]
    fn stale_report_timeout_is_capped() {
        // The report worker multiplies the timeout into a `Duration`, which
        // panics on overflow near u64::MAX seconds.
        let max = crate::config::node::MAX_STALE_REPORT_TIMEOUT_SECS;
        assert!(is_stale_timeout_error(stale_report_timeout_error(
            u64::MAX,
            5
        )));
        assert!(is_stale_timeout_error(stale_report_timeout_error(
            max + 1,
            5
        )));
        assert!(stale_report_timeout_error(max, 5).is_none());
    }

    fn refused_field(node: &crate::config::NodeConfig) -> Option<String> {
        match node.validate() {
            Err(ConfigError::Validation { field, .. }) => Some(field),
            Err(other) => panic!("unexpected error {other:?}"),
            Ok(()) => None,
        }
    }

    #[test]
    fn node_config_rejects_a_zero_stale_node_grace() {
        // Zero would move a live node's replicas the moment its reports go
        // stale.
        let mut node = crate::config::NodeConfig::default();
        node.reporting_tree.stale_node_grace_secs = 0;
        assert_eq!(
            refused_field(&node).as_deref(),
            Some("reporting_tree.stale_node_grace_secs")
        );
    }

    #[test]
    fn smoker_durations_must_satisfy_zero_below_default_below_max_below_a_day() {
        let smoker = |default, max| {
            let mut node = crate::config::NodeConfig::default();
            node.smoker.default_duration_secs = default;
            node.smoker.max_duration_secs = max;
            refused_field(&node)
        };
        let default_field = Some("smoker.default_duration_secs".to_string());
        let max_field = Some("smoker.max_duration_secs".to_string());
        // A default above the maximum refuses every fault given no duration.
        assert_eq!(smoker(600, 300), default_field);
        assert_eq!(smoker(0, 3600), default_field);
        // Zero refuses every timed fault.
        assert_eq!(smoker(0, 0), default_field);
        // Over a day, FaultRule::new would silently cut it to 24 h.
        assert_eq!(smoker(600, 86_401), max_field);
        assert_eq!(smoker(300, 300), None);
        assert_eq!(smoker(1, 86_400), None);
    }

    #[test]
    fn node_config_rejects_a_zero_stop_confirmation_timeout() {
        let mut node = crate::config::NodeConfig::default();
        node.runtime.stop_confirmation_timeout_secs = 0;
        let err = node.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, .. }
                if field == "runtime.stop_confirmation_timeout_secs"),
            "expected a stop-confirmation validation error, got {err:?}"
        );
    }

    #[test]
    fn node_config_rejects_an_unparseable_max_storage() {
        let mut node = crate::config::NodeConfig::default();
        node.images.max_storage = "10GBB".to_string();
        let err = node.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, .. } if field == "images.max_storage"),
            "expected a max_storage validation error, got {err:?}"
        );
        // Explicit "0" (unlimited) still validates.
        node.images.max_storage = "0".to_string();
        node.validate().unwrap();
    }

    #[test]
    fn node_config_rejects_dns_without_ebpf() {
        let mut node = crate::config::NodeConfig::default();
        node.dns.enabled = true;
        node.ebpf.enabled = false;
        let err = node.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, .. } if field == "dns.enabled"),
            "expected a dns/ebpf validation error, got {err:?}"
        );
    }

    #[test]
    fn app_and_job_cannot_share_a_name_in_one_namespace() {
        let mut config =
            Config::parse("[app.web]\nimage = 'web:v1'\n[job.web]\nimage = 'job:v1'\n").unwrap();
        assert!(config.validate().is_err());
        assert!(config.validate_against(&[]).is_err());
        config.job.get_mut("web").unwrap().namespace = Some("batch".into());
        config.validate().unwrap();
        config.validate_against(&[]).unwrap();
    }

    #[test]
    fn workload_labels_reject_unsafe_or_ambiguous_names() {
        let oversized = "a".repeat(64);
        for label in [
            "",
            ".",
            "..",
            "../outside",
            "a/b",
            "a\\b",
            "a__b",
            "Bad",
            "a b",
            "-a",
            "a-",
            "é",
            oversized.as_str(),
        ] {
            for target in [
                "app",
                "job",
                "app namespace",
                "job namespace",
                "declared namespace",
            ] {
                let mut config = Config::default();
                match target {
                    "app" => {
                        config.app.insert(label.into(), minimal_app());
                    }
                    "job" => {
                        config
                            .job
                            .insert(label.into(), toml::from_str("image = 'job:v1'").unwrap());
                    }
                    "app namespace" => {
                        let mut spec = minimal_app();
                        spec.namespace = Some(label.into());
                        config.app.insert("web".into(), spec);
                    }
                    "job namespace" => {
                        let mut spec: super::super::job::JobSpec =
                            toml::from_str("image = 'job:v1'").unwrap();
                        spec.namespace = Some(label.into());
                        config.job.insert("batch".into(), spec);
                    }
                    _ => {
                        config
                            .namespace
                            .insert(label.into(), toml::from_str("").unwrap());
                    }
                }
                assert!(config.validate().is_err(), "accepted {target}: {label:?}");
                assert!(
                    config.validate_against(&[]).is_err(),
                    "accepted {target}: {label:?}"
                );
            }
        }
    }

    #[test]
    fn workload_labels_accept_dns_label_boundaries() {
        for label in [
            "a".to_owned(),
            "0".to_owned(),
            "web-g17".to_owned(),
            "a".repeat(63),
        ] {
            let mut config = config_with_app(&label, minimal_app());
            config.app.get_mut(&label).unwrap().namespace = Some(label.clone());
            config
                .namespace
                .insert(label.clone(), toml::from_str("").unwrap());
            config.validate().unwrap();
            config.validate_against(&[]).unwrap();
        }
    }

    #[test]
    fn validate_app_missing_image_rejected() {
        let app: AppSpec = toml::from_str("replicas = 1").unwrap();
        let config = config_with_app("test", app);
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::MissingImage { ref name } if name == "test"),
            "expected MissingImage, got {err:?}"
        );
    }

    /// No runtime can start a `command` with no image, exec or script, so
    /// lint refuses it instead of every launch failing.
    #[test]
    fn an_app_with_only_a_command_is_refused() {
        let app: AppSpec = toml::from_str("command = [\"/bin/true\"]").unwrap();
        let config = config_with_app("x", app);
        let error = config.validate().unwrap_err();
        assert!(
            matches!(&error, ConfigError::Validation { field, .. } if field == "command"),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("image"), "{message}");
        assert!(message.contains("exec"), "{message}");
    }

    /// #631: `spread_across` names a label key. A `key=value` there is a
    /// `required` selector written in the wrong place, and an empty one
    /// names nothing; both are refused by name, and a key is accepted.
    #[test]
    fn a_spread_goal_must_name_a_label_key() {
        let spread = |label: &str| {
            let app: AppSpec = toml::from_str(&format!(
                "image = \"a:1\"\n[placement]\nspread_across = {label:?}\n"
            ))
            .unwrap();
            config_with_app("web", app).validate()
        };
        assert!(spread("zone").is_ok());
        for refused in ["", "zone=a", "my zone"] {
            let error = spread(refused).unwrap_err();
            assert!(
                matches!(&error, ConfigError::Validation { field, .. } if field == "spread_across"),
                "{refused:?}: {error:?}"
            );
        }
    }

    #[test]
    fn validate_config_file_both_content_and_source_rejected() {
        let mut app = minimal_app();
        app.config_file.push(ConfigFileSpec {
            path: PathBuf::from("/etc/app.conf"),
            content: Some("data".to_string()),
            source: Some("configs/app.conf".to_string()),
        });
        let config = config_with_app("test", app);
        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidConfigFile { .. })
        ));
    }

    #[test]
    fn validate_config_file_neither_content_nor_source_rejected() {
        let mut app = minimal_app();
        app.config_file.push(ConfigFileSpec {
            path: PathBuf::from("/etc/app.conf"),
            content: None,
            source: None,
        });
        let config = config_with_app("test", app);
        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidConfigFile { .. })
        ));
    }

    #[test]
    fn validate_port_zero_rejected() {
        let mut app = minimal_app();
        app.port = Some(0);
        let config = config_with_app("test", app);
        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidPort { .. })
        ));
    }

    #[test]
    fn a_container_app_whose_memory_limit_is_below_the_runc_floor_is_refused() {
        let app: AppSpec = toml::from_str("image = \"test:v1\"\nmemory = \"4Mi-8Mi\"").unwrap();
        let err = config_with_app("tiny", app).validate().unwrap_err();
        let message = err.to_string();
        assert!(message.contains("8Mi"), "{message}");
        assert!(message.contains("16Mi"), "{message}");
    }

    #[test]
    fn a_container_app_may_request_below_the_runc_floor_if_its_limit_reaches_it() {
        let app: AppSpec = toml::from_str("image = \"test:v1\"\nmemory = \"1Mi-16Mi\"").unwrap();
        config_with_app("small", app).validate().unwrap();
    }

    #[test]
    fn a_sidecar_whose_memory_limit_is_below_the_runc_floor_is_refused() {
        let app: AppSpec =
            toml::from_str("image = \"test:v1\"\n[[sidecar]]\nname = \"proxy\"\nmemory = \"8Mi\"")
                .unwrap();
        let message = config_with_app("web", app)
            .validate()
            .unwrap_err()
            .to_string();
        assert!(message.contains("sidecar"), "{message}");
        assert!(message.contains("16Mi"), "{message}");
    }

    #[test]
    fn a_host_app_has_no_runc_memory_floor() {
        let app: AppSpec = toml::from_str("script = \"sleep 1\"\nmemory = \"1Mi\"").unwrap();
        config_with_app("host", app).validate().unwrap();
    }

    #[test]
    fn validate_valid_app_passes() {
        let config = config_with_app("test", minimal_app());
        config.validate().unwrap();
    }

    #[test]
    fn image_process_fields_parse_and_validate() {
        let app: AppSpec = toml::from_str(
            r#"
            image = "ghcr.io/stefanprodan/podinfo:6.15.0"
            args = ["--port=9898"]
            working_dir = "/home/app"
            run_as_user = 100
            run_as_group = 101
            "#,
        )
        .unwrap();
        assert_eq!(app.args, ["--port=9898"]);
        assert_eq!(app.run_as_user, Some(100));
        config_with_app("podinfo", app).validate().unwrap();
    }

    #[test]
    fn relative_working_dir_rejected() {
        let mut app = minimal_app();
        app.working_dir = Some(PathBuf::from("home/app"));
        let err = config_with_app("test", app).validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, .. } if field == "working_dir"),
            "{err:?}"
        );
    }

    #[test]
    fn args_on_a_process_workload_rejected() {
        let app: AppSpec = toml::from_str(
            r#"
            script = "echo hi"
            args = ["--verbose"]
            "#,
        )
        .unwrap();
        let err = config_with_app("test", app).validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, .. } if field == "args/working_dir"),
            "{err:?}"
        );
    }

    #[test]
    fn unknown_deploy_strategy_is_rejected() {
        // "bluegreen" used to mean "rolling", silently.
        let error = toml::from_str::<AppSpec>(
            r#"
            image = "web:v1"
            [deploy]
            strategy = "bluegreen"
        "#,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("unknown variant"),
            "an unknown strategy must fail to parse: {error}"
        );
        for strategy in ["rolling", "blue-green"] {
            let app: AppSpec = toml::from_str(&format!(
                "image = \"web:v1\"\n[deploy]\nstrategy = \"{strategy}\"\n"
            ))
            .unwrap();
            config_with_app("web", app).validate().unwrap();
        }
    }

    #[test]
    fn an_over_long_deploy_timeout_is_refused() {
        // The deploy worker adds these to `Instant::now()`, which panics
        // on overflow (#2378). A day and an hour are the caps.
        for (field, value) in [
            ("health_timeout", "9223372036854775807s"),
            ("health_timeout", "86401s"),
            ("drain_timeout", "86401s"),
            ("drain_timeout", "3601s"),
        ] {
            let app: AppSpec = toml::from_str(&format!(
                "image = \"web:v1\"\n[deploy]\n{field} = \"{value}\"\n"
            ))
            .unwrap();
            let err = config_with_app("web", app).validate().unwrap_err();
            assert!(
                matches!(&err, ConfigError::Validation { field: f, reason, .. }
                    if f == "deploy" && reason.contains(field) && reason.contains("at most")),
                "{field} = {value}: {err:?}"
            );
        }
        let app: AppSpec = toml::from_str(
            "image = \"web:v1\"\n[deploy]\nhealth_timeout = \"24h\"\ndrain_timeout = \"1h\"\n",
        )
        .unwrap();
        config_with_app("web", app).validate().unwrap();
    }

    #[test]
    fn unparseable_drain_timeout_is_rejected() {
        for (field, value) in [
            ("drain_timeout", "1m30s"),
            ("drain_timeout", "500ms"),
            ("health_timeout", "a minute"),
        ] {
            let app: AppSpec = toml::from_str(&format!(
                "image = \"web:v1\"\n[deploy]\n{field} = \"{value}\"\n"
            ))
            .unwrap();
            let err = config_with_app("web", app).validate().unwrap_err();
            assert!(
                matches!(err, ConfigError::Validation { field: ref f, ref reason, .. }
                    if f == "deploy" && reason.contains(field) && reason.contains(value)),
                "{field} = {value:?} must be refused, not replaced by the default: {err:?}"
            );
        }
        let app: AppSpec = toml::from_str(
            "image = \"web:v1\"\n[deploy]\ndrain_timeout = \"90s\"\nhealth_timeout = \"2m\"\n",
        )
        .unwrap();
        config_with_app("web", app).validate().unwrap();
    }

    fn stop_refusal(app_toml: &str) -> Option<(String, String)> {
        let app: AppSpec = toml::from_str(app_toml).unwrap();
        match config_with_app("web", app).validate() {
            Ok(()) => None,
            Err(ConfigError::Validation { field, reason, .. }) => Some((field, reason)),
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn stop_hooks_on_a_container_app_validate() {
        assert_eq!(
            stop_refusal(
                "image = \"web:v1\"\nstop_signal = \"SIGQUIT\"\nstop_grace = \"45s\"\n\
                 pre_stop = [\"nginx\", \"-s\", \"quit\"]\npre_stop_timeout = \"10s\"\n"
            ),
            None
        );
    }

    /// The field and reason a sidecar refusal gives, or `None` when the
    /// app validates.
    fn sidecar_refusal(app_toml: &str) -> Option<(String, String)> {
        stop_refusal(app_toml)
    }

    #[test]
    fn sidecars_on_a_container_app_validate() {
        assert_eq!(
            sidecar_refusal(
                "image = \"web:v1\"\n[[sidecar]]\nname = \"proxy\"\nimage = \"envoy:1\"\n\
                 env = { MODE = \"edge\", TOKEN = \"PROVIDER[vault:proxy/token]\" }\n\
                 [[sidecar]]\nname = \"logs\"\ncommand = [\"ship\"]\n"
            ),
            None
        );
    }

    #[test]
    fn a_host_app_cannot_have_a_sidecar() {
        let (field, reason) = sidecar_refusal(
            "exec = \"/bin/sleep\"\n[[sidecar]]\nname = \"proxy\"\nimage = \"envoy:1\"\n",
        )
        .unwrap();
        assert_eq!(field, "sidecar");
        assert!(reason.contains("network namespace"), "{reason}");
    }

    #[test]
    fn a_sidecar_name_must_be_a_unique_dns_label() {
        let (field, _) =
            sidecar_refusal("image = \"web:v1\"\n[[sidecar]]\nname = \"Proxy_1\"\n").unwrap();
        assert_eq!(field, "sidecar.name");
        let (field, reason) = sidecar_refusal(
            "image = \"web:v1\"\n[[sidecar]]\nname = \"p\"\n[[sidecar]]\nname = \"p\"\n",
        )
        .unwrap();
        assert_eq!(field, "sidecar");
        assert!(reason.contains("two sidecars"), "{reason}");
    }

    #[test]
    fn an_encrypted_sidecar_env_value_is_refused() {
        let (_, reason) = sidecar_refusal(
            "image = \"web:v1\"\n[[sidecar]]\nname = \"p\"\nenv = { K = \"ENC[AGE:abc]\" }\n",
        )
        .unwrap();
        assert!(reason.contains("app's env"), "{reason}");
    }

    /// #1498: an init container's own env takes plain values and provider
    /// references. An encrypted value belongs in the app's env, which the
    /// init inherits, as with a sidecar.
    #[test]
    fn an_init_containers_env_validates_but_an_encrypted_value_is_refused() {
        assert_eq!(
            stop_refusal(
                "image = \"web:v1\"\n[[init]]\ncommand = [\"wait\"]\n\
                 env = { ADDR = \"frontend:80\", TOKEN = \"PROVIDER[vault:web/token]\" }\n"
            ),
            None
        );
        let (field, reason) = stop_refusal(
            "image = \"web:v1\"\n[[init]]\ncommand = [\"wait\"]\nenv = { K = \"ENC[AGE:abc]\" }\n",
        )
        .unwrap();
        assert_eq!(field, "init");
        assert!(
            reason.contains("init container 0") && reason.contains("app's env"),
            "{reason}"
        );
    }

    /// #1315: each sidecar's cgroup is held to its app's allowlist, so the
    /// two combine.
    #[test]
    fn sidecars_and_an_egress_allowlist_validate_together() {
        assert_eq!(
            sidecar_refusal(
                "image = \"web:v1\"\n[egress]\nallow = [\"api.example.com:443\"]\n\
                 [[sidecar]]\nname = \"p\"\n",
            ),
            None
        );
    }

    /// #1315: a sidecar's stop fields are checked as an app's are.
    #[test]
    fn a_sidecars_stop_fields_validate_as_an_apps_do() {
        assert_eq!(
            sidecar_refusal(
                "image = \"web:v1\"\n[[sidecar]]\nname = \"logs\"\nstop_signal = \"SIGQUIT\"\n\
                 stop_grace = \"20s\"\npre_stop = [\"flush\"]\npre_stop_timeout = \"5s\"\n"
            ),
            None
        );
        let (field, reason) = sidecar_refusal(
            "image = \"web:v1\"\n[[sidecar]]\nname = \"logs\"\npre_stop_timeout = \"5s\"\n",
        )
        .unwrap();
        assert_eq!(field, "sidecar.logs.pre_stop_timeout");
        assert!(reason.contains("has none"), "{reason}");
        let (field, _) = sidecar_refusal(
            "image = \"web:v1\"\n[[sidecar]]\nname = \"logs\"\npre_stop = [\"\"]\n",
        )
        .unwrap();
        assert_eq!(field, "sidecar.logs.pre_stop");
    }

    /// #1315: a sidecar's health check is checked as an app's is, and a
    /// network check names its port: a sidecar has none of its own.
    #[test]
    fn a_sidecars_health_check_validates_as_an_apps_and_names_its_port() {
        assert_eq!(
            sidecar_refusal(
                "image = \"web:v1\"\nport = 8080\n[[sidecar]]\nname = \"proxy\"\n\
                 [sidecar.health]\npath = \"/ready\"\nport = 9901\n\
                 [[sidecar]]\nname = \"logs\"\n\
                 [sidecar.health]\nprotocol = \"exec\"\ncommand = [\"ship\", \"--ping\"]\n"
            ),
            None
        );
        // The app's port is the app's: the sidecar's check doesn't take it.
        let (field, reason) = sidecar_refusal(
            "image = \"web:v1\"\nport = 8080\n[[sidecar]]\nname = \"proxy\"\n\
             [sidecar.health]\nprotocol = \"tcp\"\n",
        )
        .unwrap();
        assert_eq!(field, "sidecar.proxy.health.port");
        assert!(reason.contains("port"), "{reason}");
        let (field, _) = sidecar_refusal(
            "image = \"web:v1\"\n[[sidecar]]\nname = \"proxy\"\n\
             [sidecar.health]\nport = 9901\n",
        )
        .unwrap();
        assert_eq!(field, "sidecar.proxy.health.path");
        let (field, _) = sidecar_refusal(
            "image = \"web:v1\"\n[[sidecar]]\nname = \"logs\"\n\
             [sidecar.health]\nprotocol = \"exec\"\ncommand = [\"ship\"]\ninterval = 1\n",
        )
        .unwrap();
        assert_eq!(field, "sidecar.logs.health.interval");
    }

    #[test]
    fn pre_stop_timeout_without_pre_stop_is_refused() {
        let (field, reason) =
            stop_refusal("image = \"web:v1\"\npre_stop_timeout = \"10s\"\n").unwrap();
        assert_eq!(field, "pre_stop_timeout");
        assert!(reason.contains("has none"), "{reason}");
    }

    #[test]
    fn pre_stop_with_an_empty_program_is_refused() {
        let (field, _) = stop_refusal("image = \"web:v1\"\npre_stop = [\" \", \"x\"]\n").unwrap();
        assert_eq!(field, "pre_stop");
    }

    #[test]
    fn a_host_apps_pre_stop_must_name_its_program_by_full_path() {
        let (field, reason) =
            stop_refusal("exec = \"/bin/sleep\"\npre_stop = [\"echo\", \"bye\"]\n").unwrap();
        assert_eq!(field, "pre_stop");
        assert!(reason.contains("absolute path"), "{reason}");
        assert_eq!(
            stop_refusal("exec = \"/bin/sleep\"\npre_stop = [\"/bin/echo\", \"bye\"]\n"),
            None
        );
    }

    #[test]
    fn runtime_knobs_on_a_container_app_validate() {
        assert_eq!(
            stop_refusal(
                "image = \"web:v1\"\n[runtime]\ncapabilities = [\"IPC_OWNER\"]\n\
                 sysctls = { \"net.core.somaxconn\" = \"1024\" }\n\
                 devices = [{ path = \"/dev/fuse\" }]\n"
            ),
            None
        );
    }

    #[test]
    fn runtime_knobs_on_a_host_app_are_refused() {
        for host in ["exec = \"/bin/sleep\"", "script = \"sleep 1\""] {
            let (field, reason) = stop_refusal(&format!(
                "{host}\n[runtime]\ncapabilities = [\"IPC_OWNER\"]\n"
            ))
            .unwrap();
            assert_eq!(field, "runtime");
            assert!(reason.contains("container"), "{reason}");
        }
        // An empty table asks for nothing, so it's harmless anywhere.
        assert_eq!(stop_refusal("exec = \"/bin/sleep\"\n[runtime]\n"), None);
    }

    #[test]
    fn a_host_wide_sysctl_fails_the_whole_config_at_parse() {
        let error = Config::parse(
            "[app.web]\nimage = \"web:v1\"\n[app.web.runtime]\nsysctls = { \"kernel.panic\" = \"1\" }\n",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("isn't namespaced"), "{error}");
    }

    #[test]
    fn validate_autoscale_min_greater_than_max_rejected() {
        let app: AppSpec = toml::from_str(
            r#"
            image = "web:v1"
            cpu = "100m-500m"
            [autoscale]
            metric = "cpu"
            target = "70%"
            min = 10
            max = 3
        "#,
        )
        .unwrap();
        let config = config_with_app("web", app);
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, ref reason, .. }
                if field == "autoscale" && reason.contains("must not exceed")),
            "min>max autoscale must be rejected at validation: {err:?}"
        );
    }

    #[test]
    fn validate_autoscale_min_zero_rejected() {
        let app: AppSpec = toml::from_str(
            r#"
            image = "web:v1"
            cpu = "100m-500m"
            [autoscale]
            metric = "cpu"
            target = "70%"
            min = 0
            max = 3
        "#,
        )
        .unwrap();
        let err = config_with_app("web", app).validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, ref reason, .. }
                if field == "autoscale" && reason.contains("min must be at least 1")),
            "min = 0 must be rejected at validation: {err:?}"
        );
    }

    fn autoscaled_app(resources: &str, metric: &str) -> AppSpec {
        toml::from_str(&format!(
            r#"
            image = "web:v1"
            {resources}
            [autoscale]
            metric = "{metric}"
            target = "50%"
            min = 1
            max = 5
        "#
        ))
        .unwrap()
    }

    #[test]
    fn validate_autoscale_accepts_cpu_and_memory_with_requests() {
        let cpu = autoscaled_app(r#"cpu = "250m-1000m""#, "cpu");
        config_with_app("web", cpu).validate().unwrap();
        let memory = autoscaled_app(r#"memory = "128Mi-512Mi""#, "memory");
        config_with_app("web", memory).validate().unwrap();
    }

    #[test]
    fn validate_autoscale_rejects_an_unsupported_metric() {
        let app = autoscaled_app(r#"cpu = "250m""#, "requests_per_second");
        let err = config_with_app("web", app).validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, ref reason, .. }
                if field == "autoscale" && reason.contains("not supported")),
            "an unknown metric must fail validation, not silently never scale: {err:?}"
        );
    }

    #[test]
    fn validate_autoscale_accepts_cpu_without_a_request() {
        // Measured against one core; ProcessGrill apps can't declare cpu.
        let app = autoscaled_app("", "cpu");
        config_with_app("web", app).validate().unwrap();
    }

    #[test]
    fn validate_autoscale_rejects_memory_without_a_memory_request() {
        // CPU is requested, but the block scales on memory.
        let app = autoscaled_app(r#"cpu = "250m""#, "memory");
        let err = config_with_app("web", app).validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, ref reason, .. }
                if field == "autoscale" && reason.contains("needs a non-zero memory request")),
            "{err:?}"
        );
    }

    #[test]
    fn validate_node_config_non_absolute_path_rejected() {
        let mut nc = NodeConfig::default();
        nc.storage.data = PathBuf::from("relative/path");
        assert!(matches!(
            nc.validate(),
            Err(ConfigError::NonAbsolutePath { .. })
        ));
    }

    #[test]
    fn audit_log_bound_has_a_floor() {
        let mut nc = NodeConfig::default();
        assert_eq!(
            nc.storage.audit_max_bytes,
            crate::bun::audit::DEFAULT_AUDIT_MAX_BYTES
        );
        nc.storage.audit_max_bytes = 1024;
        let error = nc.validate().unwrap_err().to_string();
        assert!(error.contains("storage.audit_max_bytes"), "{error}");
        nc.storage.audit_max_bytes = crate::bun::audit::MIN_AUDIT_MAX_BYTES;
        assert!(nc.validate().is_ok());
        let parsed = NodeConfig::parse("[storage]\naudit_max_bytes = 1048576\n").unwrap();
        assert_eq!(parsed.storage.audit_max_bytes, 1 << 20);
    }

    #[test]
    fn scheduled_snapshots_must_retain_at_least_one() {
        let mut nc = NodeConfig::default();
        nc.storage.snapshots.interval_secs = 3600;
        nc.storage.snapshots.retain = 0;
        let error = nc.validate().unwrap_err().to_string();
        assert!(error.contains("storage.snapshots.retain"), "{error}");

        // Disabled schedules don't prune, so zero is harmless there.
        nc.storage.snapshots.interval_secs = 0;
        assert!(nc.validate().is_ok());
        nc.storage.snapshots.interval_secs = 3600;
        nc.storage.snapshots.retain = 1;
        assert!(nc.validate().is_ok());
    }

    #[test]
    fn snapshot_uploads_need_a_nonzero_deadline() {
        let mut nc = NodeConfig::default();
        nc.storage.snapshots.upload_url = Some("file:///backups".into());
        nc.storage.snapshots.upload_timeout_secs = 0;
        let error = nc.validate().unwrap_err().to_string();
        assert!(error.contains("upload_timeout_secs"), "{error}");
        nc.storage.snapshots.upload_timeout_secs = 60;
        assert!(nc.validate().is_ok());
    }

    #[test]
    fn service_ports_are_the_ports_the_node_listens_on() {
        let mut nc = NodeConfig::default();
        nc.cluster.gossip_port = 29443;
        nc.images.registry_port = 25050;
        nc.ingress.http_port = 28080;
        nc.ingress.https_port = 0;
        nc.dns.listen = "0.0.0.0:20053".into();
        // Ingress and DNS count only when those listeners run.
        assert_eq!(nc.service_ports(), vec![29443, 9444, 9445, 25050]);
        nc.ingress.enabled = true;
        nc.dns.enabled = true;
        // Port 0 asks the OS for a port and names none.
        assert_eq!(
            nc.service_ports(),
            vec![29443, 9444, 9445, 25050, 28080, 20053]
        );
    }

    #[test]
    fn validate_node_config_invalid_port_range_rejected() {
        let mut nc = NodeConfig::default();
        nc.network.port_range.start = 60000;
        nc.network.port_range.end = 10000;
        assert!(matches!(
            nc.validate(),
            Err(ConfigError::InvalidPortRange { .. })
        ));
    }

    #[test]
    fn custom_event_limit_is_refused_instead_of_ignored() {
        let mut config = NodeConfig::default();
        config.reporting_tree.max_events_per_report = 101;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("fixed 100-event")
        );
        config.reporting_tree.max_events_per_report = 100;
        assert!(config.validate().is_ok());
    }

    fn development_with_leaf_override(seconds: u64) -> NodeConfig {
        let mut config = NodeConfig::default();
        config.testing.safety_class = crate::testkit::safety::ClusterSafetyClass::Development;
        config.security.leaf_lifetime_override_secs = Some(seconds);
        config
    }

    fn assert_leaf_override_refused(config: &NodeConfig, reason_contains: &str) {
        let error = config.validate().unwrap_err();
        assert!(
            matches!(
                &error,
                ConfigError::Validation { field, reason, .. }
                    if field == "security.leaf_lifetime_override_secs"
                        && reason.contains(reason_contains)
            ),
            "{error:?}"
        );
        assert!(
            error
                .to_string()
                .contains("security.leaf_lifetime_override_secs")
        );
    }

    #[test]
    fn bootstrap_peers_accept_addresses_and_networks_and_refuse_the_rest() {
        let config = NodeConfig::parse(
            "[security]\nbootstrap_peers = [\"192.168.1.51\", \"192.168.1.0/24\", \"fd00::/64\"]\n",
        )
        .unwrap();
        config.validate().unwrap();
        for bad in ["0.0.0.0/0", "192.168.1.51/24", "not-an-address"] {
            let mut config = NodeConfig::default();
            config.security.bootstrap_peers = vec![bad.to_string()];
            let err = config.validate().unwrap_err();
            assert!(
                err.to_string().contains("security.bootstrap_peers"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn operator_cidrs_default_to_empty() {
        let config = NodeConfig::parse("").unwrap();
        assert!(config.security.operator_cidrs.is_empty());
        config.validate().unwrap();
    }

    #[test]
    fn operator_cidrs_accept_v4_v6_and_bare_addresses() {
        let config = NodeConfig::parse(
            "[security]\noperator_cidrs = [\"192.168.0.0/24\", \"10.1.2.3/32\", \"2001:db8::/32\", \"10.1.2.4\"]\n",
        )
        .unwrap();
        assert_eq!(config.security.operator_cidrs.len(), 4);
        config.validate().unwrap();
    }

    fn assert_operator_cidr_refused(value: &str, reason_contains: &str) {
        let mut config = NodeConfig::default();
        config.security.operator_cidrs = vec!["10.0.0.0/8".to_string(), value.to_string()];
        let error = config.validate().unwrap_err();
        assert!(
            matches!(
                &error,
                ConfigError::Validation { field, reason, .. }
                    if field == "security.operator_cidrs" && reason.contains(reason_contains)
            ),
            "{value}: {error:?}"
        );
        assert!(error.to_string().contains(value), "{error}");
    }

    #[test]
    fn malformed_operator_cidrs_are_refused_at_load() {
        assert_operator_cidr_refused("not-a-cidr", "expected address");
        assert_operator_cidr_refused("10.0.0.0/33", "out of range");
        assert_operator_cidr_refused("10.0.0.0/8; accept", "invalid prefix length");
        assert_operator_cidr_refused("192.168.0.17/24", "did you mean 192.168.0.0/24");
    }

    #[test]
    fn operator_cidrs_refuse_the_whole_internet() {
        assert_operator_cidr_refused("0.0.0.0/0", "/0 prefix");
        assert_operator_cidr_refused("::/0", "/0 prefix");
    }

    #[test]
    fn leaf_lifetime_override_is_accepted_on_a_development_node() {
        let config = development_with_leaf_override(3600);
        config.validate().unwrap();
        assert_eq!(
            config.security.node_leaf_lifetime(),
            std::time::Duration::from_secs(3600)
        );
        assert_eq!(
            config.security.ingress_leaf_lifetime(),
            std::time::Duration::from_secs(3600)
        );
        development_with_leaf_override(600).validate().unwrap();
        development_with_leaf_override(90 * 24 * 3600)
            .validate()
            .unwrap();
    }

    #[test]
    fn leaf_lifetime_override_below_ten_minutes_is_refused() {
        assert_leaf_override_refused(&development_with_leaf_override(599), "between 600");
        assert_leaf_override_refused(&development_with_leaf_override(0), "between 600");
    }

    #[test]
    fn leaf_lifetime_override_above_the_ingress_default_is_refused() {
        // The knob shortens both leaf classes, so it can't exceed the shorter
        // (90-day ingress) default: that would lengthen ingress leaves.
        assert_leaf_override_refused(
            &development_with_leaf_override(90 * 24 * 3600 + 1),
            "and 7776000 seconds",
        );
        assert_leaf_override_refused(
            &development_with_leaf_override(365 * 24 * 3600),
            "and 7776000 seconds",
        );
    }

    #[test]
    fn leaf_lifetime_override_is_refused_outside_development() {
        use crate::testkit::safety::ClusterSafetyClass;
        for class in [
            ClusterSafetyClass::Unknown,
            ClusterSafetyClass::Staging,
            ClusterSafetyClass::Production,
        ] {
            let mut config = development_with_leaf_override(3600);
            config.testing.safety_class = class;
            assert_leaf_override_refused(&config, "development-only");
        }
        // An absent `[testing]` section is Unknown, never development.
        let parsed = NodeConfig::parse("[security]\nleaf_lifetime_override_secs = 3600\n").unwrap();
        assert_leaf_override_refused(&parsed, "safety_class = \"development\"");
    }

    #[test]
    fn absent_leaf_lifetime_override_keeps_the_compiled_defaults() {
        let config = NodeConfig::parse("").unwrap();
        assert_eq!(config.security.leaf_lifetime_override_secs, None);
        config.validate().unwrap();
        assert_eq!(
            config.security.node_leaf_lifetime(),
            crate::sesame::ca::NODE_LEAF_LIFETIME
        );
        assert_eq!(
            config.security.ingress_leaf_lifetime(),
            crate::sesame::ca::INGRESS_LEAF_LIFETIME
        );
        assert_eq!(
            crate::sesame::ca::NODE_LEAF_LIFETIME,
            std::time::Duration::from_secs(365 * 24 * 3600)
        );
        assert_eq!(
            crate::sesame::ca::INGRESS_LEAF_LIFETIME,
            std::time::Duration::from_secs(90 * 24 * 3600)
        );
    }

    #[test]
    fn validate_valid_node_config_passes() {
        let nc = NodeConfig::default();
        nc.validate().unwrap();
    }

    #[test]
    fn dns_enabled_without_ebpf_rejected() {
        // A DNS-served VIP only routes when the eBPF connect hook is loaded;
        // enabling DNS without eBPF is a silent black hole, so it must fail
        // config validation up front.
        let mut nc = NodeConfig::default();
        nc.dns.enabled = true;
        nc.ebpf.enabled = false;
        let err = nc.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, .. } if field == "dns.enabled"),
            "dns without ebpf must be rejected: {err:?}"
        );
    }

    #[test]
    fn dns_enabled_with_ebpf_passes() {
        let mut nc = NodeConfig::default();
        nc.dns.enabled = true;
        nc.ebpf.enabled = true;
        nc.validate().unwrap();
    }

    #[test]
    fn upgrades_section_defaults() {
        let nc = NodeConfig::default();
        assert_eq!(nc.upgrades.retain_versions, 3);
        assert_eq!(nc.upgrades.max_boot_attempts, 2);
        assert!(nc.upgrades.external_signing_key.is_none());
        assert!(nc.upgrades.release_keys_override.is_none());
        nc.validate().unwrap();
    }

    #[test]
    fn rejects_invalid_external_signing_key() {
        let mut nc = NodeConfig::default();
        nc.upgrades.external_signing_key = Some("not-a-key".to_string());
        assert!(matches!(nc.validate(), Err(ConfigError::Validation { .. })));
    }

    #[test]
    fn release_keys_override_requires_valid_keys() {
        let mut nc = NodeConfig::default();
        nc.upgrades.release_keys_override = Some(vec!["ed25519:c2hvcnQ=".to_string()]); // valid base64, wrong length
        assert!(matches!(nc.validate(), Err(ConfigError::Validation { .. })));
    }

    #[test]
    fn upgrades_retain_versions_zero_rejected() {
        let mut nc = NodeConfig::default();
        nc.upgrades.retain_versions = 0;
        assert!(matches!(nc.validate(), Err(ConfigError::Validation { .. })));
    }

    #[test]
    fn upgrades_max_boot_attempts_zero_rejected() {
        // A zero boot budget reverts every upgrade on its first boot, so no
        // upgrade can ever commit — reject it at config load.
        let mut nc = NodeConfig::default();
        nc.upgrades.max_boot_attempts = 0;
        assert!(matches!(nc.validate(), Err(ConfigError::Validation { .. })));
    }

    #[test]
    fn upgrades_relative_binary_dir_rejected() {
        let mut nc = NodeConfig::default();
        nc.upgrades.binary_dir = Some(PathBuf::from("relative/bin"));
        assert!(matches!(
            nc.validate(),
            Err(ConfigError::NonAbsolutePath { .. })
        ));
    }

    #[test]
    fn managed_volume_artifact_overlaps_are_rejected() {
        for paths in [
            ["/data", "/data/child"],
            ["/data", "/data.img"],
            ["/data", "/data.volume.json"],
            ["/data", "/data.volume.json.tmp"],
            ["/data", "/data.restore-staged"],
            ["/data", "/data.restore-old"],
            ["/data", "/data.restore.json"],
            ["/data", "/data.move-owed.json"],
            ["/data", "/data"],
            ["/", "/data"],
        ] {
            let mut app = minimal_app();
            app.volumes = paths
                .map(|path| crate::config::types::VolumeSpec {
                    path: PathBuf::from(path),
                    source: None,
                    size: Some("16Mi".into()),
                    holds_devices: false,
                })
                .to_vec();
            assert!(
                matches!(
                    config_with_app("db", app).validate(),
                    Err(ConfigError::InvalidVolume { .. })
                ),
                "accepted {paths:?}"
            );
        }
    }

    /// Review of #3357: a declared volume named like a copy a move keeps
    /// aside would never be snapshotted or restored, since the schedule and
    /// a restore leave those out, so it's refused.
    #[test]
    fn a_managed_volume_named_like_a_kept_aside_copy_is_rejected() {
        for path in [
            "/data.move-tombstone-m1-e0",
            "/var/lib/db.move-orphan-m4",
            "/data.move-displaced-m3",
        ] {
            let mut app = minimal_app();
            app.volumes = vec![crate::config::types::VolumeSpec {
                path: PathBuf::from(path),
                source: None,
                size: Some("16Mi".into()),
                holds_devices: false,
            }];
            assert!(
                matches!(
                    config_with_app("db", app).validate(),
                    Err(ConfigError::InvalidVolume { .. })
                ),
                "accepted {path}"
            );
        }
        let mut app = minimal_app();
        app.volumes = vec![crate::config::types::VolumeSpec {
            path: PathBuf::from("/data.move-orphan"),
            source: None,
            size: Some("16Mi".into()),
            holds_devices: false,
        }];
        assert!(config_with_app("db", app).validate().is_ok());
    }

    #[test]
    fn dotted_managed_volume_paths_remain_distinct() {
        let mut app = minimal_app();
        app.volumes = ["/data.a", "/data.b"]
            .map(|path| crate::config::types::VolumeSpec {
                path: PathBuf::from(path),
                source: None,
                size: Some("16Mi".into()),
                holds_devices: false,
            })
            .to_vec();
        config_with_app("db", app).validate().unwrap();
    }

    #[test]
    fn validate_volume_relative_mount_path_rejected() {
        let mut app = minimal_app();
        app.volumes.push(crate::config::types::VolumeSpec {
            path: PathBuf::from("relative/data"),
            source: None,
            size: None,
            holds_devices: false,
        });
        let config = config_with_app("test", app);
        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidVolume { .. })
        ));
    }

    #[test]
    fn validate_volume_relative_source_path_rejected() {
        let mut app = minimal_app();
        app.volumes.push(crate::config::types::VolumeSpec {
            path: PathBuf::from("/data"),
            source: Some(PathBuf::from("relative/host/path")),
            size: None,
            holds_devices: false,
        });
        let config = config_with_app("test", app);
        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidVolume { .. })
        ));
    }

    #[test]
    fn validate_volume_traversal_mount_path_rejected() {
        // An absolute path with `..` passes the absolute check but escapes the
        // volumes directory once joined — reject it.
        let mut app = minimal_app();
        app.volumes.push(crate::config::types::VolumeSpec {
            path: PathBuf::from("/../../../../etc/cron.d"),
            source: None,
            size: None,
            holds_devices: false,
        });
        let config = config_with_app("test", app);
        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidVolume { .. })
        ));
    }

    #[test]
    fn validate_volume_absolute_paths_passes() {
        let mut app = minimal_app();
        app.volumes.push(crate::config::types::VolumeSpec {
            path: PathBuf::from("/data"),
            source: Some(PathBuf::from("/host/data")),
            size: None,
            holds_devices: false,
        });
        let config = config_with_app("test", app);
        config.validate().unwrap();
    }

    /// #3336: `holds_devices = true` lifts `nosuid,nodev` from a host directory
    /// the operator allowlisted. A managed volume holds what the app, an
    /// archive or a moved copy wrote, so it can't ask for that.
    #[test]
    fn only_a_host_path_volume_may_hold_devices() {
        let volume = |source: &str| {
            let app: AppSpec = toml::from_str(&format!(
                "image = \"pg\"\n[[volumes]]\npath = \"/dev-dir\"\n{source}holds_devices = true\n"
            ))
            .unwrap();
            config_with_app("test", app).validate()
        };
        volume("source = \"/srv/devices\"\n").unwrap();
        let refusal = volume("").unwrap_err();
        assert!(
            matches!(refusal, ConfigError::InvalidVolume { .. }),
            "{refusal}"
        );
        assert!(
            refusal.to_string().contains("only a host-path volume"),
            "{refusal}"
        );
    }

    #[test]
    fn a_volume_holds_no_devices_unless_it_says_so_and_says_nothing_when_it_holds_none() {
        let app: AppSpec =
            toml::from_str("image = \"pg\"\n[[volumes]]\npath = \"/data\"\nsource = \"/srv\"\n")
                .unwrap();
        assert!(!app.volumes[0].holds_devices);
        let written = toml::to_string(&app.volumes[0]).unwrap();
        assert!(!written.contains("devices"), "{written}");
    }

    // -----------------------------------------------------------------------
    // Process workload validation
    // -----------------------------------------------------------------------

    #[test]
    fn validate_exec_and_image_mutually_exclusive() {
        let app: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            exec = "/usr/bin/python3"
        "#,
        )
        .unwrap();
        let config = config_with_app("test", app);
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref reason, .. } if reason.contains("mutually exclusive")),
            "expected mutual exclusivity error, got {err:?}"
        );
    }

    #[test]
    fn validate_script_and_image_mutually_exclusive() {
        let app: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            script = "echo hello"
        "#,
        )
        .unwrap();
        let config = config_with_app("test", app);
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref reason, .. } if reason.contains("mutually exclusive")),
            "expected mutual exclusivity error, got {err:?}"
        );
    }

    #[test]
    fn validate_exec_and_script_mutually_exclusive() {
        let app: AppSpec = toml::from_str(
            r#"
            exec = "/usr/bin/python3"
            script = "echo hello"
        "#,
        )
        .unwrap();
        let config = config_with_app("test", app);
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, .. } if field == "exec/script"),
            "expected exec/script error, got {err:?}"
        );
    }

    #[test]
    fn validate_exec_only_passes() {
        let app: AppSpec = toml::from_str(r#"exec = "/usr/bin/python3""#).unwrap();
        let config = config_with_app("test", app);
        config.validate().unwrap();
    }

    #[test]
    fn validate_script_only_passes() {
        let app: AppSpec = toml::from_str(r#"script = "echo hello""#).unwrap();
        let config = config_with_app("test", app);
        config.validate().unwrap();
    }

    #[test]
    fn autoscale_admission_refuses_nonpositive_and_nonfinite_targets() {
        for target in ["0%", "-20%", "NaN", "NaN%", "inf", "inf%", "-inf"] {
            let config = Config::parse(&format!(
                "[app.web]\nimage='busybox'\ncpu='100m'\n[app.web.autoscale]\nmetric='cpu'\ntarget='{target}'\nmin=1\nmax=5\n"
            ))
            .unwrap();
            assert!(config.validate().is_err(), "accepted target {target}");
        }
        for target in ["70%", "0.7", "150%"] {
            let config = Config::parse(&format!(
                "[app.web]\nimage='busybox'\ncpu='100m'\n[app.web.autoscale]\nmetric='cpu'\ntarget='{target}'\nmin=1\nmax=5\n"
            ))
            .unwrap();
            config.validate().unwrap();
        }
    }

    #[test]
    fn a_job_with_a_provider_secret_is_refused_and_an_app_is_not() {
        let raw = "[job.migrate]\nimage = \"busybox\"\n[job.migrate.env]\nDB_PASSWORD = \"PROVIDER[vault:secret/db]\"\n";
        let error = Config::parse(raw).unwrap().validate().unwrap_err();
        assert!(
            matches!(error, ConfigError::Validation { ref field, .. } if field == "env.DB_PASSWORD"),
            "{error}"
        );
        assert!(error.to_string().contains("apps only"), "{error}");

        let raw = "[app.api]\nimage = \"api:v1\"\n[app.api.env]\nDB_PASSWORD = \"PROVIDER[vault:secret/db]\"\n";
        Config::parse(raw).unwrap().validate().unwrap();
    }

    #[test]
    fn invalid_cron_schedule_is_rejected_during_config_validation() {
        for expression in ["61 * * * *", "*/0 * * * *", "not a schedule"] {
            let raw = format!("[job.tick]\nimage=\"busybox\"\nschedule={expression:?}\n");
            let error = Config::parse(&raw)
                .unwrap()
                .validate()
                .expect_err("invalid schedule must fail admission");
            assert!(
                matches!(error, ConfigError::Validation { ref field, .. } if field == "schedule")
            );
        }
    }

    #[test]
    fn validate_job_exec_and_image_mutually_exclusive() {
        let job: crate::config::job::JobSpec = toml::from_str(
            r#"
            image = "test:v1"
            exec = "/usr/bin/python3"
        "#,
        )
        .unwrap();
        let mut config = Config::default();
        config.job.insert("test-job".to_string(), job);
        let err = config.validate().unwrap_err();
        assert!(matches!(
            err,
            ConfigError::Validation { ref reason, .. } if reason.contains("mutually exclusive")
        ));
    }

    #[test]
    fn job_egress_is_validated_like_an_app() {
        let invalid = [
            ("egress", "allow = [\"no-port.example.com\"]", "egress"),
            ("egress", "allow = [\"10.0.0.1/8:443\"]", "egress"),
            ("egress", "allow = [\"2001:db8::1:443\"]", "egress"),
            (
                "firewall",
                "allow_from = [\"Not_A_Label\"]",
                "firewall.allow_from",
            ),
            (
                "firewall",
                "allow_from = [\"a/b/c\"]",
                "firewall.allow_from",
            ),
        ];
        for (table, body, field) in invalid {
            for kind in ["app", "job"] {
                let source =
                    format!("[{kind}.work]\nimage = \"fixture:v1\"\n[{kind}.work.{table}]\n{body}");
                let error = Config::parse(&source).unwrap().validate().unwrap_err();
                assert!(
                    matches!(&error, ConfigError::Validation { field: actual, .. } if actual == field),
                    "{kind} accepted {table} {body:?}: {error}"
                );
            }
        }
        for kind in ["app", "job"] {
            let source = format!(
                "[{kind}.work]\nimage = \"fixture:v1\"\n\
                 [{kind}.work.egress]\nallow = [\"api.example.com:443\", \"10.0.0.0/8:5432\", \"[2001:db8::1]:443\"]\n\
                 [{kind}.work.firewall]\nallow_from = [\"web\", \"frontend/scraper\"]"
            );
            Config::parse(&source).unwrap().validate().unwrap();
        }
    }

    #[test]
    fn validate_job_exec_only_passes() {
        let job: crate::config::job::JobSpec = toml::from_str(
            r#"runtime = "process"
exec = "/usr/bin/python3""#,
        )
        .unwrap();
        let mut config = Config::default();
        config.job.insert("test-job".to_string(), job);
        config.validate().unwrap();
    }

    // -----------------------------------------------------------------------
    // Namespace / permission / build validation (12b.2 T6)
    // -----------------------------------------------------------------------

    #[test]
    fn address_tables_parse_and_validate() {
        let config = Config::parse(
            r#"
            [address.front]
            network = "192.168.1.50/24"
            serves = "ingress"

            [address.front6]
            network = "2001:db8::50/64"
            serves = "ingress"
            "#,
        )
        .unwrap();
        config.validate().unwrap();
        assert_eq!(config.address.len(), 2);
    }

    #[test]
    fn address_tables_refuse_bad_names_duplicates_and_unknown_purposes() {
        let duplicate = Config::parse(
            r#"
            [address.a]
            network = "192.168.1.50/24"
            serves = "ingress"
            [address.b]
            network = "192.168.1.50/24"
            serves = "ingress"
            "#,
        )
        .unwrap();
        let error = duplicate.validate().unwrap_err().to_string();
        assert!(error.contains("already address.a"), "{error}");

        let bad_name =
            Config::parse("[address.Front]\nnetwork = \"192.168.1.50/24\"\nserves = \"ingress\"")
                .unwrap();
        assert!(bad_name.validate().is_err());

        for toml in [
            "[address.front]\nnetwork = \"192.168.1.50/32\"\nserves = \"ingress\"",
            "[address.front]\nnetwork = \"192.168.1.50/24\"\nserves = \"workload\"",
            "[address.front]\nnetwork = \"192.168.1.50/24\"",
            "[address.front]\nnetwork = \"192.168.1.50/24\"\nserves = \"ingress\"\nport = 80",
        ] {
            assert!(Config::parse(toml).is_err(), "{toml}");
        }

        let mut many = String::new();
        for index in 0..=crate::address::MAX_ADDRESSES {
            many.push_str(&format!(
                "[address.a{index}]\nnetwork = \"10.0.0.{}/24\"\nserves = \"ingress\"\n",
                index + 10
            ));
        }
        assert!(Config::parse(&many).unwrap().validate().is_err());
    }

    #[test]
    fn validate_namespace_negative_quota_rejected() {
        let config = Config::parse(
            r#"
            [namespace.team]
            cpu = "-5"
        "#,
        )
        .unwrap();
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, .. } if field == "cpu"),
            "negative cpu budget must be rejected: {err:?}"
        );
    }

    #[test]
    fn validate_namespace_zero_max_apps_rejected() {
        let config = Config::parse(
            r#"
            [namespace.team]
            max_apps = 0
        "#,
        )
        .unwrap();
        assert!(matches!(
            config.validate(),
            Err(ConfigError::Validation { .. })
        ));
    }

    #[test]
    fn validate_namespace_valid_quota_passes() {
        let config = Config::parse(
            r#"
            [namespace.team]
            cpu = "8000m"
            memory = "16Gi"
            gpu = 2
            max_apps = 50
            max_replicas = 200
        "#,
        )
        .unwrap();
        config.validate().unwrap();
    }

    #[test]
    fn validate_permission_unknown_action_rejected() {
        let config = Config::parse(
            r#"
            [permission.p]
            actions = ["deploy", "teleport"]
        "#,
        )
        .unwrap();
        let err = config.validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation { ref field, .. } if field == "actions"),
            "unknown permission action must be rejected: {err:?}"
        );
    }

    #[test]
    fn validate_permission_accepts_the_fault_action() {
        let config = Config::parse(
            r#"
            [permission.chaos]
            actions = ["fault"]
            apps = ["web"]
        "#,
        )
        .unwrap();
        config.validate().unwrap();
    }

    #[test]
    fn validate_permission_unknown_namespace_rejected() {
        let config = Config::parse(
            r#"
            [permission.p]
            actions = ["deploy"]
            namespaces = ["ghost"]
        "#,
        )
        .unwrap();
        assert!(matches!(
            config.validate(),
            Err(ConfigError::Validation { .. })
        ));
    }

    #[test]
    fn validate_permission_namespace_in_same_config_passes() {
        let config = Config::parse(
            r#"
            [namespace.prod]
            cpu = "8000m"

            [permission.p]
            actions = ["deploy", "scale"]
            namespaces = ["prod"]
        "#,
        )
        .unwrap();
        config.validate().unwrap();
    }

    #[test]
    fn validate_permission_namespace_from_desired_state_passes() {
        // `prod` isn't in this file but was created by an earlier apply.
        let config = Config::parse(
            r#"
            [permission.p]
            actions = ["deploy"]
            namespaces = ["prod"]
        "#,
        )
        .unwrap();
        assert!(config.validate().is_err(), "bare validate can't see prod");
        config
            .validate_against(&["prod".to_string()])
            .expect("validate_against sees the committed namespace");
    }

    /// The node that takes an apply checks the config, and so does every
    /// council member when it carries jobs. None of them has the client's
    /// disk (#3439). That members could have disagreed is from reading the
    /// code; nobody has seen it.
    #[test]
    fn a_build_context_is_never_looked_up_on_this_machine() {
        let gone = tempfile::tempdir().unwrap().path().join("gone");
        let toml = format!("[build.web]\ncontext = {gone:?}\ndestination = \"pickle://web:v1\"\n");
        let config = Config::parse(&toml).unwrap();
        config.validate().unwrap();
        config.validate_against(&[]).unwrap();
    }

    #[test]
    fn validate_build_unknown_namespace_rejected() {
        let config = Config::parse(
            r#"
            [build.img]
            context = "."
            destination = "pickle://ghost/img:v1"
            namespace = "ghost"
        "#,
        )
        .unwrap();
        assert!(matches!(
            config.validate(),
            Err(ConfigError::Validation { .. })
        ));
    }

    #[test]
    fn validate_build_bare_destination_in_a_namespace_rejected() {
        let config = Config::parse(
            r#"
            [namespace.prod]

            [build.img]
            context = "."
            destination = "pickle://img:v1"
            namespace = "prod"
        "#,
        )
        .unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("pickle://prod/img:v1"), "{error}");
    }

    #[test]
    fn validate_build_existing_namespace_passes() {
        let config = Config::parse(
            r#"
            [namespace.prod]
            cpu = "8000m"

            [build.img]
            context = "."
            destination = "pickle://prod/img:v1"
            namespace = "prod"
        "#,
        )
        .unwrap();
        config.validate().unwrap();
    }

    #[test]
    fn prerequisites_require_an_app_in_the_same_apply_and_namespace() {
        for body in [
            "[job.migrate]\nimage='migrate'\nrun_before=['app.absent']\n",
            "[app.web]\nimage='web'\nnamespace='production'\n[job.migrate]\nimage='migrate'\nnamespace='other'\nrun_before=['app.web']\n",
            "[app.web]\nimage='web'\n[job.migrate]\nimage='migrate'\nrun_before=['job.web']\n",
        ] {
            let error = Config::parse(body).unwrap().validate().expect_err(body);
            assert!(error.to_string().contains("run_before"), "{error}");
        }
    }

    #[test]
    fn same_namespace_prerequisites_are_valid() {
        Config::parse("[app.web]\nimage='web'\nnamespace='production'\n[job.migrate]\nimage='migrate'\nnamespace='production'\nrun_before=['app.web']\n")
            .unwrap().validate().unwrap();
    }

    /// Validate a one-app config whose `[app.web.ingress]` table is `ingress`.
    fn validate_ingress(ingress: &str) -> Result<(), ConfigError> {
        Config::parse(&format!(
            "[app.web]\nimage = \"web:v1\"\nport = 8080\n[app.web.ingress]\nhost = \"web.example.com\"\n{ingress}"
        ))
        .unwrap()
        .validate()
    }

    fn assert_ingress_refused(ingress: &str, reason_contains: &str) {
        let error = validate_ingress(ingress).expect_err(ingress);
        assert!(
            matches!(error, ConfigError::Validation { ref field, .. } if field == "ingress"),
            "{error:?}"
        );
        assert!(error.to_string().contains(reason_contains), "{error}");
    }

    #[test]
    fn ingress_with_unknown_tls_mode_is_rejected() {
        // An unknown mode would be refused on every node, so apply and lint
        // refuse it first (#700).
        for mode in ["auto", "letsencrypt"] {
            assert_ingress_refused(&format!("tls = \"{mode}\""), "tls");
        }
    }

    /// #1667: an ACME CA issues HTTP-01 certificates for DNS names only.
    #[test]
    fn acme_ingress_needs_a_dns_name() {
        validate_ingress("tls = \"acme\"").unwrap();
        for host in [
            "*.example.com",
            "10.0.0.1",
            "localhost",
            "under_score.example.com",
        ] {
            let error = Config::parse(&format!(
                "[app.web]\nimage = \"web:v1\"\nport = 8080\n[app.web.ingress]\nhost = \"{host}\"\ntls = \"acme\""
            ))
            .unwrap()
            .validate()
            .expect_err(host);
            assert!(error.to_string().contains("DNS name"), "{host}: {error}");
        }
    }

    #[test]
    fn ingress_with_zero_rate_limit_is_rejected() {
        assert_ingress_refused("rate_limit_rps = 0", "rate_limit_rps");
        assert_ingress_refused(
            "rate_limit_rps = 10\nrate_limit_burst = 0",
            "rate_limit_burst",
        );
    }

    #[test]
    fn ingress_rate_limit_without_a_derivable_burst_is_rejected() {
        assert_ingress_refused(&format!("rate_limit_rps = {}", u32::MAX), "burst");
    }

    /// #1215: an idle timeout that is zero, unreadable or longer than an
    /// hour, and a body limit that is zero or unreadable, would be skipped by
    /// every node's routing rebuild, so apply refuses them.
    #[test]
    fn ingress_with_an_unusable_idle_timeout_or_body_limit_is_rejected() {
        for value in ["0s", "soon", "1m30s", "61m", "2h"] {
            assert_ingress_refused(&format!("idle_timeout = \"{value}\""), "idle_timeout");
        }
        for value in ["0", "lots", "-1Mi"] {
            assert_ingress_refused(
                &format!("max_request_body = \"{value}\""),
                "max_request_body",
            );
        }
    }

    #[test]
    fn ingress_with_supported_settings_is_valid() {
        for ingress in [
            "",
            "tls = \"cluster\"",
            "tls = \"explicit\"\nrate_limit_rps = 50",
            "tls = \"none\"\nrate_limit_rps = 5\nrate_limit_burst = 20",
            "idle_timeout = \"10m\"\nmax_request_body = \"512Mi\"",
            "idle_timeout = \"1h\"\nmax_request_body = \"20Gi\"",
            "idle_timeout = \"5s\"\nmax_request_body = \"4096\"",
        ] {
            validate_ingress(ingress).unwrap();
        }
    }

    /// Validate a one-app config whose `[app.web]` table is `app`.
    fn validate_app_toml(app: &str) -> Result<(), ConfigError> {
        Config::parse(&format!("[app.web]\n{app}"))
            .unwrap()
            .validate()
    }

    /// Assert `app` is refused with an error naming `field`.
    fn assert_app_refused(app: &str, field: &str) {
        let error = validate_app_toml(app).expect_err(app);
        assert!(error.to_string().contains(field), "{app}: {error}");
    }

    #[test]
    fn process_app_with_volume_is_refused() {
        // ProcessGrill never mounts anything: the app would run without
        // the volume it declared (#701).
        for kind in ["exec = \"/usr/bin/python3\"", "script = \"echo hi\""] {
            assert_app_refused(
                &format!("{kind}\n[[app.web.volumes]]\npath = \"/data\""),
                "volumes",
            );
        }
    }

    /// #2611: host-port placement moves a replica that can't hold its port
    /// where it is, and returns a managed-volume app to its home without a
    /// port check. Both are safe only because a host app with a port can't
    /// have a managed volume: if this refusal goes, a moved replica would
    /// start on an empty volume, and one returned home could stack on the
    /// port.
    #[test]
    fn a_host_app_with_a_port_cannot_have_a_managed_volume() {
        for kind in [
            "exec = \"/usr/bin/redis-server\"",
            "script = \"redis-server\"",
        ] {
            assert_app_refused(
                &format!("{kind}\nport = 6379\n[[app.web.volumes]]\npath = \"/data\""),
                "volumes",
            );
        }
    }

    #[test]
    fn process_app_with_config_file_is_refused() {
        for kind in ["exec = \"/usr/bin/python3\"", "script = \"echo hi\""] {
            assert_app_refused(
                &format!(
                    "{kind}\n[[app.web.config_file]]\npath = \"/etc/x.conf\"\ncontent = \"x\""
                ),
                "config_file",
            );
        }
    }

    #[test]
    fn process_app_with_run_as_user_is_refused() {
        assert_app_refused(
            "exec = \"/usr/bin/python3\"\nrun_as_user = 1000",
            "run_as_user",
        );
        assert_app_refused("script = \"echo hi\"\nrun_as_group = 1000", "run_as_group");
    }

    #[test]
    fn image_app_keeps_volumes_config_files_and_user() {
        validate_app_toml(
            "image = \"web:v1\"\nrun_as_user = 1000\n\
             [[app.web.volumes]]\npath = \"/data\"\n\
             [[app.web.config_file]]\npath = \"/etc/x.conf\"\ncontent = \"x\"",
        )
        .unwrap();
    }

    #[test]
    fn health_port_without_app_port_is_valid() {
        // `health.port` is enough on its own: the probe has a port (#701).
        validate_app_toml("image = \"web:v1\"\n[app.web.health]\npath = \"/healthz\"\nport = 8081")
            .unwrap();
    }

    #[test]
    fn health_without_any_port_is_refused() {
        assert_app_refused(
            "image = \"web:v1\"\n[app.web.health]\npath = \"/healthz\"",
            "health",
        );
    }

    #[test]
    fn replicas_above_the_limit_are_refused() {
        // A count in the billions would make the leader plan billions of
        // replicas in memory (#2368).
        assert_app_refused("image = \"web:v1\"\nreplicas = 4294967295", "replicas");
        assert_app_refused(
            &format!(
                "image = \"web:v1\"\nreplicas = {}",
                crate::config::types::MAX_REPLICAS + 1
            ),
            "replicas",
        );
        validate_app_toml(&format!(
            "image = \"web:v1\"\nreplicas = {}",
            crate::config::types::MAX_REPLICAS
        ))
        .unwrap();
    }

    #[test]
    fn an_autoscale_max_above_the_replica_limit_is_refused() {
        assert_app_refused(
            "image = \"web:v1\"\ncpu = \"100m\"\n[app.web.autoscale]\nmetric = \"cpu\"\n\
             target = \"70%\"\nmin = 1\nmax = 4294967295",
            "autoscale",
        );
    }

    #[test]
    fn zero_health_timeout_is_refused() {
        let health = "image = \"web:v1\"\nport = 8080\n[app.web.health]\npath = \"/healthz\"";
        for field in [
            "timeout",
            "interval",
            "threshold_unhealthy",
            "threshold_healthy",
        ] {
            assert_app_refused(&format!("{health}\n{field} = 0"), field);
        }
    }

    #[test]
    fn health_path_must_be_absolute_without_whitespace() {
        // A path that starts with `@` turns the probe URL's host into one
        // the app's author chose (#2401).
        for path in [
            "@169.254.169.254/latest/",
            "healthz",
            "/health z",
            "/a\nb",
            "//169.254.169.254/latest/",
            "/a\u{7f}b",
        ] {
            let quoted = toml::Value::String(path.to_string()).to_string();
            assert_app_refused(
                &format!("image = \"web:v1\"\nport = 8080\n[app.web.health]\npath = {quoted}"),
                "health.path",
            );
        }
        for path in ["/", "/healthz", "/healthz?full=1", "/a@b"] {
            validate_app_toml(&format!(
                "image = \"web:v1\"\nport = 8080\n[app.web.health]\npath = {path:?}"
            ))
            .unwrap();
        }
    }

    #[test]
    fn health_timeout_longer_than_interval_is_refused() {
        let health = "image = \"web:v1\"\nport = 8080\n[app.web.health]\npath = \"/healthz\"";
        assert_app_refused(&format!("{health}\ninterval = 5\ntimeout = 6"), "timeout");
        // The default interval is 10 s, so an 11 s timeout alone is refused too.
        assert_app_refused(&format!("{health}\ntimeout = 11"), "timeout");
        // Seconds are whole, so a 1 s interval must allow a 1 s timeout.
        validate_app_toml(&format!("{health}\ninterval = 1\ntimeout = 1")).unwrap();
    }

    #[test]
    fn health_delays_longer_than_a_day_are_refused() {
        let health = "image = \"web:v1\"\nport = 8080\n[app.web.health]\npath = \"/healthz\"";
        for field in ["interval", "initial_delay"] {
            assert_app_refused(&format!("{health}\n{field} = 9223372036854775807"), field);
            assert_app_refused(&format!("{health}\n{field} = 86401"), field);
            validate_app_toml(&format!("{health}\n{field} = 86400"))
                .unwrap_or_else(|error| panic!("{field} = 86400: {error}"));
        }
    }

    #[test]
    fn health_interval_alone_is_accepted_at_any_length() {
        // The default timeout is 5 s or the interval, whichever is shorter,
        // so an interval shorter than 5 s needs no timeout of its own. The
        // gym's health-restart scenario set only `interval = 2` and was
        // refused over a timeout it never wrote.
        let health = "image = \"web:v1\"\nport = 8080\n[app.web.health]\npath = \"/healthz\"";
        for interval in [1, 2, 5, 10] {
            validate_app_toml(&format!("{health}\ninterval = {interval}"))
                .unwrap_or_else(|error| panic!("interval {interval}: {error}"));
        }
        // A timeout the user wrote still may not outlast the interval.
        assert_app_refused(&format!("{health}\ninterval = 2\ntimeout = 3"), "timeout");
    }

    /// The error names the field, so a user can see which key to change.
    fn assert_health_refused(body: &str, field: &str, reason_part: &str) {
        let error = validate_app_toml(&format!(
            "image = \"web:v1\"\nport = 8080\n[app.web.health]\n{body}"
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains(field), "{body}: {error}");
        assert!(error.contains(reason_part), "{body}: {error}");
    }

    #[test]
    fn a_tcp_health_check_needs_no_path() {
        validate_app_toml("image = \"redis:7\"\nport = 6379\n[app.web.health]\nprotocol = \"tcp\"")
            .unwrap();
    }

    #[test]
    fn a_tcp_health_check_still_needs_a_port() {
        assert_app_refused(
            "image = \"redis:7\"\n[app.web.health]\nprotocol = \"tcp\"",
            "health",
        );
    }

    #[test]
    fn an_http_health_check_without_a_path_is_refused() {
        assert_health_refused("interval = 5", "health.path", "needs a path");
        assert_health_refused("protocol = \"https\"", "health.path", "https health check");
    }

    #[test]
    fn a_path_on_a_tcp_or_exec_check_is_refused() {
        assert_health_refused(
            "protocol = \"tcp\"\npath = \"/healthz\"",
            "health.path",
            "tcp health check has no path",
        );
        assert_health_refused(
            "protocol = \"exec\"\ncommand = [\"true\"]\npath = \"/\"",
            "health.path",
            "exec health check has no path",
        );
    }

    #[test]
    fn a_command_on_an_http_or_tcp_check_is_refused() {
        assert_health_refused(
            "path = \"/\"\ncommand = [\"true\"]",
            "health.command",
            "command is for exec",
        );
        assert_health_refused(
            "protocol = \"tcp\"\ncommand = [\"true\"]",
            "health.command",
            "command is for exec",
        );
    }

    #[test]
    fn an_exec_check_without_a_command_is_refused() {
        assert_health_refused("protocol = \"exec\"", "health.command", "needs a command");
        assert_health_refused(
            "protocol = \"exec\"\ncommand = []",
            "health.command",
            "needs a program",
        );
        assert_health_refused(
            "protocol = \"exec\"\ncommand = [\" \"]",
            "health.command",
            "needs a program",
        );
    }

    /// Review of #2958: an exec probe holds one of the node's four slots for
    /// its whole timeout, so a day-long one could starve every other app's
    /// probes. Its timeout is capped at a minute.
    #[test]
    fn an_exec_check_with_a_timeout_over_a_minute_is_refused() {
        assert_health_refused(
            "protocol = \"exec\"\ncommand = [\"true\"]\ninterval = 600\ntimeout = 61",
            "health.timeout",
            "at most 60s",
        );
        validate_app_toml(
            "image = \"worker:1\"\n[app.web.health]\nprotocol = \"exec\"\ncommand = [\"true\"]\n\
             interval = 600\ntimeout = 60",
        )
        .unwrap();
    }

    /// Review of #2958: a `health_timeout` shorter than the deploy's gate
    /// needs to see `threshold_healthy` passes rolls every deploy back. The
    /// gate's first probe is at `initial_delay`, and the next ones come every
    /// interval for exec, every half second otherwise.
    #[test]
    fn a_health_timeout_shorter_than_the_check_can_pass_is_refused() {
        let exec = |timeout: &str| {
            validate_app_toml(&format!(
                "image = \"db:1\"\n[app.web.health]\nprotocol = \"exec\"\ncommand = [\"true\"]\n\
                 interval = 10\nthreshold_healthy = 3\ninitial_delay = 5\n[app.web.deploy]\n\
                 health_timeout = \"{timeout}\""
            ))
        };
        let error = exec("20s").unwrap_err().to_string();
        assert!(error.contains("health_timeout"), "{error}");
        assert!(error.contains("25s"), "{error}");
        exec("25s").unwrap();
        // An HTTP gate probes every half second: 5 s holds one pass.
        validate_app_toml(
            "image = \"web:1\"\nport = 8080\n[app.web.health]\npath = \"/\"\n\
             [app.web.deploy]\nhealth_timeout = \"5s\"",
        )
        .unwrap();
    }

    /// #3375: a deploy gives up after at least one failed probe.
    #[test]
    fn max_failed_probes_of_zero_is_refused() {
        let web = |deploy: &str| {
            validate_app_toml(&format!(
                "image = \"web:1\"\nport = 8080\n[app.web.deploy]\n{deploy}"
            ))
        };
        web("max_failed_probes = 5").unwrap();
        let zero = web("max_failed_probes = 0").unwrap_err().to_string();
        assert!(zero.contains("at least 1"), "{zero}");
        // `[deploy]` in defaults.toml reaches apps with nothing to probe too.
        validate_app_toml("image = \"worker:1\"\n[app.web.deploy]\nmax_failed_probes = 5").unwrap();
    }

    #[test]
    fn an_exec_check_with_a_command_is_accepted() {
        validate_app_toml(
            "image = \"postgres:17\"\nport = 5432\n[app.web.health]\nprotocol = \"exec\"\n\
             command = [\"pg_isready\", \"-q\"]",
        )
        .unwrap();
        // Exec probes nothing over the network, so it needs no port.
        validate_app_toml(
            "image = \"worker:1\"\n[app.web.health]\nprotocol = \"exec\"\ncommand = [\"true\"]",
        )
        .unwrap();
    }

    /// An exec probe is a process, so it can't run more often than every
    /// five seconds (#634, decision 7).
    #[test]
    fn an_exec_check_faster_than_every_five_seconds_is_refused() {
        assert_health_refused(
            "protocol = \"exec\"\ncommand = [\"true\"]\ninterval = 4\ntimeout = 2",
            "health.interval",
            "at least 5s",
        );
        validate_app_toml(
            "image = \"worker:1\"\n[app.web.health]\nprotocol = \"exec\"\ncommand = [\"true\"]\n\
             interval = 5",
        )
        .unwrap();
    }

    #[test]
    fn zero_startup_timeout_or_restart_after_is_refused() {
        for field in ["startup_timeout", "restart_after"] {
            assert_health_refused(
                &format!("path = \"/\"\n{field} = 0"),
                &format!("health.{field}"),
                "at least 1",
            );
        }
    }

    #[test]
    fn startup_timeout_and_restart_after_longer_than_a_day_are_refused() {
        for field in ["startup_timeout", "restart_after"] {
            assert_health_refused(
                &format!("path = \"/\"\n{field} = 86401"),
                &format!("health.{field}"),
                "one day",
            );
            validate_app_toml(&format!(
                "image = \"web:v1\"\nport = 8080\n[app.web.health]\npath = \"/\"\n{field} = 86400"
            ))
            .unwrap_or_else(|error| panic!("{field} = 86400: {error}"));
        }
    }

    #[test]
    fn a_startup_timeout_shorter_than_the_initial_delay_is_refused() {
        assert_health_refused(
            "path = \"/\"\ninitial_delay = 60\nstartup_timeout = 30",
            "health.startup_timeout",
            "must cover initial_delay",
        );
        // It has to hold the first probe's timeout too.
        assert_health_refused(
            "path = \"/\"\ninitial_delay = 60\ntimeout = 5\nstartup_timeout = 64",
            "health.startup_timeout",
            "must cover initial_delay",
        );
        validate_app_toml(
            "image = \"web:v1\"\nport = 8080\n[app.web.health]\npath = \"/\"\n\
             initial_delay = 60\ntimeout = 5\nstartup_timeout = 65",
        )
        .unwrap();
    }

    #[test]
    fn a_long_initial_delay_alone_stretches_the_default_window() {
        validate_app_toml(
            "image = \"web:v1\"\nport = 8080\n[app.web.health]\npath = \"/\"\ninitial_delay = 600",
        )
        .unwrap();
    }

    #[test]
    fn restart_after_shorter_than_an_interval_is_refused() {
        assert_health_refused(
            "path = \"/\"\ninterval = 30\nrestart_after = 20",
            "health.restart_after",
            "at least one interval",
        );
        // A long interval alone stretches the default.
        validate_app_toml(
            "image = \"web:v1\"\nport = 8080\n[app.web.health]\npath = \"/\"\ninterval = 120",
        )
        .unwrap();
    }

    #[test]
    fn restart_after_with_restart_false_is_refused() {
        assert_health_refused(
            "path = \"/\"\nrestart = false\nrestart_after = 60",
            "health.restart_after",
            "no effect with restart = false",
        );
        validate_app_toml(
            "image = \"web:v1\"\nport = 8080\n[app.web.health]\npath = \"/\"\nrestart = false",
        )
        .unwrap();
    }

    #[test]
    fn gpu_request_is_refused() {
        // D41: no device passthrough or cluster accounting yet (#359).
        let error = validate_app_toml("image = \"trainer:v1\"\ngpu = 1").unwrap_err();
        assert!(
            error.to_string().contains("aren't supported yet"),
            "{error}"
        );
        validate_app_toml("image = \"trainer:v1\"\ngpu = 0").unwrap();
    }

    #[test]
    fn allow_franchise_is_refused() {
        assert_app_refused(
            "image = \"web:v1\"\n[app.web.egress]\nallow_franchise = [\"redis.prod-west\"]",
            "allow_franchise",
        );
    }

    // #2296: the spec read writes `[redacted]` in place of a secret. Applied
    // back, the cluster would take it as the literal value, so apply refuses
    // any env value, inline config file or command word that is exactly it.

    fn placeholder_refusal(toml: &str) -> String {
        let config = Config::parse(toml).unwrap();
        config
            .refuse_redaction_placeholders()
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn apply_refuses_an_env_value_that_is_the_redaction_placeholder() {
        let error = placeholder_refusal(
            "[app.web]\nimage = \"web:v1\"\n[app.web.env]\nDB_PASSWORD = \"[redacted]\"\n",
        );
        assert_eq!(
            error,
            "app web: env DB_PASSWORD is the redaction placeholder \"[redacted]\"; \
             supply the real value"
        );
    }

    #[test]
    fn apply_refuses_a_config_file_that_is_the_redaction_placeholder() {
        let error = placeholder_refusal(
            "[app.web]\nimage = \"web:v1\"\n[[app.web.config_file]]\n\
             path = \"/etc/web.conf\"\ncontent = \"[redacted]\"\n",
        );
        assert!(error.contains("config_file /etc/web.conf"), "{error}");
        assert!(error.contains("redaction placeholder"), "{error}");
    }

    #[test]
    fn apply_refuses_a_command_word_that_is_the_redaction_placeholder() {
        let error = placeholder_refusal(
            "[app.web]\nimage = \"web:v1\"\ncommand = [\"web\", \"--password\", \"[redacted]\"]\n",
        );
        assert!(error.contains("app web: command word 2"), "{error}");
    }

    #[test]
    fn apply_refuses_placeholders_in_args_pre_stop_and_script() {
        let args = placeholder_refusal(
            "[app.web]\nimage = \"web:v1\"\nargs = [\"--token\", \"[redacted]\"]\n",
        );
        assert!(args.contains("args word 1"), "{args}");
        let pre_stop = placeholder_refusal(
            "[app.web]\nimage = \"web:v1\"\npre_stop = [\"/bin/drain\", \"[redacted]\"]\n",
        );
        assert!(pre_stop.contains("pre_stop word 1"), "{pre_stop}");
        let script =
            placeholder_refusal("[app.web]\nscript = \"serve --key [redacted] --port 80\"\n");
        assert!(script.contains("script word 2"), "{script}");
    }

    #[test]
    fn apply_refuses_placeholders_in_init_containers_and_sidecars() {
        let init_env = placeholder_refusal(
            "[app.web]\nimage = \"web:v1\"\n[[app.web.init]]\nimage = \"migrate:v1\"\n\
             command = [\"migrate\"]\n[app.web.init.env]\nPGPASSWORD = \"[redacted]\"\n",
        );
        assert!(
            init_env.contains("init container 0 env PGPASSWORD"),
            "{init_env}"
        );
        let init_command = placeholder_refusal(
            "[app.web]\nimage = \"web:v1\"\n[[app.web.init]]\nimage = \"migrate:v1\"\n\
             command = [\"migrate\", \"[redacted]\"]\n",
        );
        assert!(
            init_command.contains("init container 0 command word 1"),
            "{init_command}"
        );
        let sidecar = placeholder_refusal(
            "[app.web]\nimage = \"web:v1\"\n[[app.web.sidecar]]\nname = \"proxy\"\n\
             image = \"proxy:v1\"\nargs = [\"[redacted]\"]\n",
        );
        assert!(sidecar.contains("sidecar proxy args word 0"), "{sidecar}");
        // #1315: a round-tripped sidecar pre-stop command too.
        let pre_stop = placeholder_refusal(
            "[app.web]\nimage = \"web:v1\"\n[[app.web.sidecar]]\nname = \"logs\"\n\
             pre_stop = [\"/bin/ship\", \"[redacted]\"]\n",
        );
        assert!(
            pre_stop.contains("sidecar logs pre_stop word 1"),
            "{pre_stop}"
        );
    }

    #[test]
    fn apply_accepts_a_value_that_only_contains_the_placeholder_text() {
        let config = Config::parse(
            "[app.web]\nimage = \"web:v1\"\ncommand = [\"x[redacted]y\"]\n\
             [app.web.env]\nNOTE = \"x[redacted]y\"\n\
             [[app.web.config_file]]\npath = \"/etc/web.conf\"\ncontent = \"[redacted]\\n\"\n",
        )
        .unwrap();
        config.refuse_redaction_placeholders().unwrap();
    }

    #[test]
    fn apply_accepts_an_ordinary_spec() {
        let config = Config::parse(
            "[app.web]\nimage = \"web:v1\"\ncommand = [\"web\", \"--password\", \"hunter2\"]\n\
             [app.web.env]\nDB_PASSWORD = \"hunter2\"\n",
        )
        .unwrap();
        config.validate().unwrap();
        config.refuse_redaction_placeholders().unwrap();
    }

    /// #632: a rehearsal copy's `restore_from` names one archive for each
    /// managed volume, and only those.
    #[test]
    fn restore_from_needs_one_archive_per_managed_volume() {
        let base = "[app.db]\nimage = \"pg\"\n[[app.db.volumes]]\npath = \"/data\"\n\
                    [app.db.restore_from]\nfrom = \"file:///store\"\nnamespace = \"default\"\n\
                    app = \"db\"\n";
        let archive = |volume: &str| {
            format!("[[app.db.restore_from.archives]]\nvolume = \"{volume}\"\nmanifest = \"m\"\n")
        };
        let ok = Config::parse(&format!("{base}{}", archive("/data"))).unwrap();
        ok.validate().unwrap();
        for bad in [
            format!("{base}archives = []\n"),
            format!("{base}{}", archive("/logs")),
            format!("{base}{}{}", archive("/data"), archive("/data")),
        ] {
            let error = Config::parse(&bad).unwrap().validate().unwrap_err();
            assert!(error.to_string().contains("restore_from"), "{error}");
        }
    }
}
