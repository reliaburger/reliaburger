pub mod agent;
pub mod apply_build;
pub mod apply_wait;
pub mod apps_cmd;
pub mod audit_cmd;
pub mod bare_metal;
pub mod bench_cmd;
pub mod bench_jobs;
pub mod ca_cmd;
/// Relish CLI library.
///
/// Separates CLI logic from the binary so it can be tested as a library.
/// The binary (`src/bin/relish.rs`) handles argument parsing and exit codes;
/// this module handles everything else.
pub mod client;
pub mod cluster_export;
pub mod command_reference;
pub mod commands;
pub mod compile;
pub mod concept_budget;
pub mod council_view;
pub mod dashboard;
pub mod dev;
pub mod diff;
pub mod events_cmd;
pub mod exec_answer;
pub mod exec_session;
pub mod failing_checks;
pub mod fault;
pub mod fmt;
pub mod gym;
pub mod image;
pub mod inspect;
pub mod install;
#[cfg(feature = "kubernetes")]
#[allow(
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::single_match
)]
pub mod k8s_export;
#[cfg(feature = "kubernetes")]
#[allow(
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::single_match
)]
pub mod k8s_import;
// Compose import shares the Kubernetes importer's report, and `relish
// import` only exists with the `kubernetes` feature.
pub mod addresses_cmd;
#[cfg(feature = "kubernetes")]
pub mod compose_import;
pub mod drain_cmd;
pub mod lease_cmd;
pub mod local_context;
pub mod machines;
pub mod manifest;
pub mod manual;
pub mod mcp;
pub mod metrics_cmd;
pub mod move_cmd;
pub mod netboot;
pub(crate) mod node_choice;
pub mod nodes_cmd;
pub mod os;
pub mod output;
pub mod overrides;
pub mod path_cmd;
pub mod plan;
pub mod policy_cmd;
pub mod port_forward;
pub mod proposal_cmd;
pub mod quickstart;
pub mod reader;
pub mod readiness;
pub mod recover_guard;
pub mod rehearse;
pub mod released_cli;
pub mod set_aside;
pub mod setup;
pub mod source;
pub mod source_bundle;
pub mod status_cmd;
pub mod test_cmd;
mod tls;
pub mod tui;
pub mod uninstall;
pub mod unknown_command;
pub mod upgrade;
pub mod volumes_cmd;
pub mod wtf;
pub mod wtf_cmd;

pub use output::OutputFormat;
pub use plan::{ApplyPlan, PlanAction, PlanEntry};

use crate::config::ConfigError;

/// The result of a diagnostic-style command whose *exit code* carries meaning
/// beyond "did the tool itself error".
///
/// `relish test`, `wtf`, `bench` and `path` need to say three different
/// things a plain `Result<(), _>` cannot. An `Ok(())` collapses to exit 0 and
/// an `Err` to exit 1 — but "the suite ran and everything passed" and "the
/// suite ran and something failed" are both `Ok` as far as the *tool* is
/// concerned, and CI needs to tell them apart. So these commands return this
/// instead, and the binary maps it to a process exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandOutcome {
    /// Ran fine, found nothing wrong. Exit 0.
    Clean,
    /// Ran fine, but found failures the caller should act on. Exit 1.
    Problems,
    /// Ran fine, found only warnings. Exit 3: clap already uses 2 for a
    /// usage error, and a script must be able to tell the two apart.
    Warnings,
    /// Exit with this code: the code of the command `relish exec` ran, or
    /// the verdict of `relish status --check`, or an agent envelope's own.
    Exited(u8),
}

impl CommandOutcome {
    /// The process exit code this outcome maps to.
    pub fn exit_code(self) -> u8 {
        match self {
            CommandOutcome::Clean => 0,
            CommandOutcome::Problems => 1,
            CommandOutcome::Warnings => 3,
            CommandOutcome::Exited(code) => code,
        }
    }
}

/// A command that takes over the whole terminal (#1569).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullScreen {
    /// `relish` with no subcommand, or `relish tui`.
    Tui,
    /// The `relish manual` reader.
    Manual,
    /// The `relish source` browser.
    Source,
}

impl FullScreen {
    /// Refuse at once unless stdin and stdout are both a terminal: the TUI
    /// reads keys in raw mode and draws on an alternate screen, and with no
    /// terminal it fails with an ioctl error or waits for keys that never
    /// come.
    pub fn require_terminal(self) -> Result<(), RelishError> {
        use std::io::IsTerminal;
        self.check_terminal(std::io::stdin().is_terminal() && std::io::stdout().is_terminal())
    }

