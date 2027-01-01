//! `relish cluster export` and `relish cluster import` (#2108).
//!
//! The export writes a cluster's configuration as the TOML `relish apply`
//! takes, one file per namespace, plus a `manifest.toml` holding the
//! export's own format version and what it left out. The import reads that
//! directory back and applies it to another cluster, usually a fresh one on
//! a release whose cluster formats changed. It's a logical export, not a
//! migration: nothing here reads or writes Raft state, so a `protocol` or
//! `state` bump (`src/compatibility.rs`) doesn't touch it. [`EXPORT_FORMAT`]
//! is the one version this code checks.
//!
//! Secrets travel sealed to an age key the operator holds (maintainer, 6
//! December 2026). The old cluster seals them; the import opens them with
//! the operator's private key and seals each one again to the new cluster's
//! key before it applies. Without a key the export leaves them out and
//! names each one.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use age::secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};

use crate::bun::cluster_export::{ClusterExport, LeftOutKind};
use crate::config::{Config, EnvValue, NamespaceSpec};
use crate::sesame::secret::{SecretError, decrypt_secret, encrypt_secret};

use super::RelishError;
use super::client::BunClient;

/// The export's own format version, in `manifest.toml`. It changes when
/// the layout or the manifest does, never because a cluster format did.
pub const EXPORT_FORMAT: u32 = 1;

/// The file naming the format version and what was left out.
pub const MANIFEST_FILE: &str = "manifest.toml";

/// Namespaces, permissions, policies and failover addresses: what the
/// import applies first.
pub const CLUSTER_FILE: &str = "cluster.toml";

/// The directory holding one directory per namespace.
pub const NAMESPACES_DIR: &str = "namespaces";

/// A namespace's apps, inside its directory.
pub const APPS_FILE: &str = "apps.toml";

/// A namespace's scheduled jobs, inside its directory. They're apart from
/// the apps because `relish apply` takes jobs and policies separately.
pub const JOBS_FILE: &str = "jobs.toml";

/// How long the import waits for a namespace's key that isn't ready. A key
/// normally commits with its namespace, and the leader catches up one that
/// didn't within seconds.
const NAMESPACE_KEY_WAIT: Duration = Duration::from_secs(60);

/// What went wrong exporting or importing.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    /// The export directory already holds something.
    #[error("{path} isn't empty: export into a new or empty directory")]
    DirectoryNotEmpty { path: PathBuf },
    /// A file couldn't be written.
    #[error("couldn't write {path}: {cause}")]
    Write {
        path: PathBuf,
        cause: std::io::Error,
    },
    /// A file couldn't be read.
    #[error("couldn't read {path}: {cause}")]
    Read {
        path: PathBuf,
        cause: std::io::Error,
    },
    /// The directory has no manifest.
    #[error("{path} has no {MANIFEST_FILE}, so it isn't a `relish cluster export` directory")]
    NoManifest { path: PathBuf },
    /// The export's format is one this `relish` doesn't read.
    #[error(
        "{path} is export format {found}, and this relish reads format {EXPORT_FORMAT}; \
         import it with a relish that reads format {found}"
    )]
    UnknownFormat { path: PathBuf, found: i64 },
    /// A file isn't the TOML it should be.
    #[error("{path}: {cause}")]
    Parse { path: PathBuf, cause: String },
    /// The export couldn't be written as TOML.
    #[error("couldn't write the export as TOML: {0}")]
    Serialise(toml::ser::Error),
    /// A namespace whose name can't be a directory name.
    #[error("namespace {0:?} can't be written as a directory name")]
    NamespaceName(String),
    /// The secrets are sealed and no key was given.
    #[error(
        "this export's secrets are sealed to {sealed_to}: pass the matching private key with --key"
    )]
    KeyNeeded { sealed_to: String },
    /// The export holds sealed values but its manifest names no key.
    #[error("{path} holds sealed secrets, but {MANIFEST_FILE} names no key they're sealed to")]
    UnexpectedSecrets { path: PathBuf },
    /// The key file holds no age identity.
    #[error("{path} holds no age secret key (a line starting AGE-SECRET-KEY-1)")]
    NotAKey { path: PathBuf },
    /// The key isn't the one the export was sealed to.
    #[error(
        "wrong key: {path} is the private key of {found}, but this export's secrets are \
         sealed to {sealed_to}"
    )]
    WrongKey {
        path: PathBuf,
        found: String,
        sealed_to: String,
    },
    /// A sealed value didn't open with the right key.
    #[error("couldn't open {item} with the key: {cause}")]
    Open { item: String, cause: SecretError },
    /// A value couldn't be sealed to its namespace's key on the new cluster.
    #[error("couldn't seal {item} to its namespace's key: {cause}")]
    Seal { item: String, cause: SecretError },
    /// A namespace never got its secret key.
    #[error(
        "namespace {namespace} has no secret key after {} s; \
         check `relish wtf` and run the import again",
        NAMESPACE_KEY_WAIT.as_secs()
    )]
    NamespaceKeyMissing { namespace: String },
    /// The key file to create already exists.
    #[error(
        "{path} already exists (refusing to overwrite a key): pass another --out, or keep \
         using that key, whose public key is on its `# public key:` line"
    )]
    KeyExists { path: PathBuf },
}

crate::error_chain::cause_from!(ExportError::Serialise(toml::ser::Error),);

/// One file of an export, its path relative to the export directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportFile {
    /// Where it goes, relative to the export directory.
    pub path: PathBuf,
    /// What it holds.
    pub contents: String,
}

