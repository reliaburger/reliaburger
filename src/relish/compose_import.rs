//! Compose file → Reliaburger TOML importer (#2110).
//!
//! Reads a `compose.yaml` and turns each service into an `[app.*]`, or a
//! `[job.*]` when another service waits for it to complete. The report is
//! the Kubernetes importer's: what converted, what was approximated and
//! what was dropped.
//!
//! The file is read as an untyped `yaml_serde::Value`, not into structs,
//! and every key of every service goes through one `match`. A key the match
//! doesn't know falls to its last arm and is reported by name, so a Compose
//! key we've never heard of can't vanish the way a field serde skips would.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use yaml_serde::{Mapping, Value};

use crate::config::app::{AppSpec, HealthProtocol, HealthSpec};
use crate::config::types::{EnvValue, Replicas, VolumeSpec};
use crate::config::{Config, JobSpec};

use super::RelishError;
use super::k8s_import::{ImportResult, MigrationReport, MigrationWarning, empty_app_spec};

/// Compose's own health-check interval when a file gives none.
const COMPOSE_DEFAULT_INTERVAL_SECS: u64 = 30;
/// Failures in a row before Compose calls a container unhealthy, when the
/// health check doesn't say.
const COMPOSE_DEFAULT_RETRIES: u32 = 3;

/// The report's name for the file's top level.
const TOP_LEVEL: &str = "compose";

/// Whether `content` reads as a Compose file: a top-level `services:` key
/// and no top-level `apiVersion:`, which would make it Kubernetes.
pub fn looks_like_compose(content: &str) -> bool {
    let top_level = |key: &str| content.lines().any(|line| line.starts_with(key));
    top_level("services:") && !top_level("apiVersion:")
}

/// Import a Compose file. Relative paths in it (bind mounts, `env_file`)
/// resolve against the file's own directory, as they do for Compose.
pub fn import_compose_file(path: &Path) -> Result<ImportResult, RelishError> {
    let content = super::manifest::read_file(path)?;
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let base_dir = std::path::absolute(directory)?;
    import_compose(&content, &base_dir)
}

/// Import Compose YAML whose relative paths resolve against `base_dir`.
pub fn import_compose(yaml: &str, base_dir: &Path) -> Result<ImportResult, RelishError> {
    let mut document: Value = yaml_serde::from_str(yaml)
        .map_err(|e| RelishError::FormatFailed(format!("Compose YAML parse error: {e}")))?;
    // `<<: *common` is how Compose files share settings between services.
    document
        .apply_merge()
        .map_err(|e| RelishError::FormatFailed(format!("Compose YAML merge error: {e}")))?;
    let Value::Mapping(mut top) = document else {
        return Err(RelishError::FormatFailed(
            "a Compose file is a mapping with a `services` key".to_string(),
        ));
    };
    if !matches!(top.get("services"), Some(Value::Mapping(_))) {
        return Err(RelishError::FormatFailed(
            "the Compose file has no `services` mapping".to_string(),
        ));
    }

    let mut importer = Importer {
        base_dir,
        report: MigrationReport::default(),
        config: Config::default(),
        volume_users: BTreeMap::new(),
    };
    // Interpolation first: it reports `${VAR}` and rewrites `$$` in place,
    // so everything after it reads the unescaped text.
    importer.report_interpolation(&mut top);
    importer.import_top_level(&top);
    if let Some(Value::Mapping(services)) = top.get("services") {
        importer.import_services(services);
    }
    importer.report_shared_volumes();
    Ok(ImportResult {
        config: importer.config,
        report: importer.report,
    })
}

/// One service, as the importer sees it.
struct Service<'a> {
    /// The service's name in the Compose file.
    name: String,
    /// Its TOML key: the name as a DNS label.
    key: String,
    /// Its report label, `service/NAME`.
    resource: String,
    body: &'a Mapping,
}

struct Importer<'a> {
    base_dir: &'a Path,
    report: MigrationReport,
    config: Config,
    /// Named volume → the services that mount it, to warn about sharing.
    volume_users: BTreeMap<String, Vec<String>>,
}

/// What the `ports` and `expose` keys said, collected until the service's
/// keys are all read.
#[derive(Default)]
struct PortKeys<'v> {
    ports: Option<&'v Value>,
    expose: Option<&'v Value>,
}

/// One `ports` entry.
struct PortEntry {
    /// The entry as written, for the report.
    written: String,
    container: u16,
    /// The host port it published, if any.
    published: Option<String>,
    udp: bool,
}

/// A health check's URL, once found in a `curl` or `wget` test.
struct ProbeUrl {
    https: bool,
    port: u16,
    path: String,
}