    fn check_terminal(self, interactive: bool) -> Result<(), RelishError> {
        if interactive {
            Ok(())
        } else {
            Err(RelishError::NoTerminal(self))
        }
    }

    /// How the command is named in a message.
    fn name(self) -> &'static str {
        match self {
            FullScreen::Tui => "the relish TUI",
            FullScreen::Manual => "relish manual",
            FullScreen::Source => "relish source",
        }
    }

    /// What to run instead from a shell with no terminal.
    fn instead(self) -> &'static str {
        match self {
            FullScreen::Tui => {
                "`relish agent guide` lists the commands that print plain output, such as `relish status`"
            }
            FullScreen::Manual => "`relish agent manual search` and `show` print it as Markdown",
            FullScreen::Source => "`relish agent source` searches and prints the source",
        }
    }
}

/// Why a connection to a Bun agent never carried a request. Each cause's
/// message ends with what to try, because "is it running?" was wrong for
/// most of them (#1567).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnreachableCause {
    /// The host name didn't resolve to an address.
    #[error(
        "the host name doesn't resolve; check the address in --endpoint, RELIABURGER_ENDPOINT or the current context"
    )]
    NameResolution,
    /// The host answered, and nothing listened on the port.
    #[error("connection refused; check that bun runs there and listens on that port")]
    Refused,
    /// The TLS handshake reached the server's certificate, and relish didn't
    /// trust it: an unknown CA, the wrong name, an expired certificate.
    #[error(
        "the server's certificate isn't trusted ({0}); pass the cluster CA with --ca-cert or RELIABURGER_CA_CERT"
    )]
    UntrustedCertificate(String),
    /// The TCP connection opened, and the TLS handshake failed for a reason
    /// other than the certificate.
    #[error("TLS handshake failed ({0}); check the endpoint is https and serves TLS")]
    Tls(String),
    /// Nothing answered before relish gave up.
    #[error(
        "no answer before the connect timeout; the host may be down, or a firewall may drop packets to that port"
    )]
    TimedOut,
    /// Anything else, as the network stack described it.
    #[error("{0}")]
    Other(String),
}

/// One of a context's endpoints that didn't accept a connection, and why
/// (#2241).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointAttempt {
    /// The API endpoint relish tried (`https://10.0.0.5:9117`).
    pub endpoint: String,
    /// Why it didn't answer.
    pub cause: UnreachableCause,
}

/// One line per endpoint tried, for [`RelishError::NoEndpointAnswered`].
fn attempt_lines(attempts: &[EndpointAttempt]) -> String {
    attempts
        .iter()
        .map(|attempt| format!("\n  {}: {}", attempt.endpoint, attempt.cause))
        .collect()
}

/// Errors from Relish CLI operations.
#[derive(Debug, thiserror::Error)]
pub enum RelishError {
    /// Configuration parse or validation failure.
    #[error(transparent)]
    Config(#[from] ConfigError),

    /// The embedded source bundle couldn't be read or extracted.
    #[error(transparent)]
    SourceBundle(#[from] source_bundle::SourceBundleError),

    /// JSON serialisation failure.
    #[error("failed to serialise JSON: {0}")]
    SerialiseJson(serde_json::Error),

    /// YAML serialisation failure.
    #[error("failed to serialise YAML: {0}")]
    SerialiseYaml(yaml_serde::Error),

    /// Command requires a running Bun agent.
    #[error("{command} requires a running Bun agent (not available in single-node mode yet)")]
    AgentRequired { command: String },

    /// No connection to the Bun agent carried the request: it names the
    /// endpoint relish dialled and why that failed (#1567).
    #[error("cannot reach the bun agent at {endpoint}: {cause}")]
    AgentUnreachable {
        /// The scheme, host and port relish dialled (`https://10.0.0.5:9117`).
        endpoint: String,
        /// What went wrong, with what to do about it.
        cause: UnreachableCause,
    },

    /// None of the current context's endpoints accepted a connection, so
    /// no node of the cluster was reachable from here (#2241).
    #[error(
        "cannot reach the cluster: none of the context's {} endpoints answered{}",
        .attempts.len(),
        attempt_lines(.attempts)
    )]
    NoEndpointAnswered {
        /// Every endpoint relish tried, in the order it tried them.
        attempts: Vec<EndpointAttempt>,
    },

    /// A full-screen command ran without a terminal (#1569).
    #[error("{} needs a terminal, and stdin or stdout isn't one; {}", .0.name(), .0.instead())]
    NoTerminal(FullScreen),