/// `manifest.toml`: the format version, how secrets travelled and what was
/// left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportManifest {
    /// [`EXPORT_FORMAT`] when this relish wrote it.
    pub format: u32,
    /// The `relish` that wrote it.
    pub written_by: String,
    /// The age public key the secrets are sealed to; absent when they were
    /// left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_to: Option<String>,
    /// What the export left out.
    #[serde(default)]
    pub left_out: Vec<LeftOutEntry>,
}

/// One kind of thing left out, as `manifest.toml` and the report list it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeftOutEntry {
    /// What was left out.
    pub kind: LeftOutKind,
    /// Why, in a line.
    pub reason: String,
    /// Which ones, when the kind has items.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}

/// The files an export of `export` is made of, in the order they're
/// written. Every file but the manifest is one `relish apply` takes.
pub fn layout(export: &ClusterExport) -> Result<Vec<ExportFile>, ExportError> {
    let manifest = ExportManifest {
        format: EXPORT_FORMAT,
        written_by: format!("relish {}", env!("CARGO_PKG_VERSION")),
        sealed_to: export.sealed_to.clone(),
        left_out: export
            .left_out
            .iter()
            .map(|entry| LeftOutEntry {
                kind: entry.kind,
                reason: entry.kind.reason().to_string(),
                items: entry.items.clone(),
            })
            .collect(),
    };
    let mut files = vec![ExportFile {
        path: PathBuf::from(MANIFEST_FILE),
        contents: format!(
            "# Written by `relish cluster export`. Import the directory with\n\
             # `relish cluster import`; the format is the export's own, not the\n\
             # cluster's.\n\n{}",
            toml::to_string_pretty(&manifest)?
        ),
    }];

    let cluster = Config {
        namespace: export.namespaces.clone(),
        permission: export.permissions.clone(),
        policy: export.policies.clone(),
        address: export.addresses.clone(),
        ..Config::default()
    };
    if cluster != Config::default() {
        files.push(config_file(PathBuf::from(CLUSTER_FILE), &cluster, export)?);
    }

    let namespaces: std::collections::BTreeSet<&String> =
        export.apps.keys().chain(export.jobs.keys()).collect();
    for namespace in namespaces {
        if !crate::config::valid_workload_label(namespace) {
            return Err(ExportError::NamespaceName(namespace.clone()));
        }
        let directory = Path::new(NAMESPACES_DIR).join(namespace);
        if let Some(apps) = export.apps.get(namespace).filter(|apps| !apps.is_empty()) {
            let config = Config {
                app: apps.clone(),
                ..Config::default()
            };
            files.push(config_file(directory.join(APPS_FILE), &config, export)?);
        }
        if let Some(jobs) = export.jobs.get(namespace).filter(|jobs| !jobs.is_empty()) {
            let config = Config {
                job: jobs.clone(),
                ..Config::default()
            };
            files.push(config_file(directory.join(JOBS_FILE), &config, export)?);
        }
    }
    Ok(files)
}

/// One `relish apply` file, with a header saying where it came from and,
/// when it holds sealed values, why `relish apply` alone won't do.
fn config_file(
    path: PathBuf,
    config: &Config,
    export: &ClusterExport,
) -> Result<ExportFile, ExportError> {
    let mut header = String::from("# Written by `relish cluster export`.\n");
    if let Some(sealed_to) = &export.sealed_to
        && count_secrets(config) > 0
    {
        header.push_str(&format!(
            "# Its secrets are sealed to {sealed_to}, not to a cluster: load it with\n\
             # `relish cluster import --key`, which seals them to the new cluster.\n"
        ));
    }
    Ok(ExportFile {
        path,
        contents: format!("{header}\n{}", toml::to_string_pretty(config)?),
    })
}

/// Write `files` into `directory`, which must be empty or not exist yet.
pub fn write_export(directory: &Path, files: &[ExportFile]) -> Result<(), ExportError> {
    let not_empty = std::fs::read_dir(directory)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false);
    if not_empty {
        return Err(ExportError::DirectoryNotEmpty {
            path: directory.to_path_buf(),
        });
    }
    for file in files {
        let path = directory.join(&file.path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|cause| ExportError::Write {
                path: parent.to_path_buf(),
                cause,
            })?;
        }
        std::fs::write(&path, &file.contents).map_err(|cause| ExportError::Write {
            path: path.clone(),
            cause,
        })?;
    }
    Ok(())
}

/// An export read back from its directory.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedExport {
    /// Its manifest.
    pub manifest: ExportManifest,
    /// `cluster.toml`: namespaces, permissions, policies and failover
    /// addresses.
    pub cluster: Config,
    /// Each namespace's apps and jobs, by namespace name.
    pub namespaces: BTreeMap<String, NamespaceFiles>,
}

/// One namespace's files.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NamespaceFiles {
    /// `apps.toml`.
    pub apps: Config,
    /// `jobs.toml`.
    pub jobs: Config,
}