impl Importer<'_> {
    fn warn(&mut self, resource: &str, message: impl Into<String>) {
        self.report.warnings.push(MigrationWarning {
            resource: resource.to_string(),
            message: message.into(),
        });
    }

    fn drop_key(&mut self, resource: &str, key: &str, reason: impl AsRef<str>) {
        self.report
            .dropped
            .push(format!("{resource} {key}: {}", reason.as_ref()));
    }

    // -----------------------------------------------------------------------
    // Interpolation
    // -----------------------------------------------------------------------

    /// Report every string that uses `${VAR}` or `$VAR`, and turn `$$` into
    /// `$`, as Compose does. The importer doesn't interpolate: it can't see
    /// the shell and `.env` that `docker compose up` would.
    fn report_interpolation(&mut self, top: &mut Mapping) {
        for (key, value) in top.iter_mut() {
            let Some(key) = key.as_str() else { continue };
            if key.starts_with("x-") {
                continue;
            }
            if key == "services" {
                let Value::Mapping(services) = value else {
                    continue;
                };
                for (name, body) in services.iter_mut() {
                    let resource = format!("service/{}", name.as_str().unwrap_or("?"));
                    let Value::Mapping(body) = body else { continue };
                    for (field, value) in body.iter_mut() {
                        let Some(field) = field.as_str() else {
                            continue;
                        };
                        if !field.starts_with("x-") {
                            self.interpolate_value(&resource, field.to_string(), value);
                        }
                    }
                }
            } else {
                self.interpolate_value(TOP_LEVEL, key.to_string(), value);
            }
        }
    }

    fn interpolate_value(&mut self, resource: &str, path: String, value: &mut Value) {
        match value {
            Value::String(text) => {
                let (unescaped, expressions) = interpolations(text);
                if !expressions.is_empty() {
                    self.warn(
                        resource,
                        format!(
                            "{path} uses {}: Compose fills that in from the shell or .env, \
                             but the TOML keeps it as written, so replace it with the value",
                            expressions.join(", ")
                        ),
                    );
                }
                *text = unescaped;
            }
            Value::Sequence(items) => {
                for (index, item) in items.iter_mut().enumerate() {
                    self.interpolate_value(resource, format!("{path}[{index}]"), item);
                }
            }
            Value::Mapping(map) => {
                for (key, item) in map.iter_mut() {
                    let key = key.as_str().unwrap_or("?").to_string();
                    self.interpolate_value(resource, format!("{path}.{key}"), item);
                }
            }
            _ => {}
        }
    }

    // -----------------------------------------------------------------------
    // Top level
    // -----------------------------------------------------------------------

    fn import_top_level(&mut self, top: &Mapping) {
        for (key, value) in top {
            let Some(key) = key.as_str() else {
                self.drop_key(TOP_LEVEL, "(a non-string key)", "Compose keys are strings");
                continue;
            };
            match key {
                // Compose ignores `version`, and `x-*` keys only hold anchors.
                "services" | "version" => {}
                _ if key.starts_with("x-") => {}
                "name" => self.drop_key(
                    TOP_LEVEL,
                    "name",
                    "the apps go into the default namespace; set `namespace` on each to keep \
                     this project apart",
                ),
                "volumes" => self.import_volume_declarations(value),
                "networks" => self.import_network_declarations(value),
                "secrets" | "configs" => self.drop_key(
                    TOP_LEVEL,
                    key,
                    "use encrypted env values (relish secret encrypt) or \
                     [[app.NAME.config_file]] instead",
                ),
                "include" => {
                    self.drop_key(TOP_LEVEL, "include", "import each included file on its own")
                }
                other => self.drop_key(TOP_LEVEL, other, "Reliaburger has no equivalent"),
            }
        }
    }

    fn import_volume_declarations(&mut self, value: &Value) {
        let Value::Mapping(volumes) = value else {
            return;
        };
        for (name, declaration) in volumes {
            let name = name.as_str().unwrap_or("?");
            let Value::Mapping(declaration) = declaration else {
                continue;
            };
            let resource = format!("volume/{name}");
            for (key, value) in declaration {
                let key = key.as_str().unwrap_or("?");
                if key == "driver" && value.as_str() == Some("local") {
                    continue;
                }
                self.warn(
                    &resource,
                    format!(
                        "{key} is not imported: a Reliaburger volume is a directory the node \
                         manages, so each app that mounts it starts with an empty one"
                    ),
                );
            }
        }
    }

    fn import_network_declarations(&mut self, value: &Value) {
        let Value::Mapping(networks) = value else {
            return;
        };
        for (name, _) in networks {
            let name = name.as_str().unwrap_or("?");
            self.drop_key(
                TOP_LEVEL,
                &format!("networks.{name}"),
                "every app in a namespace reaches every other; separate apps with namespaces \
                 and `allow_from`",
            );
        }
    }

    // -----------------------------------------------------------------------
    // Services
    // -----------------------------------------------------------------------

    fn import_services(&mut self, services: &Mapping) {
        let mut accepted: Vec<Service> = Vec::new();
        for (name, body) in services {
            let name = name.as_str().unwrap_or("?").to_string();
            let resource = format!("service/{name}");
            let Value::Mapping(body) = body else {
                self.report
                    .dropped
                    .push(format!("{resource}: a service is a mapping"));
                continue;
            };
            let key = dns_label(&name);
            if !crate::config::validate::valid_workload_label(&key) {
                self.report.dropped.push(format!(
                    "{resource}: {name:?} can't be made into an app name (a lowercase DNS label)"
                ));
                continue;
            }
            if accepted.iter().any(|service| service.key == key) {
                self.report.dropped.push(format!(
                    "{resource}: another service also becomes [app.{key}]; rename one"
                ));
                continue;
            }
            if body.get("image").is_none() {
                let reason = if body.get("build").is_some() {
                    "it has `build` and no `image`: build it with relish build, push it and \
                     set `image`"
                } else {
                    "it has no `image`"
                };
                self.report.dropped.push(format!("{resource}: {reason}"));
                continue;
            }
            if key != name {
                self.warn(
                    &resource,
                    format!(
                        "renamed to {key}: app and job names are DNS labels, so other services \
                         must call it {key}"
                    ),
                );
            }
            accepted.push(Service {
                name,
                key,
                resource,
                body,
            });
        }

        // A service another one waits on with `service_completed_successfully`
        // is a one-shot: it becomes a job that runs before its dependents.
        let known: BTreeMap<&str, &str> = accepted
            .iter()
            .map(|service| (service.name.as_str(), service.key.as_str()))
            .collect();
        let mut jobs: BTreeSet<String> = BTreeSet::new();
        for service in &accepted {
            for (dependency, condition) in dependencies(service.body) {
                if condition == "service_completed_successfully"
                    && let Some(key) = known.get(dependency.as_str())
                {
                    jobs.insert((*key).to_string());
                }
            }
        }
        let mut run_before: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for service in &accepted {
            if jobs.contains(&service.key) {
                continue;
            }
            for (dependency, condition) in dependencies(service.body) {
                if condition == "service_completed_successfully"
                    && let Some(key) = known.get(dependency.as_str())
                {
                    run_before
                        .entry((*key).to_string())
                        .or_default()
                        .push(format!("app.{}", service.key));
                }
            }
        }

        for service in &accepted {
            let is_job = jobs.contains(&service.key);
            let app = self.convert_service(service, &known, &jobs, is_job);
            if is_job {
                let before = run_before.remove(&service.key).unwrap_or_default();
                let job = self.app_to_job(service, app, before.clone());
                let line = if before.is_empty() {
                    format!("{} → [job.{}]", service.resource, service.key)
                } else {
                    format!(
                        "{} → [job.{}], run before {}",
                        service.resource,
                        service.key,
                        before.join(", ")
                    )
                };
                self.report.converted.push(line);
                self.config.job.insert(service.key.clone(), job);
            } else {
                self.report
                    .converted
                    .push(format!("{} → [app.{}]", service.resource, service.key));
                self.config.app.insert(service.key.clone(), app);
            }
        }
    }

    /// Read every key of one service into an app. Keys with nowhere to go
    /// are reported by name.
    fn convert_service(
        &mut self,
        service: &Service,
        known: &BTreeMap<&str, &str>,
        jobs: &BTreeSet<String>,
        is_job: bool,
    ) -> AppSpec {
        let resource = service.resource.as_str();
        let mut app = empty_app_spec();
        let mut env_from_files: BTreeMap<String, EnvValue> = BTreeMap::new();
        let mut environment: BTreeMap<String, EnvValue> = BTreeMap::new();
        let mut ports = PortKeys::default();
        let mut probe_port: Option<u16> = None;

        for (key, value) in service.body {
            let Some(key) = key.as_str() else {
                self.drop_key(resource, "(a non-string key)", "Compose keys are strings");
                continue;
            };
            match key {
                _ if key.starts_with("x-") => {}
                "image" => match scalar_string(value) {
                    Some(image) => app.image = Some(image),
                    None => self.drop_key(resource, key, "isn't a string"),
                },
                "entrypoint" => match argv(value) {
                    Some(command) => app.command = command,
                    None => self.drop_key(resource, key, "isn't a string or a list of strings"),
                },
                "command" => match argv(value) {
                    Some(args) => app.args = args,
                    None => self.drop_key(resource, key, "isn't a string or a list of strings"),
                },
                "environment" => self.read_environment(resource, value, &mut environment),
                "env_file" => self.read_env_files(resource, value, &mut env_from_files),
                "ports" => ports.ports = Some(value),
                "expose" => ports.expose = Some(value),
                "volumes" => self.read_volumes(service, value, &mut app),
                "healthcheck" => {
                    if let Some((health, port)) = self.read_healthcheck(resource, value) {
                        app.health = Some(health);
                        probe_port = port;
                    }
                }
                "depends_on" => self.read_depends_on(service, value, known, jobs, is_job),
                "deploy" => self.read_deploy(service, value, &mut app),
                "scale" => match value.as_u64().and_then(|n| u32::try_from(n).ok()) {
                    Some(n) => app.replicas = Replicas::Fixed(n),
                    None => self.drop_key(resource, key, "isn't a whole number"),
                },
                "restart" => {
                    if !is_job {
                        self.read_restart(service, value);
                    }
                }
                "working_dir" => match value.as_str() {
                    Some(directory) => app.working_dir = Some(PathBuf::from(directory)),
                    None => self.drop_key(resource, key, "isn't a string"),
                },
                "user" => self.read_user(resource, value, &mut app),
                "stop_signal" => {
                    match value
                        .as_str()
                        .and_then(|signal| signal.parse::<crate::grill::stop::StopSignal>().ok())
                    {
                        Some(signal) => app.stop_signal = Some(signal),
                        None => self.drop_key(
                            resource,
                            key,
                            format!(
                                "{} isn't a stop signal Reliaburger accepts",
                                display_value(value)
                            ),
                        ),
                    }
                }
                "stop_grace_period" => {
                    match value
                        .as_str()
                        .and_then(parse_compose_duration)
                        .and_then(|duration| {
                            let seconds = Duration::from_secs(duration.as_secs().max(1));
                            crate::grill::stop::StopDuration::new(seconds).ok()
                        }) {
                        Some(grace) => app.stop_grace = Some(grace),
                        None => self.drop_key(
                            resource,
                            key,
                            format!("{} isn't a duration of 1s to 1h", display_value(value)),
                        ),
                    }
                }
                "container_name" => {
                    let name = value.as_str().unwrap_or_default();
                    if name != service.key {
                        self.warn(
                            resource,
                            format!(
                                "container_name {name} is not imported: the app is called {}, \
                                 so other services must call it that",
                                service.key
                            ),
                        );
                    }
                }
                "networks" => self.read_service_networks(resource, value),
                "build" => self.drop_key(
                    resource,
                    key,
                    "Reliaburger doesn't build from a Compose file; build the image with \
                     relish build ([build.NAME]) and keep `image`",
                ),
                "profiles" => self.drop_key(
                    resource,
                    key,
                    format!(
                        "{}: Reliaburger has no profiles, so this service is imported and runs \
                         with the rest",
                        display_value(value)
                    ),
                ),
                "labels" => self.drop_key(
                    resource,
                    key,
                    format!(
                        "apps have no labels; a reverse proxy's routing labels become \
                         [app.{}.ingress]",
                        service.key
                    ),
                ),
                other => self.drop_key(resource, other, unsupported_reason(other, &service.key)),
            }
        }

        // `environment` wins over `env_file`, as in Compose.
        app.env = env_from_files;
        app.env.extend(environment);
        self.resolve_ports(service, &ports, is_job, &mut app);
        if let Some(health) = app.health.as_mut()
            && let Some(port) = probe_port
            && app.port != Some(port)
        {
            health.port = Some(port);
        }
        app
    }

    fn read_environment(
        &mut self,
        resource: &str,
        value: &Value,
        environment: &mut BTreeMap<String, EnvValue>,
    ) {
        let entries: Vec<(String, Option<String>)> = match value {
            Value::Mapping(map) => map
                .iter()
                .map(|(key, value)| {
                    (
                        key.as_str().unwrap_or("?").to_string(),
                        scalar_string(value),
                    )
                })
                .collect(),
            Value::Sequence(items) => items
                .iter()
                .filter_map(|item| item.as_str())
                .map(|item| match item.split_once('=') {
                    Some((key, value)) => (key.to_string(), Some(value.to_string())),
                    None => (item.to_string(), None),
                })
                .collect(),
            _ => {
                self.drop_key(resource, "environment", "isn't a mapping or a list");
                return;
            }
        };
        for (key, value) in entries {
            match value {
                Some(value) => {
                    environment.insert(key, EnvValue::Plain(value));
                }
                None => self.drop_key(
                    resource,
                    &format!("environment.{key}"),
                    "has no value, so Compose takes it from the shell; set it",
                ),
            }
        }
    }

    fn read_env_files(
        &mut self,
        resource: &str,
        value: &Value,
        env: &mut BTreeMap<String, EnvValue>,
    ) {
        // `env_file` is a path, a list of paths, or a list of
        // `{ path, required }`.
        let entries: Vec<(String, bool)> = match value {
            Value::String(path) => vec![(path.clone(), true)],
            Value::Sequence(items) => items
                .iter()
                .filter_map(|item| match item {
                    Value::String(path) => Some((path.clone(), true)),
                    Value::Mapping(map) => map.get("path").and_then(Value::as_str).map(|path| {
                        let required = map.get("required").and_then(Value::as_bool).unwrap_or(true);
                        (path.to_string(), required)
                    }),
                    _ => None,
                })
                .collect(),
            _ => {
                self.drop_key(resource, "env_file", "isn't a path or a list of paths");
                return;
            }
        };
        for (path, required) in entries {
            let full = normalise(&self.base_dir.join(&path));
            let content = match std::fs::read_to_string(&full) {
                Ok(content) => content,
                // Compose skips an optional file that isn't there.
                Err(_) if !required => continue,
                Err(e) => {
                    self.drop_key(
                        resource,
                        &format!("env_file {path}"),
                        format!("can't be read ({e}), so its variables are missing"),
                    );
                    continue;
                }
            };
            let mut count = 0;
            for line in content.lines() {
                match parse_env_line(line) {
                    EnvLine::Skip => {}
                    EnvLine::Bare(key) => self.drop_key(
                        resource,
                        &format!("env_file {path}: {key}"),
                        "has no value, so Compose takes it from the shell; set it",
                    ),
                    EnvLine::Pair(key, value) => {
                        let (value, expressions) = interpolations(&value);
                        if !expressions.is_empty() {
                            self.warn(
                                resource,
                                format!(
                                    "env_file {path}: {key} uses {}: the TOML keeps it as \
                                     written, so replace it with the value",
                                    expressions.join(", ")
                                ),
                            );
                        }
                        env.insert(key, EnvValue::Plain(value));
                        count += 1;
                    }
                }
            }
            self.warn(
                resource,
                format!(
                    "env_file {path}: its {count} variable(s) are written into the TOML as plain \
                     text; encrypt secrets with relish secret encrypt"
                ),
            );
        }
    }

    // -----------------------------------------------------------------------
    // Ports
    // -----------------------------------------------------------------------

    fn resolve_ports(
        &mut self,
        service: &Service,
        keys: &PortKeys,
        is_job: bool,
        app: &mut AppSpec,
    ) {
        let resource = service.resource.as_str();
        let mut entries = Vec::new();
        if let Some(value) = keys.ports {
            let Value::Sequence(items) = value else {
                self.drop_key(resource, "ports", "isn't a list");
                return;
            };
            for item in items {
                match parse_port(item) {
                    Ok(entry) => entries.push(entry),
                    Err(reason) => self.drop_key(resource, "ports", reason),
                }
            }
        }

        for entry in &entries {
            if entry.udp {
                self.drop_key(
                    resource,
                    &format!("ports {}", entry.written),
                    "Reliaburger services are TCP only",
                );
                continue;
            }
            match app.port {
                None => {
                    app.port = Some(entry.container);
                    if let Some(published) = &entry.published
                        && !is_job
                    {
                        self.warn(
                            resource,
                            format!(
                                "ports {}: the host port {published} is not published; inside the \
                                 cluster call it {}:{}, and from outside add [app.{}.ingress] \
                                 for HTTP",
                                entry.written, service.key, entry.container, service.key
                            ),
                        );
                    }
                }
                Some(port) if port == entry.container => {}
                Some(_) => self.drop_key(
                    resource,
                    &format!("ports {}", entry.written),
                    "an app has one port",
                ),
            }
        }

        if let Some(value) = keys.expose {
            let items = match value {
                Value::Sequence(items) => items.clone(),
                _ => {
                    self.drop_key(resource, "expose", "isn't a list");
                    Vec::new()
                }
            };
            for item in &items {
                let written = scalar_string(item).unwrap_or_default();
                let (number, udp) = match written.strip_suffix("/udp") {
                    Some(number) => (number, true),
                    None => (written.strip_suffix("/tcp").unwrap_or(&written), false),
                };
                let Ok(port) = number.parse::<u16>() else {
                    self.drop_key(
                        resource,
                        &format!("expose {written}"),
                        "isn't a single port",
                    );
                    continue;
                };
                if udp {
                    self.drop_key(
                        resource,
                        &format!("expose {written}"),
                        "Reliaburger services are TCP only",
                    );
                    continue;
                }
                match app.port {
                    None => app.port = Some(port),
                    Some(existing) if existing == port => {}
                    Some(_) => self.drop_key(
                        resource,
                        &format!("expose {written}"),
                        "an app has one port",
                    ),
                }
            }
        }

        if app.port.is_none() && !is_job {
            self.warn(
                resource,
                format!(
                    "no ports or expose: Compose let other services reach it on any port, but \
                     Reliaburger routes only to an app's `port`, so set [app.{}] port if \
                     anything connects to it",
                    service.key
                ),
            );
        }
    }

    // -----------------------------------------------------------------------
    // Volumes
    // -----------------------------------------------------------------------

    fn read_volumes(&mut self, service: &Service, value: &Value, app: &mut AppSpec) {
        let resource = service.resource.as_str();
        let Value::Sequence(items) = value else {
            self.drop_key(resource, "volumes", "isn't a list");
            return;
        };
        for item in items {
            let mount = match item {
                Value::String(short) => parse_short_volume(short),
                Value::Mapping(long) => self.parse_long_volume(resource, long),
                other => Err(format!("{} isn't a volume", display_value(other))),
            };
            let mount = match mount {
                Ok(mount) => mount,
                Err(reason) => {
                    self.drop_key(resource, "volumes", reason);
                    continue;
                }
            };
            let target = PathBuf::from(&mount.target);
            if mount.read_only {
                self.warn(
                    resource,
                    format!(
                        "volume {} is read-only in Compose; Reliaburger mounts it read-write",
                        mount.written
                    ),
                );
            }
            match mount.source {
                VolumeSource::Anonymous => app.volumes.push(VolumeSpec {
                    path: target,
                    source: None,
                    size: None,
                    holds_devices: false,
                }),
                VolumeSource::Named(name) => {
                    self.volume_users
                        .entry(name)
                        .or_default()
                        .push(service.resource.clone());
                    app.volumes.push(VolumeSpec {
                        path: target,
                        source: None,
                        size: None,
                        holds_devices: false,
                    });
                }
                VolumeSource::Host(path) => {
                    let host = normalise(&self.base_dir.join(&path));
                    self.warn(
                        resource,
                        format!(
                            "volume {} mounts the host directory {}: it must exist on every node \
                             that may run the app, and each node must allow it in [storage] \
                             allowed_host_paths",
                            mount.written,
                            host.display()
                        ),
                    );
                    app.volumes.push(VolumeSpec {
                        path: target,
                        source: Some(host),
                        size: None,
                        holds_devices: false,
                    });
                }
            }
        }
    }

    fn parse_long_volume(&mut self, resource: &str, long: &Mapping) -> Result<Mount, String> {
        let kind = long.get("type").and_then(Value::as_str).unwrap_or("volume");
        let source = long.get("source").and_then(Value::as_str);
        let Some(target) = long.get("target").and_then(Value::as_str) else {
            return Err("an entry has no `target`".to_string());
        };
        let written = match source {
            Some(source) => format!("{source}:{target}"),
            None => target.to_string(),
        };
        let source = match (kind, source) {
            ("volume", None) => VolumeSource::Anonymous,
            ("volume", Some(name)) => VolumeSource::Named(name.to_string()),
            ("bind", Some(path)) => {
                host_source(path).map_err(|reason| format!("{written}: {reason}"))?
            }
            ("bind", None) => return Err(format!("bind mount {target} has no `source`")),
            ("tmpfs", _) => {
                return Err(format!(
                    "tmpfs {target}: Reliaburger has no tmpfs mounts, so the path is part of the \
                     container's own filesystem"
                ));
            }
            (other, _) => return Err(format!("{written}: Reliaburger has no {other} mounts")),
        };
        for (key, value) in long {
            let key = key.as_str().unwrap_or("?");
            match key {
                "type" | "source" | "target" | "read_only" => {}
                // Not copying the image's files into a new volume is what a
                // Reliaburger volume does anyway.
                "volume" if value.get("nocopy").is_some() && mapping_len(value) == 1 => {}
                _ => self.drop_key(
                    resource,
                    &format!("volume {written} {key}"),
                    "isn't imported",
                ),
            }
        }
        Ok(Mount {
            written,
            source,
            target: target.to_string(),
            read_only: long
                .get("read_only")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    /// A named volume several services mount is one shared directory in
    /// Compose and a separate directory per app here.
    fn report_shared_volumes(&mut self) {
        let shared: Vec<(String, Vec<String>)> = self
            .volume_users
            .iter()
            .filter(|(_, users)| users.len() > 1)
            .map(|(name, users)| (name.clone(), users.clone()))
            .collect();
        for (name, users) in shared {
            for user in &users {
                let others: Vec<&str> = users
                    .iter()
                    .filter(|other| *other != user)
                    .map(String::as_str)
                    .collect();
                self.warn(
                    user,
                    format!(
                        "volume {name} is shared with {}: each app gets its own managed \
                         directory, so they no longer see each other's files; mount one host \
                         directory in both instead",
                        others.join(", ")
                    ),
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // Health checks
    // -----------------------------------------------------------------------

    /// A health check whose test fetches a local URL with `curl` or `wget`
    /// becomes an HTTP probe, which is cheaper than a process, and the port
    /// it names comes back beside it. Any other test (`pg_isready`,
    /// `redis-cli ping`) becomes an exec check running the same command in
    /// the container (#634): `CMD` as written, `CMD-SHELL` or a string
    /// through `/bin/sh -c`.
    ///
    /// Compose never restarts a container for failing its check, so the
    /// imported one has `restart = false`. `start_period` is time in which
    /// failures don't count, which is what `startup_timeout` gives; Compose
    /// then allows `retries` more failures, so the window is `start_period`
    /// plus `retries` intervals.
    fn read_healthcheck(
        &mut self,
        resource: &str,
        value: &Value,
    ) -> Option<(HealthSpec, Option<u16>)> {
        let Value::Mapping(check) = value else {
            self.drop_key(resource, "healthcheck", "isn't a mapping");
            return None;
        };
        if check.get("disable").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let shell =
            |script: &str| vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];
        // The words a URL is looked for in, and the command an exec check runs.
        let (words, command): (Vec<String>, Vec<String>) = match check.get("test") {
            None => return None,
            Some(Value::String(script)) => {
                (shlex::split(script).unwrap_or_default(), shell(script))
            }
            Some(Value::Sequence(items)) => {
                let items: Vec<String> = items.iter().filter_map(scalar_string).collect();
                match items.first().map(String::as_str) {
                    Some("NONE") => return None,
                    Some("CMD") => (items[1..].to_vec(), items[1..].to_vec()),
                    Some("CMD-SHELL") => {
                        let script = items.get(1).cloned().unwrap_or_default();
                        (shlex::split(&script).unwrap_or_default(), shell(&script))
                    }
                    _ => (items.clone(), items),
                }
            }
            Some(other) => {
                self.drop_key(
                    resource,
                    "healthcheck.test",
                    format!("{} isn't a command", display_value(other)),
                );
                return None;
            }
        };
        let written = words.join(" ");
        let url = probe_url(&words);
        if url.is_none()
            && command
                .first()
                .is_none_or(|program| program.trim().is_empty())
        {
            self.drop_key(resource, "healthcheck.test", "runs no command");
            return None;
        }

        let mut health = HealthSpec {
            path: url.as_ref().map(|url| url.path.clone()),
            port: None,
            protocol: match &url {
                Some(url) if url.https => HealthProtocol::Https,
                Some(_) => HealthProtocol::Http,
                None => HealthProtocol::Exec,
            },
            interval: None,
            timeout: None,
            threshold_unhealthy: None,
            threshold_healthy: None,
            initial_delay: None,
            command: url.is_none().then_some(command),
            startup_timeout: None,
            restart_after: None,
            restart: Some(false),
        };
        let mut interval = COMPOSE_DEFAULT_INTERVAL_SECS;
        let mut start_period = None;
        for (key, value) in check {
            let key = key.as_str().unwrap_or("?");
            let seconds = || {
                value
                    .as_str()
                    .and_then(parse_compose_duration)
                    .map(whole_seconds_up)
            };
            match key {
                "test" | "disable" => {}
                "interval" => match seconds() {
                    Some(secs) => interval = secs.max(1),
                    None => self.drop_key(resource, "healthcheck.interval", "isn't a duration"),
                },
                "timeout" => match seconds() {
                    Some(secs) => health.timeout = Some(secs.max(1)),
                    None => self.drop_key(resource, "healthcheck.timeout", "isn't a duration"),
                },
                "start_period" => match seconds() {
                    Some(secs) => start_period = Some(secs),
                    None => self.drop_key(resource, "healthcheck.start_period", "isn't a duration"),
                },
                "retries" => match value.as_u64().and_then(|n| u32::try_from(n).ok()) {
                    Some(retries) => health.threshold_unhealthy = Some(retries.max(1)),
                    None => self.drop_key(resource, "healthcheck.retries", "isn't a number"),
                },
                "start_interval" => self.drop_key(
                    resource,
                    "healthcheck.start_interval",
                    "Reliaburger probes at one interval from the start",
                ),
                other => self.drop_key(
                    resource,
                    &format!("healthcheck.{other}"),
                    "Reliaburger has no equivalent",
                ),
            }
        }
        // An exec probe is a process: Reliaburger runs one at most every
        // five seconds.
        let floor = crate::bun::health::MIN_EXEC_INTERVAL_SECS;
        if url.is_none() && interval < floor {
            self.warn(
                resource,
                format!(
                    "healthcheck interval {interval}s is shorter than the {floor}s an exec \
                     health check allows; it's {floor}s"
                ),
            );
            interval = floor;
        }
        // Compose probes every 30 s unless told otherwise; Reliaburger's
        // default is 10 s, so write the interval down to keep the cadence.
        health.interval = Some(interval);
        if let Some(timeout) = health.timeout
            && timeout > interval
        {
            health.timeout = Some(interval);
            self.warn(
                resource,
                format!(
                    "healthcheck timeout {timeout}s is longer than its interval, which \
                     Reliaburger doesn't allow; it's {interval}s"
                ),
            );
        }
        if let Some(start_period) = start_period {
            let retries = u64::from(
                health
                    .threshold_unhealthy
                    .unwrap_or(COMPOSE_DEFAULT_RETRIES),
            );
            let timeout = crate::bun::health::timeout_secs(health.timeout, interval);
            health.startup_timeout = Some(
                start_period
                    .saturating_add(retries.saturating_mul(interval))
                    .max(timeout)
                    .min(crate::bun::health::MAX_HEALTH_DELAY_SECS),
            );
        }
        match &url {
            Some(url) => self.warn(
                resource,
                format!(
                    "healthcheck `{written}` runs in the container; the node probes {} {} on \
                     port {} instead",
                    if url.https { "HTTPS" } else { "HTTP" },
                    url.path,
                    url.port
                ),
            ),
            None => self.warn(
                resource,
                format!(
                    "healthcheck `{written}` runs in the container as an exec health check; \
                     like Compose, Reliaburger stops sending it traffic while it fails and \
                     doesn't restart it (restart = false)"
                ),
            ),
        }
        Some((health, url.map(|url| url.port)))
    }

    // -----------------------------------------------------------------------
    // depends_on, deploy, restart, user, networks
    // -----------------------------------------------------------------------

    fn read_depends_on(
        &mut self,
        service: &Service,
        value: &Value,
        known: &BTreeMap<&str, &str>,
        jobs: &BTreeSet<String>,
        is_job: bool,
    ) {
        let resource = service.resource.as_str();
        if !matches!(value, Value::Sequence(_) | Value::Mapping(_)) {
            self.drop_key(resource, "depends_on", "isn't a list or a mapping");
            return;
        }
        for (dependency, condition) in dependencies(service.body) {
            let key = format!("depends_on {dependency}");
            let Some(dependency_key) = known.get(dependency.as_str()) else {
                self.drop_key(resource, &key, "names no service that was imported");
                continue;
            };
            if condition == "service_completed_successfully" {
                if is_job {
                    self.drop_key(
                        resource,
                        &key,
                        "a job can run before an app, not before another job",
                    );
                }
                continue;
            }
            let reason = if jobs.contains(*dependency_key) {
                format!(
                    "({condition}) {dependency_key} became a job, and only an app can wait for one"
                )
            } else if is_job {
                format!(
                    "({condition}) Reliaburger runs the job without waiting: it routes to \
                     {dependency_key} only once {dependency_key} passes its health check, but a \
                     run_before job gets one attempt unless it sets max_attempts, so set \
                     [job.{}] max_attempts (up to 10) or make it retry until {dependency_key} \
                     answers",
                    service.key
                )
            } else {
                format!(
                    "({condition}) Reliaburger starts apps independently: it routes to \
                     {dependency_key} only once {dependency_key} passes its health check, and \
                     restarts {} if it exits, so {} must retry until {dependency_key} answers",
                    service.key, service.key
                )
            };
            self.drop_key(resource, &key, reason);
        }
    }

    fn read_deploy(&mut self, service: &Service, value: &Value, app: &mut AppSpec) {
        let resource = service.resource.as_str();
        let Value::Mapping(deploy) = value else {
            self.drop_key(resource, "deploy", "isn't a mapping");
            return;
        };
        for (key, value) in deploy {
            let key = key.as_str().unwrap_or("?");
            match key {
                "replicas" => match value.as_u64().and_then(|n| u32::try_from(n).ok()) {
                    Some(n) => app.replicas = Replicas::Fixed(n),
                    None => self.drop_key(resource, "deploy.replicas", "isn't a whole number"),
                },
                "mode" => match value.as_str() {
                    Some("replicated") => {}
                    Some("global") => app.replicas = Replicas::DaemonSet,
                    _ => self.drop_key(
                        resource,
                        "deploy.mode",
                        format!(
                            "{}: only replicated and global map to an app",
                            display_value(value)
                        ),
                    ),
                },
                "resources" => self.drop_key(
                    resource,
                    "deploy.resources",
                    format!(
                        "set cpu and memory on [app.{}] by hand, such as memory = \
                         \"256Mi-512Mi\"",
                        service.key
                    ),
                ),
                "placement" => self.drop_key(
                    resource,
                    "deploy.placement",
                    format!("use [app.{}.placement] with node labels", service.key),
                ),
                "update_config" | "rollback_config" => self.drop_key(
                    resource,
                    &format!("deploy.{key}"),
                    format!("rolling deploys are set in [app.{}.deploy]", service.key),
                ),
                "restart_policy" => self.drop_key(
                    resource,
                    "deploy.restart_policy",
                    "Reliaburger restarts an app's instances whenever they exit",
                ),
                other => self.drop_key(
                    resource,
                    &format!("deploy.{other}"),
                    "Reliaburger has no equivalent",
                ),
            }
        }
    }

    fn read_restart(&mut self, service: &Service, value: &Value) {
        let resource = service.resource.as_str();
        match value.as_str() {
            Some("always" | "unless-stopped") => {}
            Some(policy) if policy == "no" || policy.starts_with("on-failure") => self.warn(
                resource,
                format!(
                    "restart {policy}: Reliaburger restarts an app's instances whenever they \
                     exit; a one-shot task belongs in a [job.{}]",
                    service.key
                ),
            ),
            _ => self.drop_key(
                resource,
                "restart",
                format!("{} isn't a restart policy", display_value(value)),
            ),
        }
    }

    fn read_user(&mut self, resource: &str, value: &Value, app: &mut AppSpec) {
        let written = scalar_string(value).unwrap_or_default();
        let (user, group) = match written.split_once(':') {
            Some((user, group)) => (user, Some(group)),
            None => (written.as_str(), None),
        };
        let user_id = user.parse::<u32>().ok();
        let group_id = group.map(|group| group.parse::<u32>().ok());
        match (user_id, group_id) {
            (Some(user), None) => app.run_as_user = Some(user),
            (Some(user), Some(Some(group))) => {
                app.run_as_user = Some(user);
                app.run_as_group = Some(group);
            }
            _ => self.drop_key(
                resource,
                &format!("user {written}"),
                "Reliaburger takes numeric ids (run_as_user, run_as_group), not names",
            ),
        }
    }

    fn read_service_networks(&mut self, resource: &str, value: &Value) {
        let names: Vec<(String, bool)> = match value {
            Value::Sequence(items) => items
                .iter()
                .map(|item| (item.as_str().unwrap_or("?").to_string(), false))
                .collect(),
            Value::Mapping(map) => map
                .iter()
                .map(|(name, settings)| {
                    (
                        name.as_str().unwrap_or("?").to_string(),
                        !settings.is_null(),
                    )
                })
                .collect(),
            _ => {
                self.drop_key(resource, "networks", "isn't a list or a mapping");
                return;
            }
        };
        for (name, has_settings) in names {
            if name == "default" && !has_settings {
                continue;
            }
            self.drop_key(
                resource,
                &format!("networks {name}"),
                "every app in a namespace reaches every other by name; separate apps with \
                 namespaces and `allow_from`",
            );
        }
    }

    // -----------------------------------------------------------------------
    // Jobs
    // -----------------------------------------------------------------------

    /// Turn a one-shot service's app into a job. A job runs one argv in its
    /// image, so what only an app carries is reported.
    fn app_to_job(&mut self, service: &Service, app: AppSpec, run_before: Vec<String>) -> JobSpec {
        let resource = service.resource.as_str();
        if app.command.is_empty() && !app.args.is_empty() {
            self.warn(
                resource,
                "command without entrypoint: a job's command replaces the image's entrypoint, \
                 so put the entrypoint in front of it",
            );
        }
        let argv: Vec<String> = app.command.iter().chain(&app.args).cloned().collect();

        let mut lost: Vec<&str> = Vec::new();
        if app.port.is_some() {
            lost.push("ports");
        }
        if app.health.is_some() {
            lost.push("healthcheck");
        }
        if !app.volumes.is_empty() {
            lost.push("volumes");
        }
        if app.replicas != Replicas::Fixed(1) {
            lost.push("replicas");
        }
        if app.working_dir.is_some() {
            lost.push("working_dir");
        }
        if app.run_as_user.is_some() || app.run_as_group.is_some() {
            lost.push("user");
        }
        if app.stop_signal.is_some() || app.stop_grace.is_some() {
            lost.push("stop_signal and stop_grace_period");
        }
        for key in lost {
            self.drop_key(
                resource,
                key,
                "it became a job, which runs one command and can't carry this",
            );
        }

        JobSpec {
            runtime: Default::default(),
            image: app.image,
            command: (!argv.is_empty()).then_some(argv),
            schedule: None,
            run_before,
            memory: None,
            cpu: None,
            pids: None,
            env: app.env,
            namespace: None,
            exec: None,
            script: None,
            firewall: None,
            egress: None,
            max_attempts: None,
            task_timeout_secs: None,
            overlap: None,
            replay_unknown: false,
            provenance: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Why a service key with no Reliaburger equivalent is dropped, for the
/// ones people write most. Anything else gets the generic reason.
fn unsupported_reason(key: &str, app: &str) -> String {
    match key {
        "cap_add" | "cap_drop" | "privileged" | "devices" | "sysctls" => format!(
            "capabilities, devices and sysctls go in [app.{app}.runtime], which needs host-exec \
             and a node that allows them"
        ),
        "mem_limit" | "mem_reservation" | "memswap_limit" | "cpus" | "cpu_shares" | "cpu_quota"
        | "cpu_period" | "cpuset" => {
            format!("set cpu and memory on [app.{app}] by hand, such as memory = \"256Mi-512Mi\"")
        }
        "secrets" | "configs" => {
            format!("use encrypted env values (relish secret encrypt) or [[app.{app}.config_file]]")
        }
        "logging" => "Reliaburger collects every app's stdout and stderr itself".to_string(),
        "network_mode" | "ipc" | "pid" => "an app always runs in its own namespaces".to_string(),
        "extra_hosts" | "dns" | "dns_search" | "dns_opt" => {
            "containers use the cluster's DNS".to_string()
        }
        "tmpfs" => "Reliaburger has no tmpfs mounts".to_string(),
        _ => "Reliaburger has no equivalent".to_string(),
    }
}

/// A scalar as text: strings as they are, numbers and booleans written out.
fn scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// A value for the report: a scalar as text, anything else as YAML flow.
fn display_value(value: &Value) -> String {
    scalar_string(value).unwrap_or_else(|| {
        yaml_serde::to_string(value)
            .map(|yaml| yaml.trim().replace('\n', " "))
            .unwrap_or_default()
    })
}

fn mapping_len(value: &Value) -> usize {
    value.as_mapping().map_or(0, Mapping::len)
}

/// A command: a list as it is, a string split the way a shell splits it.
fn argv(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::String(text) => shlex::split(text),
        Value::Sequence(items) => items.iter().map(scalar_string).collect(),
        Value::Null => Some(Vec::new()),
        _ => None,
    }
}

/// `depends_on` as (service, condition) pairs. The list form means
/// `service_started`.
fn dependencies(body: &Mapping) -> Vec<(String, String)> {
    match body.get("depends_on") {
        Some(Value::Sequence(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(|name| (name.to_string(), "service_started".to_string()))
            .collect(),
        Some(Value::Mapping(map)) => map
            .iter()
            .map(|(name, settings)| {
                let condition = settings
                    .get("condition")
                    .and_then(Value::as_str)
                    .unwrap_or("service_started");
                (
                    name.as_str().unwrap_or("?").to_string(),
                    condition.to_string(),
                )
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// A service name as a DNS label: lowercase, with `_` and `.` as `-`.
fn dns_label(name: &str) -> String {
    name.to_ascii_lowercase().replace(['_', '.'], "-")
}

/// Undo `$$` escapes and find `${...}` and `$NAME` expressions.
fn interpolations(text: &str) -> (String, Vec<String>) {
    let mut unescaped = String::with_capacity(text.len());
    let mut expressions = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            unescaped.push(c);
            continue;
        }
        match chars.peek() {
            Some('$') => {
                chars.next();
                unescaped.push('$');
            }
            Some('{') => {
                let mut expression = String::from("$");
                let mut depth = 0;
                for c in chars.by_ref() {
                    expression.push(c);
                    match c {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                unescaped.push_str(&expression);
                expressions.push(expression);
            }
            Some(c) if c.is_ascii_alphabetic() || *c == '_' => {
                let mut expression = String::from("$");
                while let Some(c) = chars.peek() {
                    if !(c.is_ascii_alphanumeric() || *c == '_') {
                        break;
                    }
                    expression.push(*c);
                    chars.next();
                }
                unescaped.push_str(&expression);
                expressions.push(expression);
            }
            _ => unescaped.push('$'),
        }
    }
    (unescaped, expressions)
}

/// A Compose duration (Go's syntax): `1m30s`, `10s`, `500ms`, `1h`.
fn parse_compose_duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut total = Duration::ZERO;
    let mut rest = text;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let number: f64 = rest[..digits].parse().ok()?;
        rest = &rest[digits..];
        let unit_length = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let seconds_per_unit = match &rest[..unit_length] {
            "h" => 3600.0,
            "m" => 60.0,
            "s" => 1.0,
            "ms" => 0.001,
            "us" | "µs" => 0.000_001,
            "ns" => 0.000_000_001,
            _ => return None,
        };
        rest = &rest[unit_length..];
        total += Duration::try_from_secs_f64(number * seconds_per_unit).ok()?;
    }
    Some(total)
}

/// Whole seconds, rounding a fraction up so `500ms` doesn't become 0.
fn whole_seconds_up(duration: Duration) -> u64 {
    let seconds = duration.as_secs();
    if duration.subsec_nanos() > 0 {
        seconds + 1
    } else {
        seconds
    }
}

/// Find the URL a `curl` or `wget` health check fetches from the container
/// itself.
fn probe_url(words: &[String]) -> Option<ProbeUrl> {
    let program = words.first()?;
    let program = program.rsplit('/').next().unwrap_or(program);
    if program != "curl" && program != "wget" {
        return None;
    }
    words.iter().skip(1).find_map(|word| parse_local_url(word))
}

fn parse_local_url(word: &str) -> Option<ProbeUrl> {
    let (https, rest) = if let Some(rest) = word.strip_prefix("https://") {
        (true, rest)
    } else {
        (false, word.strip_prefix("http://")?)
    };
    let (authority, path) = match rest.find('/') {
        Some(slash) => (&rest[..slash], &rest[slash..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.ends_with(':') => (host, Some(port.parse::<u16>().ok()?)),
        _ => (authority, None),
    };
    if !matches!(host, "localhost" | "127.0.0.1" | "0.0.0.0" | "[::1]") {
        return None;
    }
    Some(ProbeUrl {
        https,
        port: port.unwrap_or(if https { 443 } else { 80 }),
        path: path.to_string(),
    })
}

/// Read one `ports` entry, short (`"8080:80/tcp"`) or long (`{ target, published }`).
fn parse_port(item: &Value) -> Result<PortEntry, String> {
    match item {
        Value::Mapping(long) => {
            let target = long.get("target").and_then(scalar_string);
            let Some(container) = target.as_deref().and_then(|t| t.parse::<u16>().ok()) else {
                return Err(format!(
                    "{} has no single `target` port",
                    display_value(item)
                ));
            };
            let published = long.get("published").and_then(scalar_string);
            let udp = long.get("protocol").and_then(Value::as_str) == Some("udp");
            let written = match &published {
                Some(published) => format!("{published}:{container}"),
                None => container.to_string(),
            };
            Ok(PortEntry {
                written: if udp {
                    format!("{written}/udp")
                } else {
                    written
                },
                container,
                published,
                udp,
            })
        }
        _ => {
            let Some(written) = scalar_string(item) else {
                return Err(format!("{} isn't a port", display_value(item)));
            };
            let (spec, udp) = match written.rsplit_once('/') {
                Some((spec, protocol)) => (spec, protocol == "udp"),
                None => (written.as_str(), false),
            };
            let (host, container) = match spec.rsplit_once(':') {
                Some((host, container)) => (Some(host), container),
                None => (None, spec),
            };
            let Ok(container) = container.parse::<u16>() else {
                return Err(format!(
                    "{written}: a port range or a name isn't a single port"
                ));
            };
            // `8080`, `127.0.0.1:8080` or `127.0.0.1:` before the container port.
            let published = host
                .and_then(|host| host.rsplit(':').next())
                .filter(|published| !published.is_empty())
                .map(str::to_string);
            Ok(PortEntry {
                written,
                container,
                published,
                udp,
            })
        }
    }
}

enum VolumeSource {
    Anonymous,
    Named(String),
    /// A host path as written, relative to the Compose file or absolute.
    Host(PathBuf),
}

struct Mount {
    written: String,
    source: VolumeSource,
    target: String,
    read_only: bool,
}

fn host_source(path: &str) -> Result<VolumeSource, String> {
    if path.starts_with('~') {
        return Err("a path under ~ depends on who runs Compose; write it out".to_string());
    }
    Ok(VolumeSource::Host(PathBuf::from(path)))
}

/// Read a short volume entry: `/path`, `name:/path` or `source:/path:mode`.
fn parse_short_volume(short: &str) -> Result<Mount, String> {
    let parts: Vec<&str> = short.split(':').collect();
    let (source, target, mode) = match parts.as_slice() {
        [target] => (None, *target, None),
        [source, target] => (Some(*source), *target, None),
        [source, target, mode] => (Some(*source), *target, Some(*mode)),
        _ => return Err(format!("{short} isn't a volume Reliaburger can read")),
    };
    let mut read_only = false;
    for option in mode
        .unwrap_or_default()
        .split(',')
        .filter(|o| !o.is_empty())
    {
        match option {
            "ro" => read_only = true,
            "rw" | "z" | "Z" | "nocopy" | "cached" | "delegated" | "consistent" => {}
            other => return Err(format!("{short}: the mode {other} isn't imported")),
        }
    }
    let source = match source {
        None => VolumeSource::Anonymous,
        Some(path) if path.starts_with(['/', '.', '~']) => {
            host_source(path).map_err(|reason| format!("{short}: {reason}"))?
        }
        Some(name) => VolumeSource::Named(name.to_string()),
    };
    Ok(Mount {
        written: short.to_string(),
        source,
        target: target.to_string(),
        read_only,
    })
}

/// Drop `.` and resolve `..` without touching the filesystem, so a relative
/// bind mount becomes a clean absolute path.
fn normalise(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other),
        }
    }
    clean
}

/// One line of an env file.
enum EnvLine {
    Skip,
    /// `KEY` with no `=`: Compose takes the value from the shell.
    Bare(String),
    Pair(String, String),
}

/// Read a `.env`-style line: `KEY=value`, `export KEY=value`, quoted
/// values, `#` comments.
fn parse_env_line(line: &str) -> EnvLine {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return EnvLine::Skip;
    }
    let line = line.strip_prefix("export ").unwrap_or(line);
    let Some((key, value)) = line.split_once('=') else {
        return EnvLine::Bare(line.to_string());
    };
    let value = value.trim();
    let value = if let Some(inner) = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
    {
        inner.to_string()
    } else if let Some(inner) = value
        .strip_prefix('\'')
        .and_then(|value| value.strip_suffix('\''))
    {
        inner.to_string()
    } else {
        // An unquoted value ends at ` #`, where a comment starts.
        match value.find(" #") {
            Some(comment) => value[..comment].trim_end().to_string(),
            None => value.to_string(),
        }
    };
    EnvLine::Pair(key.trim().to_string(), value)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/compose");

    /// Where the snapshot fixtures pretend to live, so relative bind mounts
    /// resolve to the same path on every machine.
    const STACK_DIR: &str = "/srv/stack";

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(Path::new(FIXTURES).join(name)).unwrap()
    }

    fn import(yaml: &str) -> ImportResult {
        import_compose(yaml, Path::new(STACK_DIR)).unwrap()
    }

    /// The TOML a user would get on stdout, then the report on stderr.
    fn render(result: &ImportResult) -> String {
        let toml = toml::to_string_pretty(&result.config).unwrap();
        format!("{toml}\n# --- report ---\n{}", result.report)
    }

    fn report_of(yaml: &str) -> String {
        import(yaml).report.to_string()
    }

    /// The imported TOML must be something `relish apply` accepts.
    fn assert_applies(result: &ImportResult) {
        let toml = toml::to_string_pretty(&result.config).unwrap();
        let parsed = Config::parse(&toml).unwrap_or_else(|e| panic!("{e}\n{toml}"));
        parsed.validate().unwrap_or_else(|e| panic!("{e}\n{toml}"));
    }

    // -- Snapshots of real-world files ---------------------------------------

    #[test]
    fn a_web_app_with_postgres_and_a_migration() {
        insta::assert_snapshot!(render(&import(&fixture("web-postgres.yaml"))));
    }

    #[test]
    fn a_wordpress_stack() {
        insta::assert_snapshot!(render(&import(&fixture("wordpress.yaml"))));
    }

    #[test]
    fn a_home_lab_media_stack() {
        insta::assert_snapshot!(render(&import(&fixture("media-stack.yaml"))));
    }

    /// #634: `pg_isready`, `redis-cli ping` and their kind become exec
    /// checks that run the same command, and never restart, as in Compose.
    #[test]
    fn a_command_health_check_becomes_an_exec_check() {
        let result = import(
            "services:\n  db:\n    image: postgres:17\n    healthcheck:\n      \
             test: [\"CMD-SHELL\", \"pg_isready -U postgres\"]\n      interval: 10s\n      \
             retries: 5\n      start_period: 60s\n",
        );
        let health = result.config.app["db"].health.clone().unwrap();
        assert_eq!(health.protocol, HealthProtocol::Exec);
        assert_eq!(
            health.command,
            Some(vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "pg_isready -U postgres".to_string()
            ])
        );
        assert_eq!(health.restart, Some(false));
        assert_eq!(
            health.startup_timeout,
            Some(110),
            "60s plus five 10s retries"
        );
        assert_eq!(health.threshold_unhealthy, Some(5));
        assert_applies(&result);

        let redis = import(
            "services:\n  cache:\n    image: redis:7\n    healthcheck:\n      \
             test: [\"CMD\", \"redis-cli\", \"ping\"]\n",
        );
        assert_eq!(
            redis.config.app["cache"].health.as_ref().unwrap().command,
            Some(vec!["redis-cli".to_string(), "ping".to_string()])
        );
        assert_applies(&redis);
    }

    #[test]
    fn every_shape_of_health_check() {
        insta::assert_snapshot!(render(&import(&fixture("healthchecks.yaml"))));
    }

    #[test]
    fn env_files_beside_the_compose_file() {
        let result = import_compose_file(&Path::new(FIXTURES).join("env-file.yaml")).unwrap();
        insta::assert_snapshot!(render(&result));
    }

    #[test]
    fn long_form_ports_volumes_and_deploy() {
        insta::assert_snapshot!(render(&import(&fixture("long-syntax.yaml"))));
    }

    #[test]
    fn every_fixture_imports_to_config_that_parses_and_validates() {
        for name in [
            "web-postgres.yaml",
            "wordpress.yaml",
            "media-stack.yaml",
            "healthchecks.yaml",
            "long-syntax.yaml",
        ] {
            assert_applies(&import(&fixture(name)));
        }
        assert_applies(&import_compose_file(&Path::new(FIXTURES).join("env-file.yaml")).unwrap());
    }

    // -- Mapping -------------------------------------------------------------

    #[test]
    fn completed_successfully_turns_the_dependency_into_a_job_run_before_its_dependent() {
        let result = import(&fixture("web-postgres.yaml"));
        let migrate = &result.config.job["migrate"];
        assert_eq!(migrate.run_before, vec!["app.web".to_string()]);
        assert_eq!(
            migrate.command.as_deref(),
            Some(&["python", "manage.py", "migrate", "--noinput"].map(String::from)[..])
        );
        assert!(!result.config.app.contains_key("migrate"));
    }

    #[test]
    fn a_dependency_that_only_starts_first_is_dropped_with_the_reason() {
        let report = report_of(
            "services:\n  web:\n    image: web:1\n    depends_on: [db]\n  db:\n    image: postgres:16\n",
        );
        assert!(
            report.contains(
                "service/web depends_on db: (service_started) Reliaburger starts apps independently"
            ),
            "{report}"
        );
    }

    /// A job isn't restarted the way an app is: it runs again only up to its
    /// `max_attempts`, so the report says that for a migration job.
    #[test]
    fn a_job_that_waited_for_a_dependency_is_told_about_its_attempts() {
        let report = report_of(
            "services:\n  web:\n    image: web:1\n    depends_on:\n      migrate:\n        \
             condition: service_completed_successfully\n  migrate:\n    image: web:1\n    \
             depends_on:\n      db:\n        condition: service_healthy\n  db:\n    \
             image: postgres:16\n",
        );
        assert!(
            report.contains(
                "service/migrate depends_on db: (service_healthy) Reliaburger runs the job \
                 without waiting"
            ),
            "{report}"
        );
        assert!(report.contains("[job.migrate] max_attempts"), "{report}");
        assert!(!report.contains("restarts migrate"), "{report}");
    }

    #[test]
    fn a_shared_named_volume_is_approximated_for_every_service_that_mounts_it() {
        let report = report_of(&fixture("media-stack.yaml"));
        assert!(
            report
                .contains("~ service/sonarr — volume downloads is shared with service/qbittorrent"),
            "{report}"
        );
        assert!(
            report
                .contains("~ service/qbittorrent — volume downloads is shared with service/sonarr"),
            "{report}"
        );
    }

    #[test]
    fn relative_bind_mounts_resolve_against_the_compose_files_directory() {
        let result = import(
            "services:\n  app:\n    image: app:1\n    volumes:\n      - ./data/../config:/config\n",
        );
        let volume = &result.config.app["app"].volumes[0];
        assert_eq!(
            volume.source.as_deref(),
            Some(Path::new("/srv/stack/config"))
        );
        assert_eq!(volume.path, PathBuf::from("/config"));
    }

    #[test]
    fn interpolation_is_reported_and_dollar_dollar_is_unescaped() {
        let result = import(
            "services:\n  app:\n    image: app:${TAG:-1}\n    environment:\n      PRICE: $$5\n      HOME_DIR: $HOME\n",
        );
        let report = result.report.to_string();
        assert!(report.contains("image uses ${TAG:-1}"), "{report}");
        assert!(
            report.contains("environment.HOME_DIR uses $HOME"),
            "{report}"
        );
        assert_eq!(
            result.config.app["app"].env["PRICE"],
            EnvValue::Plain("$5".to_string())
        );
    }

    #[test]
    fn a_service_name_that_isnt_a_dns_label_is_renamed_and_reported() {
        let result = import("services:\n  My_App:\n    image: app:1\n    ports: [\"80\"]\n");
        assert!(result.config.app.contains_key("my-app"));
        assert!(result.report.to_string().contains("renamed to my-app"));
    }

    #[test]
    fn a_service_with_build_and_no_image_is_dropped_whole() {
        let result = import("services:\n  app:\n    build: .\n");
        assert!(result.config.app.is_empty());
        let report = result.report.to_string();
        assert!(
            report.contains("service/app: it has `build` and no `image`"),
            "{report}"
        );
        assert!(report.contains("relish build"), "{report}");
    }

    #[test]
    fn a_variable_with_no_value_is_dropped_by_name() {
        let report = report_of(
            "services:\n  app:\n    image: app:1\n    ports: [\"80\"]\n    environment:\n      - TOKEN\n",
        );
        assert!(
            report.contains("service/app environment.TOKEN: has no value"),
            "{report}"
        );
    }

    #[test]
    fn udp_ports_and_extra_ports_are_dropped() {
        let report = report_of(&fixture("media-stack.yaml"));
        assert!(
            report.contains(
                "service/jellyfin ports 7359:7359/udp: Reliaburger services are TCP only"
            ),
            "{report}"
        );
        assert!(
            report.contains("service/jellyfin ports 8920:8920: an app has one port"),
            "{report}"
        );
    }

    #[test]
    fn a_user_name_is_dropped_and_numeric_ids_map() {
        let result = import(&fixture("long-syntax.yaml"));
        assert_eq!(result.config.app["app"].run_as_user, Some(1000));
        assert_eq!(result.config.app["app"].run_as_group, Some(1000));
        assert!(
            result
                .report
                .to_string()
                .contains("service/agent user nobody")
        );
    }

    #[test]
    fn a_global_service_runs_on_every_node() {
        let result = import(&fixture("long-syntax.yaml"));
        assert_eq!(result.config.app["agent"].replicas, Replicas::DaemonSet);
    }

    #[test]
    fn restart_no_is_approximated() {
        let report = report_of(
            "services:\n  app:\n    image: app:1\n    ports: [\"80\"]\n    restart: \"no\"\n",
        );
        assert!(
            report.contains("restart no: Reliaburger restarts"),
            "{report}"
        );
    }

    #[test]
    fn a_missing_env_file_is_dropped_and_an_optional_one_is_skipped() {
        let result = import_compose_file(&Path::new(FIXTURES).join("env-file.yaml")).unwrap();
        let report = result.report.to_string();
        assert!(
            report.contains("service/optional env_file missing.env: can't be read"),
            "{report}"
        );
        assert!(!report.contains("local.env"), "{report}");
    }

    #[test]
    fn environment_overrides_env_file() {
        let result = import_compose_file(&Path::new(FIXTURES).join("env-file.yaml")).unwrap();
        let env = &result.config.app["api"].env;
        assert_eq!(env["LOG_LEVEL"], EnvValue::Plain("debug".to_string()));
        assert_eq!(env["GREETING"], EnvValue::Plain("hello world".to_string()));
        assert_eq!(
            env["API_KEY"],
            EnvValue::Plain("not-a-real-key".to_string())
        );
    }

    // -- Every unsupported key is named --------------------------------------

    /// Import one service carrying `extra` and check the report names `key`.
    fn assert_service_key_reported(key: &str, extra: &str) {
        let yaml = format!("services:\n  app:\n    image: app:1\n    ports: [\"80\"]\n{extra}");
        let report = report_of(&yaml);
        assert!(
            report.contains(&format!("service/app {key}")),
            "{key} isn't in the report:\n{report}"
        );
    }

    /// Import a file whose top level carries `extra` and check the report
    /// names `key`.
    fn assert_top_level_key_reported(key: &str, extra: &str) {
        let yaml = format!("services:\n  app:\n    image: app:1\n    ports: [\"80\"]\n{extra}");
        let report = report_of(&yaml);
        assert!(
            report.contains(&format!("compose {key}")),
            "{key} isn't in the report:\n{report}"
        );
    }

    macro_rules! unsupported_service_key {
        ($($test:ident: $key:literal => $extra:literal,)*) => {
            $(
                #[test]
                fn $test() {
                    assert_service_key_reported($key, $extra);
                }
            )*
        };
    }

    unsupported_service_key! {
        cap_add_is_reported: "cap_add" => "    cap_add: [NET_ADMIN]\n",
        cap_drop_is_reported: "cap_drop" => "    cap_drop: [ALL]\n",
        privileged_is_reported: "privileged" => "    privileged: true\n",
        devices_is_reported: "devices" => "    devices: [\"/dev/dri:/dev/dri\"]\n",
        sysctls_is_reported: "sysctls" => "    sysctls: {net.core.somaxconn: 1024}\n",
        mem_limit_is_reported: "mem_limit" => "    mem_limit: 512m\n",
        cpus_is_reported: "cpus" => "    cpus: 0.5\n",
        service_secrets_are_reported: "secrets" => "    secrets: [db_password]\n",
        service_configs_are_reported: "configs" => "    configs: [nginx]\n",
        logging_is_reported: "logging" => "    logging: {driver: json-file}\n",
        network_mode_is_reported: "network_mode" => "    network_mode: host\n",
        a_named_network_is_reported: "networks media" => "    networks: [media]\n",
        network_aliases_are_reported: "networks default" => "    networks:\n      default:\n        aliases: [api]\n",
        extra_hosts_is_reported: "extra_hosts" => "    extra_hosts: [\"host.docker.internal:host-gateway\"]\n",
        dns_is_reported: "dns" => "    dns: [1.1.1.1]\n",
        hostname_is_reported: "hostname" => "    hostname: box\n",
        tmpfs_is_reported: "tmpfs" => "    tmpfs: [/run]\n",
        ulimits_is_reported: "ulimits" => "    ulimits: {nofile: 65536}\n",
        security_opt_is_reported: "security_opt" => "    security_opt: [\"no-new-privileges:true\"]\n",
        init_is_reported: "init" => "    init: true\n",
        tty_is_reported: "tty" => "    tty: true\n",
        stdin_open_is_reported: "stdin_open" => "    stdin_open: true\n",
        shm_size_is_reported: "shm_size" => "    shm_size: 1gb\n",
        platform_is_reported: "platform" => "    platform: linux/amd64\n",
        pull_policy_is_reported: "pull_policy" => "    pull_policy: always\n",
        labels_are_reported: "labels" => "    labels: [traefik.enable=true]\n",
        profiles_are_reported: "profiles" => "    profiles: [debug]\n",
        build_beside_an_image_is_reported: "build" => "    build: .\n",
        an_unknown_key_is_reported: "frobnicate" => "    frobnicate: yes\n",
        deploy_resources_are_reported: "deploy.resources" => "    deploy:\n      resources:\n        limits: {memory: 512M}\n",
        deploy_placement_is_reported: "deploy.placement" => "    deploy:\n      placement:\n        constraints: [node.role==manager]\n",
        deploy_update_config_is_reported: "deploy.update_config" => "    deploy:\n      update_config: {parallelism: 1}\n",
        deploy_restart_policy_is_reported: "deploy.restart_policy" => "    deploy:\n      restart_policy: {condition: on-failure}\n",
        deploy_labels_are_reported: "deploy.labels" => "    deploy:\n      labels: [a=b]\n",
        health_start_interval_is_reported: "healthcheck.start_interval" => "    healthcheck:\n      test: [\"CMD\", \"curl\", \"http://localhost/\"]\n      start_interval: 5s\n",
        a_tmpfs_volume_is_reported: "volumes" => "    volumes:\n      - type: tmpfs\n        target: /tmp\n",
        a_bind_propagation_is_reported: "volume ./x:/x bind" => "    volumes:\n      - type: bind\n        source: ./x\n        target: /x\n        bind: {propagation: rshared}\n",
        a_home_directory_mount_is_reported: "volumes" => "    volumes: [\"~/data:/data\"]\n",
        an_unknown_stop_signal_is_reported: "stop_signal" => "    stop_signal: SIGWHATEVER\n",
        a_user_name_is_reported: "user www-data" => "    user: www-data\n",
    }

    macro_rules! unsupported_top_level_key {
        ($($test:ident: $key:literal => $extra:literal,)*) => {
            $(
                #[test]
                fn $test() {
                    assert_top_level_key_reported($key, $extra);
                }
            )*
        };
    }

    unsupported_top_level_key! {
        the_project_name_is_reported: "name" => "name: shop\n",
        a_top_level_network_is_reported: "networks.backend" => "networks:\n  backend:\n",
        top_level_secrets_are_reported: "secrets" => "secrets:\n  db_password:\n    file: ./pw.txt\n",
        top_level_configs_are_reported: "configs" => "configs:\n  nginx:\n    file: ./nginx.conf\n",
        include_is_reported: "include" => "include: [other.yaml]\n",
        an_unknown_top_level_key_is_reported: "frobnicate" => "frobnicate: 1\n",
    }

    #[test]
    fn a_volume_driver_is_reported() {
        let report = report_of(&fixture("long-syntax.yaml"));
        assert!(
            report.contains("volume/appdata — driver_opts is not imported"),
            "{report}"
        );
    }

    #[test]
    fn extension_fields_and_version_are_ignored_silently() {
        let result = import(
            "version: \"3.8\"\nx-common: &c\n  image: app:1\nservices:\n  app:\n    <<: *c\n    x-note: hello\n    ports: [\"80\"]\n",
        );
        assert_eq!(result.report.warnings.len(), 0, "{}", result.report);
        assert_eq!(result.report.dropped.len(), 0, "{}", result.report);
    }

    // -- Detection -----------------------------------------------------------

    #[test]
    fn compose_is_recognised_by_its_services_key() {
        assert!(looks_like_compose(&fixture("wordpress.yaml")));
        assert!(looks_like_compose(&fixture("media-stack.yaml")));
    }

    #[test]
    fn kubernetes_and_toml_are_not_compose() {
        assert!(!looks_like_compose(
            "apiVersion: v1\nkind: Service\nmetadata:\n  name: services\nservices:\n"
        ));
        assert!(!looks_like_compose("[app.web]\nimage = \"nginx\"\n"));
    }

    #[test]
    fn a_file_without_services_is_an_error() {
        assert!(import_compose("volumes: {}\n", Path::new(STACK_DIR)).is_err());
    }

    // -- Small parsers -------------------------------------------------------

    #[test]
    fn compose_durations_parse_like_go_durations() {
        assert_eq!(
            parse_compose_duration("1m30s"),
            Some(Duration::from_secs(90))
        );
        assert_eq!(
            parse_compose_duration("500ms"),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            parse_compose_duration("1h"),
            Some(Duration::from_secs(3600))
        );
        assert_eq!(
            parse_compose_duration("1.5s"),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(parse_compose_duration("10"), None);
        assert_eq!(parse_compose_duration(""), None);
    }

    #[test]
    fn short_ports_parse_with_and_without_a_host_part() {
        let parse = |text: &str| parse_port(&Value::String(text.to_string())).unwrap();
        assert_eq!(parse("80").published, None);
        assert_eq!(parse("8080:80").published.as_deref(), Some("8080"));
        assert_eq!(
            parse("127.0.0.1:8080:80").published.as_deref(),
            Some("8080")
        );
        assert_eq!(parse("127.0.0.1::80").published, None);
        assert!(parse("53:53/udp").udp);
        assert!(parse_port(&Value::String("8000-8010:8000-8010".to_string())).is_err());
    }
}