    /// A WebSocket connection or frame failed.
    #[error("websocket: {0}")]
    WebSocket(String),

    /// A command-line flag value could not be parsed.
    #[error("invalid --{flag} value: {reason}")]
    InvalidFlag { flag: String, reason: String },

    /// A positional argument (`TARGET`, `PORTS`) could not be parsed, or
    /// couldn't be used as given.
    #[error("invalid {argument}: {reason}")]
    InvalidArgument { argument: String, reason: String },

    /// An app or namespace name the cluster couldn't hold, refused before it
    /// goes into a request's path.
    #[error(
        "invalid {kind} name {name:?}: a name is a lowercase DNS label of 1–63 bytes, with letters or digits at both ends and only letters, digits or hyphens within"
    )]
    InvalidName {
        /// Whether it names an app or a namespace.
        kind: client::NameKind,
        /// The name as given.
        name: String,
    },

    /// `relish upgrade plan` couldn't see the live cluster, so it won't
    /// guess its shape (#1568).
    #[error(
        "can't plan an upgrade for a cluster relish couldn't see ({0}); fix that, or pass --cluster-size N to plan for a cluster of N nodes"
    )]
    UnseenCluster(Box<RelishError>),

    /// `relish apply` or `rollback` followed a deploy's progress for its
    /// whole deadline without the deploy finishing.
    #[error(
        "stopped following the deploy after {seconds} s; it may still be running on the agent (see relish status)"
    )]
    DeployStreamDeadline {
        /// The deadline, in seconds.
        seconds: u64,
    },

    /// A request to the agent timed out. The operation may still be running.
    #[error("request timed out (the operation may still be running on the agent)")]
    RequestTimeout,

    /// The current relish context needs a file that's gone, usually
    /// because its cluster's directory was deleted (#2162).
    #[error(
        "the relish context for {owner} can't be used: its CA certificate {} is gone. \
         If that cluster is gone too, remove {} so relish goes back to the local default, \
         or create a new cluster with `relish setup` or `relish machines claim --create`, \
         which replaces it. To reach another cluster meanwhile, pass --endpoint, --ca-cert \
         and --token (or RELIABURGER_ENDPOINT, RELIABURGER_CA_CERT and RELIABURGER_TOKEN)",
        .missing.display(),
        .context.display()
    )]
    ContextFileMissing {
        /// The context file.
        context: std::path::PathBuf,
        /// The cluster it's for.
        owner: String,
        /// The file it needs that no longer exists.
        missing: std::path::PathBuf,
    },

    /// relish couldn't set up its connection to the cluster, so it sent
    /// nothing: an unreadable CA certificate, say.
    #[error("{0}")]
    ClientConfig(String),

    /// The API returned an error.
    #[error("API error (status {status}): {body}")]
    ApiError { status: u16, body: String },

    /// An image build ran and failed.
    #[error("build failed: {reason}")]
    BuildFailed {
        /// The last of what the build printed, or why the node gave up.
        reason: String,
    },

    /// `relish drain` stopped waiting with work left on the node: its
    /// timeout passed, or only workloads that can't move remain (#656).
    /// The node stays cordoned.
    #[error("{node} isn't drained: {left}")]
    DrainUnfinished {
        /// The node.
        node: String,
        /// What's left, in words.
        left: String,
    },

    /// A `relish port-forward` ended because its instance stopped or was
    /// replaced.
    #[error("the forward has closed: {reason}")]
    PortForwardClosed { reason: String },

    /// `relish test --chaos` refused to touch the cluster: a policy that
    /// doesn't allow it, a cluster that can't take it, or a run nobody
    /// confirmed. It never reached the API, so it has no status (#2604).
    #[error("{0}")]
    ChaosRefused(crate::testkit::chaos::RefusalReason),

    /// `relish test` couldn't start a run with these settings.
    #[error("{0}")]
    TestRun(crate::testkit::runner::RunError),

    /// The cluster's policies refused the apply, or would (#1117).
    #[error("the cluster's policies refuse this apply:\n  {}", denials.join("\n  "))]
    PolicyDenied {
        /// One line per denial, naming the policy and the app.
        denials: Vec<String>,
    },

    /// Explicit refusal from the live scheduler's capacity admission check.
    #[error("scheduler refused placement: {0}")]
    SchedulingRejected(crate::meat::scheduler::ScheduleError),

    /// File already exists (init refuses to overwrite).
    #[error("{path} already exists (refusing to overwrite)")]
    FileExists { path: String },

    /// Lima (limactl) not found in PATH.
    #[error(
        "limactl not found — install Lima: brew install lima (macOS) or see https://lima-vm.io"
    )]
    LimaNotFound,

    /// Lima command failed.
    #[error("lima error ({command}): {stderr}")]
    LimaError { command: String, stderr: String },

    /// Dev cluster not found.
    #[error("dev cluster {name:?} not found — run `relish dev create` first")]
    DevClusterNotFound { name: String },

    /// Dev cluster already exists.
    #[error("dev cluster {name:?} already exists — destroy it first with `relish dev destroy`")]
    DevClusterAlreadyExists { name: String },

    /// `relish local` named a cluster this machine doesn't have: it was
    /// never created, or `relish local destroy` removed it (#2577).
    #[error("{}", local_cluster_not_found(name, others))]
    LocalClusterNotFound {
        /// The name asked for.
        name: String,
        /// The local clusters this machine does have, by name.
        others: Vec<String>,
    },

    /// A `relish local` action failed.
    #[error("{0}")]
    Local(String),

    /// `relish setup --ssh MACHINES --remove` failed or wasn't confirmed.
    #[error("{0}")]
    SetupRemove(String),

    /// Cluster init (PKI generation) failed.
    #[error("cluster initialisation failed: {0}")]
    InitFailed(String),

    /// `relish image` couldn't fetch, check or write an OS image, or a
    /// release file it reads (a download error, a bad signature, a file
    /// past its size cap).
    #[error("{0}")]
    Image(String),

    /// A `relish os` command failed: the cluster's answer didn't parse, a
    /// node it named isn't there, or a settings file couldn't be read.
    #[error("{0}")]
    Os(String),

    /// `relish machines` couldn't find, compare or claim a machine, or send
    /// it its seed.
    #[error("{0}")]
    Machines(String),

    /// A bare-metal cluster couldn't be created or grown from the laptop
    /// (`relish cluster create --bare-metal`, `relish image seed`): a bad
    /// machine list, a fleet directory that already holds a cluster, a seed
    /// relish didn't write.
    #[error("{0}")]
    BareMetal(String),

    /// A new bare-metal cluster's master-key backup can't be confirmed:
    /// no `--yes` and no terminal to ask at.
    #[error(
        "the master key in {} needs backing up before the cluster starts: run this in a terminal to confirm, or pass --yes once you've arranged its backup",
        .secrets.display()
    )]
    BackupConfirmationRequired { secrets: std::path::PathBuf },

    /// A command that destroys data needs a yes, and there's no one to
    /// ask: no terminal, or `-o json`, which asks no questions.
    #[error("{action} needs confirming, and {reason}: pass --yes to {action}")]
    ConfirmationRequired { action: String, reason: String },

    /// The operator answered anything but yes, so nothing was changed.
    #[error("not confirmed, so nothing changed: {action} was not done")]
    NotConfirmed { action: String },

    /// The operator's input ended before they confirmed the master-key
    /// backup.
    #[error(
        "the master-key backup wasn't confirmed, so the cluster wasn't created: relish removed the files cluster create wrote in {} and the root backup's identity, and left anything else there; create the cluster again",
        .directory.display()
    )]
    BackupNotConfirmed { directory: std::path::PathBuf },

    /// A command that reads Reliaburger TOML or Kubernetes YAML was given a
    /// Docker Compose file, which only `relish import` converts (#2110).
    #[error(
        "this is a Docker Compose file, and this command reads Reliaburger TOML or Kubernetes \
         YAML: convert it with `relish import -f FILE > stack.toml`, review the report, then \
         use stack.toml"
    )]
    ComposeFile,

    /// TOML formatting failed.
    #[error("format failed: {0}")]
    FormatFailed(String),

    /// A manifest URL could not be downloaded.
    #[error("failed to fetch manifest {url}: {reason}")]
    ManifestFetch { url: String, reason: String },

    /// IO error.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// `relish sign` was given an image the Pickle registry doesn't hold.
    #[error(
        "{image} is not in the cluster's Pickle registry (push it first; relish sign signs Pickle-hosted images only)"
    )]
    ImageNotInRegistry { image: String },

    /// `relish images delete` takes a tag, never a digest or a bare name.
    #[error(
        "expected repository:tag (e.g. team/web:v1), got {reference:?}; an image leaves by losing its tags, never by digest"
    )]
    InvalidImageTag { reference: String },

    /// The agent reported no registry listener to send the request to.
    #[error("the agent reports no Pickle registry endpoint")]
    RegistryUnavailable,

    /// Image signing key error (generation, parsing, signing).
    #[error(transparent)]
    ImageSigning(#[from] crate::pickle::signing::SigningError),

    /// Upgrade tooling error (key generation, signing).
    #[error(transparent)]
    Upgrade(#[from] crate::upgrade::error::UpgradeError),

    /// Joining the cluster failed (token rejected, member unreachable,
    /// fingerprint mismatch, or the identity could not be persisted).
    #[error("join failed: {0}")]
    JoinFailed(String),

    /// Council disaster recovery failed (12b.2 D21/CP12).
    #[error("council recover failed: {0}")]
    Recovery(String),

    /// `relish snapshot restore --from` couldn't pick or read the archives
    /// it restores from (#2115, #3350).
    #[error("snapshot restore failed: {0}")]
    SnapshotRestore(String),

    /// `relish snapshot list --from` couldn't read the object store.
    #[error("snapshot list failed: {0}")]
    SnapshotList(String),

    /// A recovery rehearsal couldn't run, or ran and failed (#632), so the
    /// command exits non-zero.
    #[error("rehearsal: {0}")]
    Rehearsal(String),

    /// A chaos scenario was invalid, or one of its steps was refused or
    /// failed, so the command exits non-zero.
    #[error("scenario: {0}")]
    Scenario(String),

    /// `relish uninstall` refused or could not remove something.
    #[error(transparent)]
    Uninstall(#[from] uninstall::UninstallError),

    /// `relish netboot` refused to start or failed.
    #[error(transparent)]
    Netboot(#[from] netboot::NetbootError),

    /// `relish manual CHAPTER` named no single chapter.
    #[error(transparent)]
    Manual(#[from] manual::ManualError),

    /// A root CA backup couldn't be built, sealed, opened or verified.
    #[error(transparent)]
    RootBackup(#[from] crate::sesame::root_backup::RootBackupError),

    /// The root couldn't sign the council's intermediate CSR (F04 R4).
    #[error(transparent)]
    CertificateAuthority(#[from] crate::sesame::ca::CaError),

    /// The master key or security state `relish init` wrote couldn't be read.
    #[error(transparent)]
    SecurityFiles(#[from] crate::sesame::bootstrap::BootstrapError),

    /// A cluster export couldn't be written, read or imported (#2108).
    #[error(transparent)]
    ClusterExport(#[from] cluster_export::ExportError),
}

/// The command that creates the local cluster `name`.
pub fn local_cluster_create_command(name: &str) -> String {
    if name == "laptop" {
        "relish setup --quickstart".to_string()
    } else {
        format!("relish setup --quickstart --name {name}")
    }
}

/// One line saying there's no local cluster `name`, the ones there are, and
/// how to create it.
fn local_cluster_not_found(name: &str, others: &[String]) -> String {
    let others = if others.is_empty() {
        String::new()
    } else {
        format!(" (this machine has: {})", others.join(", "))
    };
    format!(
        "no local cluster named {name:?}{others}; create it with `{}`",
        local_cluster_create_command(name)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_screen_command_runs_on_a_terminal() {
        for command in [FullScreen::Tui, FullScreen::Manual, FullScreen::Source] {
            assert!(command.check_terminal(true).is_ok(), "{command:?}");
        }
    }

    /// Each refusal names the plain-output command to run instead.
    #[test]
    fn a_full_screen_command_without_a_terminal_names_what_to_run_instead() {
        let refusal = |command: FullScreen| command.check_terminal(false).unwrap_err().to_string();
        assert_eq!(
            refusal(FullScreen::Tui),
            "the relish TUI needs a terminal, and stdin or stdout isn't one; `relish agent guide` lists the commands that print plain output, such as `relish status`"
        );
        assert_eq!(
            refusal(FullScreen::Manual),
            "relish manual needs a terminal, and stdin or stdout isn't one; `relish agent manual search` and `show` print it as Markdown"
        );
        assert_eq!(
            refusal(FullScreen::Source),
            "relish source needs a terminal, and stdin or stdout isn't one; `relish agent source` searches and prints the source"
        );
    }

    /// A wrapped error says its cause once (#2577). With a message of
    /// `"{0}"` and `#[from]`, the variant both printed the inner error and
    /// returned it as its source, so `{:#}` and anyhow's `Caused by:` said
    /// "No such file or directory" twice.
    #[test]
    fn a_wrapped_error_names_its_cause_once() {
        let missing = std::io::Error::new(std::io::ErrorKind::NotFound, "no such file");
        let chain = format!("{:#}", anyhow::Error::from(RelishError::from(missing)));
        assert_eq!(chain, "no such file");
    }
}