/// Read an export directory, refusing a format version this relish
/// doesn't know before it parses anything else.
pub fn read_export(directory: &Path) -> Result<LoadedExport, ExportError> {
    let manifest_path = directory.join(MANIFEST_FILE);
    if !manifest_path.is_file() {
        return Err(ExportError::NoManifest {
            path: directory.to_path_buf(),
        });
    }
    let text = read_file(&manifest_path)?;
    let parse_error = |cause: String| ExportError::Parse {
        path: manifest_path.clone(),
        cause,
    };
    let raw: toml::Table = toml::from_str(&text).map_err(|e| parse_error(e.to_string()))?;
    let found = raw
        .get("format")
        .and_then(toml::Value::as_integer)
        .ok_or_else(|| parse_error("no integer `format`".to_string()))?;
    if found != i64::from(EXPORT_FORMAT) {
        return Err(ExportError::UnknownFormat {
            path: directory.to_path_buf(),
            found,
        });
    }
    let manifest: ExportManifest = toml::from_str(&text).map_err(|e| parse_error(e.to_string()))?;

    let cluster = read_cluster_config(&directory.join(CLUSTER_FILE))?.unwrap_or_default();
    let mut namespaces = BTreeMap::new();
    let namespaces_dir = directory.join(NAMESPACES_DIR);
    if namespaces_dir.is_dir() {
        let entries = std::fs::read_dir(&namespaces_dir).map_err(|cause| ExportError::Read {
            path: namespaces_dir.clone(),
            cause,
        })?;
        for entry in entries {
            let entry = entry.map_err(|cause| ExportError::Read {
                path: namespaces_dir.clone(),
                cause,
            })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !entry.path().is_dir() {
                continue;
            }
            let files = NamespaceFiles {
                apps: read_config(&entry.path().join(APPS_FILE))?.unwrap_or_default(),
                jobs: read_config(&entry.path().join(JOBS_FILE))?.unwrap_or_default(),
            };
            namespaces.insert(name, files);
        }
    }
    let loaded = LoadedExport {
        manifest,
        cluster,
        namespaces,
    };
    if loaded.manifest.sealed_to.is_none()
        && let Some((namespace, _)) = loaded
            .namespaces
            .iter()
            .find(|(_, files)| count_secrets(&files.apps) + count_secrets(&files.jobs) > 0)
    {
        return Err(ExportError::UnexpectedSecrets {
            path: namespaces_dir.join(namespace),
        });
    }
    Ok(loaded)
}

fn read_file(path: &Path) -> Result<String, ExportError> {
    std::fs::read_to_string(path).map_err(|cause| ExportError::Read {
        path: path.to_path_buf(),
        cause,
    })
}

/// Read `cluster.toml`, leaving out the `secret_key` line an export from
/// 0.4.2 or earlier wrote in every `[namespace.X]`.
///
/// The export is what carries a cluster across a format change, so this
/// `relish` has to read the ones older releases wrote. The setting chose
/// between the cluster's key and a key of the namespace's own; every
/// namespace has its own now (#3409), so the line has nothing left to say.
fn read_cluster_config(path: &Path) -> Result<Option<Config>, ExportError> {
    if !path.is_file() {
        return Ok(None);
    }
    let parse_error = |cause: String| ExportError::Parse {
        path: path.to_path_buf(),
        cause,
    };
    let mut raw: toml::Table =
        toml::from_str(&read_file(path)?).map_err(|error| parse_error(error.to_string()))?;
    if let Some(toml::Value::Table(namespaces)) = raw.get_mut("namespace") {
        for (_, namespace) in namespaces.iter_mut() {
            if let toml::Value::Table(namespace) = namespace {
                namespace.remove("secret_key");
            }
        }
    }
    let text = toml::to_string(&raw).map_err(|error| parse_error(error.to_string()))?;
    Config::parse(&text)
        .map(Some)
        .map_err(|cause| parse_error(cause.to_string()))
}

fn read_config(path: &Path) -> Result<Option<Config>, ExportError> {
    if !path.is_file() {
        return Ok(None);
    }
    let text = read_file(path)?;
    Config::parse(&text)
        .map(Some)
        .map_err(|cause| ExportError::Parse {
            path: path.to_path_buf(),
            cause: cause.to_string(),
        })
}

/// Every sealed value in `config`, as a label naming it and the value.
fn secrets_mut(config: &mut Config) -> Vec<(String, &mut EnvValue)> {
    fn sealed(env: &mut BTreeMap<String, EnvValue>) -> Vec<(String, &mut EnvValue)> {
        env.iter_mut()
            .filter(|(_, value)| value.is_encrypted())
            .map(|(key, value)| (key.clone(), value))
            .collect()
    }
    let mut found = Vec::new();
    for (name, spec) in &mut config.app {
        let label = format!("app {name}");
        for (key, value) in sealed(&mut spec.env) {
            found.push((format!("{label} env.{key}"), value));
        }
        for (index, init) in spec.init.iter_mut().enumerate() {
            for (key, value) in sealed(&mut init.env) {
                found.push((format!("{label} init.{index}.env.{key}"), value));
            }
        }
        for sidecar in &mut spec.sidecar {
            let sidecar_name = sidecar.name.clone();
            for (key, value) in sealed(&mut sidecar.env) {
                found.push((format!("{label} sidecar.{sidecar_name}.env.{key}"), value));
            }
        }
    }
    for (name, spec) in &mut config.job {
        for (key, value) in sealed(&mut spec.env) {
            found.push((format!("job {name} env.{key}"), value));
        }
    }
    found
}

/// How many sealed values `config` holds.
fn count_secrets(config: &Config) -> usize {
    secrets_mut(&mut config.clone()).len()
}

/// Read an age identity file: `relish secret keygen`'s or `age-keygen`'s.
pub fn read_key(path: &Path) -> Result<age::x25519::Identity, ExportError> {
    let text = read_file(path)?;
    text.lines()
        .map(str::trim)
        .find(|line| line.starts_with("AGE-SECRET-KEY-1"))
        .and_then(|line| line.parse::<age::x25519::Identity>().ok())
        .ok_or_else(|| ExportError::NotAKey {
            path: path.to_path_buf(),
        })
}

/// Check that `key` is the one the export's secrets are sealed to, and
/// that every sealed value opens with it, before anything is applied.
/// `None` when the export carries no secrets.
pub fn check_key(
    loaded: &LoadedExport,
    key: Option<&Path>,
) -> Result<Option<age::x25519::Identity>, ExportError> {
    let Some(sealed_to) = &loaded.manifest.sealed_to else {
        return Ok(None);
    };
    let Some(path) = key else {
        return Err(ExportError::KeyNeeded {
            sealed_to: sealed_to.clone(),
        });
    };
    let identity = read_key(path)?;
    let found = identity.to_public().to_string();
    if &found != sealed_to {
        return Err(ExportError::WrongKey {
            path: path.to_path_buf(),
            found,
            sealed_to: sealed_to.clone(),
        });
    }
    for (namespace, files) in &loaded.namespaces {
        for mut config in [files.apps.clone(), files.jobs.clone()] {
            for (item, value) in secrets_mut(&mut config) {
                decrypt_secret(value.as_str(), &identity).map_err(|cause| ExportError::Open {
                    item: format!("{namespace}/{item}"),
                    cause,
                })?;
            }
        }
    }
    Ok(Some(identity))
}

/// Open each of `config`'s sealed values with `identity` and seal it to
/// `public_key`, the new cluster's. Returns how many it sealed.
pub fn reseal(
    config: &mut Config,
    identity: &age::x25519::Identity,
    public_key: &str,
) -> Result<usize, ExportError> {
    let mut count = 0;
    for (item, value) in secrets_mut(config) {
        let plaintext =
            decrypt_secret(value.as_str(), identity).map_err(|cause| ExportError::Open {
                item: item.clone(),
                cause,
            })?;
        let sealed = encrypt_secret(&plaintext, public_key)
            .map_err(|cause| ExportError::Seal { item, cause })?;
        *value = EnvValue::Encrypted(sealed);
        count += 1;
    }
    Ok(count)
}

/// What `relish cluster export` did.
#[derive(Debug, Clone, Serialize)]
pub struct ExportReport {
    /// Where it wrote the export.
    pub directory: PathBuf,
    /// The export's format version.
    pub format: u32,
    /// The files it wrote, relative to `directory`.
    pub files: Vec<PathBuf>,
    /// How many of each kind went in.
    pub exported: Counts,
    /// The key the secrets are sealed to, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sealed_to: Option<String>,
    /// How many secrets are sealed to it.
    pub sealed_secrets: usize,
    /// What was left out.
    pub left_out: Vec<LeftOutEntry>,
}

/// How many of each kind an export or import holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub namespaces: usize,
    pub permissions: usize,
    pub policies: usize,
    pub addresses: usize,
    pub apps: usize,
    pub jobs: usize,
}

impl Counts {
    fn add(&mut self, config: &Config) {
        self.namespaces += config.namespace.len();
        self.permissions += config.permission.len();
        self.policies += config.policy.len();
        self.addresses += config.address.len();
        self.apps += config.app.len();
        self.jobs += config.job.len();
    }
}

impl fmt::Display for Counts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let plural = |count: usize, one: &str, many: &str| {
            format!("{count} {}", if count == 1 { one } else { many })
        };
        write!(
            f,
            "{}, {}, {}, {}, {} and {}",
            plural(self.apps, "app", "apps"),
            plural(self.jobs, "scheduled job", "scheduled jobs"),
            plural(self.namespaces, "namespace", "namespaces"),
            plural(self.permissions, "permission", "permissions"),
            plural(self.policies, "policy", "policies"),
            plural(self.addresses, "address", "addresses"),
        )
    }
}

fn write_left_out(
    f: &mut fmt::Formatter<'_>,
    heading: &str,
    left_out: &[LeftOutEntry],
) -> fmt::Result {
    if left_out.is_empty() {
        return Ok(());
    }
    writeln!(f, "{heading}")?;
    for entry in left_out {
        writeln!(f, "  {}", entry.reason)?;
        for item in &entry.items {
            writeln!(f, "    {item}")?;
        }
    }
    Ok(())
}

impl fmt::Display for ExportReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "exported {} to {} (export format {})",
            self.exported,
            self.directory.display(),
            self.format
        )?;
        let dropped = self
            .left_out
            .iter()
            .filter(|entry| entry.kind == LeftOutKind::Secret)
            .map(|entry| entry.items.len())
            .sum::<usize>();
        match &self.sealed_to {
            Some(key) => writeln!(f, "secrets: {} sealed to {key}", self.sealed_secrets)?,
            None if dropped > 0 => writeln!(
                f,
                "secrets: {dropped} left out (no --seal-to); to carry them, make a key with \
                 `relish secret keygen --out FILE` and export again with --seal-to and the \
                 public key it prints"
            )?,
            None => writeln!(f, "secrets: none written (no --seal-to)")?,
        }
        write_left_out(f, "left out:", &self.left_out)?;
        let key = if self.sealed_to.is_some() {
            " --key FILE"
        } else {
            ""
        };
        writeln!(
            f,
            "import it with: relish cluster import {}{key}",
            self.directory.display()
        )
    }
}

/// The report for an export of `export` written as `files` to `directory`.
pub fn export_report(
    directory: &Path,
    export: &ClusterExport,
    files: &[ExportFile],
) -> ExportReport {
    let mut exported = Counts {
        namespaces: export.namespaces.len(),
        permissions: export.permissions.len(),
        policies: export.policies.len(),
        addresses: export.addresses.len(),
        ..Counts::default()
    };
    let mut sealed_secrets = 0;
    for apps in export.apps.values() {
        let config = Config {
            app: apps.clone(),
            ..Config::default()
        };
        exported.apps += apps.len();
        sealed_secrets += count_secrets(&config);
    }
    for jobs in export.jobs.values() {
        let config = Config {
            job: jobs.clone(),
            ..Config::default()
        };
        exported.jobs += jobs.len();
        sealed_secrets += count_secrets(&config);
    }
    ExportReport {
        directory: directory.to_path_buf(),
        format: EXPORT_FORMAT,
        files: files.iter().map(|file| file.path.clone()).collect(),
        exported,
        sealed_to: export.sealed_to.clone(),
        sealed_secrets,
        left_out: export
            .left_out
            .iter()
            .map(|entry| LeftOutEntry {
                kind: entry.kind,
                reason: entry.kind.reason().to_string(),
                items: entry.items.clone(),
            })
            .collect(),
    }
}

/// Export the cluster `client` talks to into `directory`. Reads only.
pub async fn export(
    client: &BunClient,
    directory: &Path,
    seal_to: Option<&str>,
) -> Result<ExportReport, RelishError> {
    if let Some(key) = seal_to {
        check_seal_to(key)?;
    }
    let export = client.cluster_export(seal_to).await?;
    let files = layout(&export)?;
    // BLOCKING-OK: relish CLI: a one-shot write of a few small files once the cluster has answered
    write_export(directory, &files)?;
    Ok(export_report(directory, &export, &files))
}

/// Refuse a `--seal-to` that isn't an age public key, saying where the
/// public key is when it's given the key file or its comment line instead.
fn check_seal_to(key: &str) -> Result<(), RelishError> {
    if crate::sesame::age_classic::parse_recipient(key).is_ok() {
        return Ok(());
    }
    let hint = if key.starts_with("# public key:") {
        "; pass only the age1… part of that line"
    } else if Path::new(key).is_file() {
        "; that's a file: pass the public key `relish secret keygen` printed, which is also \
         on the file's `# public key:` line"
    } else {
        ""
    };
    Err(RelishError::InvalidFlag {
        flag: "seal-to".to_string(),
        reason: format!("{key:?} isn't an age public key (age1…){hint}"),
    })
}

/// What `relish cluster import` did.
#[derive(Debug, Clone, Serialize)]
pub struct ImportReport {
    /// The export it read.
    pub directory: PathBuf,
    /// How many of each kind it applied.
    pub imported: Counts,
    /// How many secrets it sealed to the new cluster's keys.
    pub secrets: usize,
    /// What the export had left out, from its manifest.
    pub left_out: Vec<LeftOutEntry>,
}

impl fmt::Display for ImportReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "imported {} from {}",
            self.imported,
            self.directory.display()
        )?;
        writeln!(f, "secrets: {} sealed to this cluster's keys", self.secrets)?;
        write_left_out(
            f,
            "the export didn't carry these; recreate what you need:",
            &self.left_out,
        )
    }
}

/// Apply the export in `directory` to the cluster `client` talks to:
/// `cluster.toml` first, then each namespace's apps and jobs. A wrong or
/// missing key is refused before anything is applied.
pub async fn import(
    client: &BunClient,
    directory: &Path,
    key: Option<&Path>,
) -> Result<ImportReport, RelishError> {
    // BLOCKING-OK: relish CLI: a one-shot read of a few small files before anything is applied
    let loaded = read_export(directory)?;
    // BLOCKING-OK: relish CLI: a one-shot read of the key file before anything is applied
    let identity = check_key(&loaded, key)?;
    let mut imported = Counts::default();
    let mut secrets = 0;

    if loaded.cluster != Config::default() {
        client.apply(&loaded.cluster).await?;
        imported.add(&loaded.cluster);
    }
    for (namespace, files) in &loaded.namespaces {
        for config in [&files.apps, &files.jobs] {
            if *config == Config::default() {
                continue;
            }
            let mut config = config.clone();
            if let Some(identity) = &identity
                && count_secrets(&config) > 0
            {
                let (public_key, declared) = namespace_key_for(client, namespace).await?;
                imported.namespaces += usize::from(declared);
                secrets += reseal(&mut config, identity, &public_key)?;
            }
            client.apply(&config).await?;
            imported.add(&config);
        }
    }
    Ok(ImportReport {
        directory: directory.to_path_buf(),
        imported,
        secrets,
        left_out: loaded.manifest.left_out,
    })
}

/// The key the new cluster opens `namespace`'s values with: the
/// namespace's own, never the cluster's. Also says whether the import had
/// to declare the namespace to get it.
///
/// A namespace has its key from the first write that names it. One the
/// export never declared (its apps just said `namespace = "x"`) doesn't
/// exist on the new cluster until its apps are applied, and they can't be
/// applied before their values are sealed. So the import declares it, with
/// an empty `[namespace.x]`, which sets no quota.
async fn namespace_key_for(
    client: &BunClient,
    namespace: &str,
) -> Result<(String, bool), RelishError> {
    let deadline = tokio::time::Instant::now() + NAMESPACE_KEY_WAIT;
    let mut declared = false;
    loop {
        match client.secret_public_key(Some(namespace)).await {
            Ok(key) => return Ok((key.public_key, declared)),
            Err(RelishError::ApiError { status: 404, .. }) if !declared => {
                let mut declaration = Config::default();
                declaration
                    .namespace
                    .insert(namespace.to_string(), NamespaceSpec::default());
                client.apply(&declaration).await?;
                declared = true;
            }
            // 503: the key isn't ready. 404 after declaring: the node
            // asked hasn't caught up with the apply.
            Err(RelishError::ApiError {
                status: 404 | 503, ..
            }) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(RelishError::ApiError {
                status: 404 | 503, ..
            }) => {
                return Err(ExportError::NamespaceKeyMissing {
                    namespace: namespace.to_string(),
                }
                .into());
            }
            Err(error) => return Err(error),
        }
    }
}

/// What `relish secret keygen` wrote.
#[derive(Debug, Clone, Serialize)]
pub struct KeygenReport {
    /// The private key's file.
    pub path: PathBuf,
    /// Its public key, for `--seal-to`.
    pub public_key: String,
}

impl fmt::Display for KeygenReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "wrote a private key to {}", self.path.display())?;
        writeln!(f, "public key: {}", self.public_key)?;
        writeln!(
            f,
            "pass the public key to `relish cluster export --seal-to`, and the file to \
             `relish cluster import --key`; keep the file out of the export's directory and \
             out of git"
        )
    }
}

/// Write a new age identity to `path`, readable by its owner only, in the
/// format `age-keygen` writes. Refuses to overwrite a file.
pub fn keygen(path: &Path) -> Result<KeygenReport, ExportError> {
    let identity = crate::sesame::age_classic::generate_identity();
    let public_key = identity.to_public().to_string();
    let contents = format!(
        "# public key: {public_key}\n{}\n",
        identity.to_string().expose_secret()
    );
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|cause| {
        if cause.kind() == std::io::ErrorKind::AlreadyExists {
            ExportError::KeyExists {
                path: path.to_path_buf(),
            }
        } else {
            ExportError::Write {
                path: path.to_path_buf(),
                cause,
            }
        }
    })?;
    file.write_all(contents.as_bytes())
        .map_err(|cause| ExportError::Write {
            path: path.to_path_buf(),
            cause,
        })?;
    Ok(KeygenReport {
        path: path.to_path_buf(),
        public_key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bun::cluster_export::LeftOut;

    fn sample_export() -> ClusterExport {
        let config = Config::parse(
            "[namespace.prod]\ncpu = '8000m'\nmax_apps = 10\n\
             [permission.deployers]\nactions = ['deploy']\nnamespaces = ['prod']\n\
             [policy.no-latest]\ndeny = \"app.image.endsWith(':latest')\"\nmessage = 'pin it'\n\
             [app.web]\nimage = 'web:v1'\nnamespace = 'prod'\n\
             [address.front]\nnetwork = '192.168.1.50/24'\nserves = 'ingress'\n\
             [job.nightly]\nimage = 'report:v1'\nschedule = '0 3 * * *'\nnamespace = 'prod'\n",
        )
        .unwrap();
        let mut export = ClusterExport {
            namespaces: config.namespace,
            permissions: config.permission,
            policies: config.policy,
            addresses: config.address,
            ..ClusterExport::default()
        };
        export.apps.insert("prod".into(), config.app);
        let mut web = Config::parse("[app.web]\nimage = 'web:v2'\n").unwrap().app;
        web.get_mut("web").unwrap().namespace = Some("default".into());
        export.apps.insert("default".into(), web);
        export.jobs.insert("prod".into(), config.job);
        export.left_out = vec![
            LeftOut {
                kind: LeftOutKind::Secret,
                items: vec!["app prod/web env.DB_PASSWORD".into()],
            },
            LeftOut {
                kind: LeftOutKind::Tokens,
                items: Vec::new(),
            },
        ];
        export
    }

    fn paths(files: &[ExportFile]) -> Vec<String> {
        files
            .iter()
            .map(|file| file.path.display().to_string())
            .collect()
    }

    #[test]
    fn the_layout_is_a_manifest_a_cluster_file_and_one_directory_per_namespace() {
        let files = layout(&sample_export()).unwrap();
        assert_eq!(
            paths(&files),
            [
                "manifest.toml",
                "cluster.toml",
                "namespaces/default/apps.toml",
                "namespaces/prod/apps.toml",
                "namespaces/prod/jobs.toml",
            ]
        );
    }

    #[test]
    fn every_file_but_the_manifest_is_one_relish_apply_takes() {
        for file in layout(&sample_export()).unwrap().iter().skip(1) {
            let config = Config::parse(&file.contents)
                .unwrap_or_else(|e| panic!("{}: {e}", file.path.display()));
            config.validate_intrinsic().unwrap();
        }
    }

    #[test]
    fn two_namespaces_may_each_have_an_app_of_the_same_name() {
        let files = layout(&sample_export()).unwrap();
        let default = Config::parse(&files[2].contents).unwrap();
        let prod = Config::parse(&files[3].contents).unwrap();
        assert_eq!(default.app["web"].image.as_deref(), Some("web:v2"));
        assert_eq!(prod.app["web"].image.as_deref(), Some("web:v1"));
    }

    #[test]
    fn the_manifest_carries_the_format_version_and_what_was_left_out() {
        let files = layout(&sample_export()).unwrap();
        let manifest: ExportManifest = toml::from_str(&files[0].contents).unwrap();
        assert_eq!(manifest.format, EXPORT_FORMAT);
        assert_eq!(EXPORT_FORMAT, 1);
        assert_eq!(manifest.sealed_to, None);
        assert_eq!(manifest.left_out[0].kind, LeftOutKind::Secret);
        assert_eq!(manifest.left_out[0].items, ["app prod/web env.DB_PASSWORD"]);
        assert_eq!(manifest.left_out[1].reason, LeftOutKind::Tokens.reason());
    }

    #[test]
    fn an_empty_cluster_is_a_manifest_alone() {
        let files = layout(&ClusterExport::default()).unwrap();
        assert_eq!(paths(&files), ["manifest.toml"]);
    }

    #[test]
    fn a_namespace_that_cant_be_a_directory_is_refused() {
        let mut export = ClusterExport::default();
        export.apps.insert("../etc".into(), BTreeMap::new());
        assert!(matches!(
            layout(&export),
            Err(ExportError::NamespaceName(name)) if name == "../etc"
        ));
    }

    #[test]
    fn the_report_names_each_left_out_kind_and_item() {
        let export = sample_export();
        let files = layout(&export).unwrap();
        let report = export_report(Path::new("out"), &export, &files).to_string();
        assert!(
            report.starts_with(
                "exported 2 apps, 1 scheduled job, 1 namespace, 1 permission, 1 policy and \
                 1 address \
                 to out (export format 1)\n"
            ),
            "{report}"
        );
        // The sample has one secret and no key, so the report says how to
        // carry it rather than only that nothing was written.
        assert!(
            report.contains(
                "secrets: 1 left out (no --seal-to); to carry them, make a key with \
                 `relish secret keygen --out FILE` and export again with --seal-to"
            ),
            "{report}"
        );
        assert!(
            report.contains(&format!(
                "left out:\n  {}\n    app prod/web env.DB_PASSWORD\n  {}\n",
                LeftOutKind::Secret.reason(),
                LeftOutKind::Tokens.reason()
            )),
            "{report}"
        );
        assert!(report.ends_with("import it with: relish cluster import out\n"));
    }

    #[test]
    fn an_export_written_then_read_back_is_the_same_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let export = sample_export();
        write_export(directory.path(), &layout(&export).unwrap()).unwrap();
        let loaded = read_export(directory.path()).unwrap();
        assert_eq!(loaded.cluster.namespace, export.namespaces);
        assert_eq!(loaded.cluster.address, export.addresses);
        assert_eq!(loaded.namespaces["prod"].apps.app, export.apps["prod"]);
        assert_eq!(loaded.namespaces["prod"].jobs.job, export.jobs["prod"]);
        assert_eq!(
            loaded.namespaces["default"].apps.app,
            export.apps["default"]
        );
    }

    /// An export from 0.4.2 or earlier has `secret_key = true` or `false`
    /// in every namespace. It's how a cluster crosses to this release, so
    /// it still reads; the line is dropped, since every namespace has its
    /// own key now (#3409).
    #[test]
    fn an_export_from_before_every_namespace_had_a_key_still_reads() {
        let directory = tempfile::tempdir().unwrap();
        let export = sample_export();
        write_export(directory.path(), &layout(&export).unwrap()).unwrap();
        let cluster_file = directory.path().join(CLUSTER_FILE);
        let written = std::fs::read_to_string(&cluster_file).unwrap();
        assert!(written.contains("max_apps = 10\n"), "{written}");
        let older = written.replace("max_apps = 10\n", "max_apps = 10\nsecret_key = true\n");
        std::fs::write(&cluster_file, older).unwrap();

        let loaded = read_export(directory.path()).unwrap();

        assert_eq!(loaded.cluster.namespace, export.namespaces);
        assert_eq!(loaded.cluster.permission, export.permissions);
        assert_eq!(loaded.cluster.policy, export.policies);
        assert_eq!(loaded.cluster.address, export.addresses);
    }

    #[test]
    fn an_export_refuses_a_directory_that_isnt_empty() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("notes.txt"), "mine").unwrap();
        assert!(matches!(
            write_export(directory.path(), &layout(&sample_export()).unwrap()),
            Err(ExportError::DirectoryNotEmpty { .. })
        ));
    }

    #[test]
    fn an_unknown_format_is_refused_naming_both_versions() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(MANIFEST_FILE),
            "format = 2\nsomething_new = true\n",
        )
        .unwrap();
        let error = read_export(directory.path()).unwrap_err();
        assert!(matches!(error, ExportError::UnknownFormat { found: 2, .. }));
        let message = error.to_string();
        assert!(message.contains("export format 2"), "{message}");
        assert!(message.contains("reads format 1"), "{message}");
    }

    #[test]
    fn a_directory_without_a_manifest_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        assert!(matches!(
            read_export(directory.path()),
            Err(ExportError::NoManifest { .. })
        ));
    }

    const SECRET: &str = "correct-horse-battery-staple";

    fn sealed_export(operator: &age::x25519::Identity) -> ClusterExport {
        let mut export = sample_export();
        let sealed = encrypt_secret(SECRET, &operator.to_public().to_string()).unwrap();
        export
            .apps
            .get_mut("prod")
            .unwrap()
            .get_mut("web")
            .unwrap()
            .env
            .insert("DB_PASSWORD".into(), EnvValue::Encrypted(sealed));
        export.sealed_to = Some(operator.to_public().to_string());
        export
    }

    fn written(export: &ClusterExport) -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        write_export(directory.path(), &layout(export).unwrap()).unwrap();
        directory
    }

    #[test]
    fn a_file_with_sealed_values_says_to_import_it_rather_than_apply_it() {
        let operator = crate::sesame::age_classic::generate_identity();
        let files = layout(&sealed_export(&operator)).unwrap();
        assert!(files[3].contents.contains("relish cluster import --key"));
        assert!(!files[2].contents.contains("relish cluster import --key"));
        for file in &files {
            assert!(!file.contents.contains(SECRET), "{}", file.path.display());
        }
    }

    #[test]
    fn a_sealed_export_needs_the_key_and_refuses_the_wrong_one() {
        let operator = crate::sesame::age_classic::generate_identity();
        let directory = written(&sealed_export(&operator));
        let loaded = read_export(directory.path()).unwrap();
        assert!(matches!(
            check_key(&loaded, None),
            Err(ExportError::KeyNeeded { .. })
        ));

        let keys = tempfile::tempdir().unwrap();
        let wrong = keys.path().join("wrong.key");
        keygen(&wrong).unwrap();
        let Err(error) = check_key(&loaded, Some(&wrong)) else {
            panic!("the wrong key was accepted");
        };
        assert!(matches!(error, ExportError::WrongKey { .. }), "{error}");
        assert!(error.to_string().starts_with("wrong key: "), "{error}");
    }

    #[test]
    fn the_right_key_opens_every_value_and_reseals_it_to_the_new_cluster() {
        let operator = crate::sesame::age_classic::generate_identity();
        let directory = written(&sealed_export(&operator));
        let keys = tempfile::tempdir().unwrap();
        let key = keys.path().join("export.key");
        std::fs::write(
            &key,
            format!("# a comment\n{}\n", operator.to_string().expose_secret()),
        )
        .unwrap();
        let loaded = read_export(directory.path()).unwrap();
        let identity = check_key(&loaded, Some(&key)).unwrap().unwrap();

        let cluster = crate::sesame::age_classic::generate_identity();
        let mut apps = loaded.namespaces["prod"].apps.clone();
        let count = reseal(&mut apps, &identity, &cluster.to_public().to_string()).unwrap();
        assert_eq!(count, 1);
        let value = apps.app["web"].env["DB_PASSWORD"].as_str();
        assert_eq!(decrypt_secret(value, &cluster).unwrap(), SECRET);
    }

    #[test]
    fn sealed_values_with_no_key_in_the_manifest_are_refused() {
        let operator = crate::sesame::age_classic::generate_identity();
        let mut export = sealed_export(&operator);
        export.sealed_to = None;
        let directory = written(&export);
        assert!(matches!(
            read_export(directory.path()),
            Err(ExportError::UnexpectedSecrets { .. })
        ));
    }

    /// An operator's export key made by `relish secret keygen` on an age
    /// 0.11.5 build, and a value sealed to it then, must still open after
    /// the move to age 0.13 (#2568): the key outlives the build that made it.
    #[test]
    fn a_key_written_by_age_0_11_still_opens_what_was_sealed_to_it() {
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/age/0.11");
        let identity = read_key(&fixtures.join("operator-key.txt")).unwrap();
        let key_file = std::fs::read_to_string(fixtures.join("operator-key.txt")).unwrap();
        assert_eq!(
            key_file.lines().next().unwrap(),
            format!("# public key: {}", identity.to_public())
        );
        let sealed = std::fs::read_to_string(fixtures.join("secret-env.txt")).unwrap();
        assert_eq!(
            decrypt_secret(sealed.trim(), &identity).unwrap(),
            "fixture-secret-value"
        );
    }

    #[test]
    fn keygen_writes_a_key_read_key_reads_and_never_overwrites_one() {
        let keys = tempfile::tempdir().unwrap();
        let path = keys.path().join("export.key");
        let report = keygen(&path).unwrap();
        let identity = read_key(&path).unwrap();
        assert_eq!(identity.to_public().to_string(), report.public_key);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(matches!(keygen(&path), Err(ExportError::KeyExists { .. })));
    }

    #[test]
    fn keygen_says_where_each_half_of_the_key_goes() {
        let keys = tempfile::tempdir().unwrap();
        let path = keys.path().join("export.key");
        let report = keygen(&path).unwrap().to_string();
        assert!(report.contains("--seal-to"), "{report}");
        assert!(report.contains("relish cluster import --key"), "{report}");
        assert!(report.contains("out of git"), "{report}");
    }

    #[test]
    fn keygen_over_an_existing_key_says_what_to_do_instead() {
        let keys = tempfile::tempdir().unwrap();
        let path = keys.path().join("export.key");
        keygen(&path).unwrap();
        let error = keygen(&path).unwrap_err().to_string();
        assert!(error.contains("pass another --out"), "{error}");
        assert!(error.contains("`# public key:` line"), "{error}");
    }

    #[test]
    fn seal_to_given_the_key_file_says_to_pass_its_public_key() {
        let keys = tempfile::tempdir().unwrap();
        let path = keys.path().join("export.key");
        let public_key = keygen(&path).unwrap().public_key;
        assert!(check_seal_to(&public_key).is_ok());

        let error = check_seal_to(path.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains("that's a file"), "{error}");

        let first_line = format!("# public key: {public_key}");
        let error = check_seal_to(&first_line).unwrap_err().to_string();
        assert!(error.contains("pass only the age1… part"), "{error}");

        let error = check_seal_to("not-a-key").unwrap_err().to_string();
        assert!(
            error.ends_with("isn't an age public key (age1…)"),
            "{error}"
        );
    }

    #[test]
    fn the_import_report_heads_what_was_left_out_once() {
        let report = ImportReport {
            directory: PathBuf::from("out"),
            imported: Counts::default(),
            secrets: 0,
            left_out: vec![LeftOutEntry {
                kind: LeftOutKind::Tokens,
                reason: LeftOutKind::Tokens.reason().to_string(),
                items: Vec::new(),
            }],
        }
        .to_string();
        assert!(
            report.contains("recreate what you need:\n  API tokens"),
            "{report}"
        );
        assert!(!report.contains("left out:"), "{report}");
    }

    #[test]
    fn a_file_without_a_key_is_named() {
        let keys = tempfile::tempdir().unwrap();
        let path = keys.path().join("not-a.key");
        std::fs::write(&path, "age1notasecret\n").unwrap();
        assert!(matches!(read_key(&path), Err(ExportError::NotAKey { .. })));
    }
}
