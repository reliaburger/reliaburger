//! Reaching existing Linux machines over SSH, for `relish setup --ssh`.
//!
//! We drive the system `ssh` binary rather than an SSH library, so a person's
//! keys, agent, `~/.ssh/config` and known hosts all work as they do at a
//! prompt. `BatchMode` means a missing key fails at once instead of waiting
//! for a password nobody will type.
//!
//! `BatchMode` also means `ssh` never asks about a host key it hasn't seen,
//! so a fresh machine stops setup at "Host key verification failed". With
//! `--accept-new-host-keys`, setup passes `StrictHostKeyChecking=accept-new`:
//! `ssh` records an unknown key in the operator's `known_hosts` and still
//! refuses one that differs from what it recorded (#2557, gap 1). Setup
//! reads the recorded keys back with `ssh -G` and `ssh-keygen -l -F`, so its
//! report can show each machine's fingerprint for the human to check.

use std::collections::HashSet;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::lima::{GuestFile, install_script, write_bundle};

/// One machine to build a cluster on: `[user@]host[:port]`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshTarget {
    /// Login user; `ssh` picks one from its own configuration when absent.
    pub user: Option<String>,
    /// Host name or IPv4 address.
    pub host: String,
    /// SSH port.
    pub port: u16,
}

impl SshTarget {
    /// The destination argument for `ssh`.
    fn destination(&self) -> String {
        match &self.user {
            Some(user) => format!("{user}@{}", self.host),
            None => self.host.clone(),
        }
    }
}

impl std::fmt::Display for SshTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.destination())?;
        if self.port != 22 {
            write!(formatter, ":{}", self.port)?;
        }
        Ok(())
    }
}

/// A user or host `ssh` will read as a name, never as an option or a shell word.
fn plain_word(word: &str) -> bool {
    !word.is_empty()
        && !word.starts_with('-')
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

impl FromStr for SshTarget {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let (user, rest) = match text.split_once('@') {
            Some((user, rest)) => (Some(user), rest),
            None => (None, text),
        };
        let (host, port) = match rest.split_once(':') {
            Some((host, port)) => {
                let port: u16 = port
                    .parse()
                    .with_context(|| format!("{text:?} has an invalid port"))?;
                (host, port)
            }
            None => (rest, 22),
        };
        if port == 0 {
            bail!("{text:?} has an invalid port");
        }
        if !plain_word(host) || user.is_some_and(|user| !plain_word(user)) {
            bail!("{text:?} isn't [user@]host[:port]");
        }
        Ok(Self {
            user: user.map(str::to_owned),
            host: host.to_owned(),
            port,
        })
    }
}

/// Parse a comma-separated list of machines, refusing the same one twice.
pub fn parse_targets(list: &str) -> Result<Vec<SshTarget>> {
    let targets = list
        .split(',')
        .map(str::parse)
        .collect::<Result<Vec<SshTarget>>>()?;
    let mut seen = HashSet::new();
    for target in &targets {
        if !seen.insert((&target.host, target.port)) {
            bail!("{target} is listed twice");
        }
    }
    Ok(targets)
}

/// Quote one word for the remote shell, which re-parses what `ssh` sends it.
fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// The remote command that runs `script` with `args`, as root or as the login user.
fn remote_command(script: &str, args: &[&str], root: bool) -> String {
    let mut words = vec![
        if root { "sudo -n sh -c" } else { "sh -c" }.to_owned(),
        quote(script),
        "sh".to_owned(),
    ];
    words.extend(args.iter().map(|arg| quote(arg)));
    words.join(" ")
}

/// Why `ssh` refused a machine's host key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HostKeyProblem {
    /// This computer has never recorded a key for the machine.
    Unknown,
    /// The machine offered a key other than the one recorded for it.
    Changed,
}

/// `ssh` refused to log in because of the machine's host key. Callers find
/// it in an error's chain ([`host_key_problem`]) to answer with its own
/// error code and hint, rather than call the machine unreachable.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct HostKeyRefused {
    /// Unknown or changed.
    pub problem: HostKeyProblem,
    /// What `ssh` said, with the machine's name.
    pub message: String,
}

/// The host-key problem anywhere in `error`'s chain, if `ssh` refused a key.
pub fn host_key_problem(error: &anyhow::Error) -> Option<HostKeyProblem> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<HostKeyRefused>())
        .map(|refused| refused.problem)
}

/// What to do about a refused host key, naming `--accept-new-host-keys`
/// and, for a changed key, the command that forgets the old one.
pub fn host_key_hint(problem: HostKeyProblem, target: &SshTarget) -> String {
    match problem {
        HostKeyProblem::Unknown => format!(
            "this computer has never seen {target}'s SSH host key. Compare its fingerprint with              the machine's console or the provider's panel, then run the same command with              --accept-new-host-keys, which records each new key on first contact (OpenSSH's              StrictHostKeyChecking=accept-new) and lists the fingerprints in its report"
        ),
        HostKeyProblem::Changed => format!(
            "{target}'s SSH host key isn't the one this computer recorded for it, and              --accept-new-host-keys never replaces a recorded key. If the machine was              reinstalled, compare its new fingerprint with its console, forget the old key with              `ssh-keygen -R {}`, and run the command again with --accept-new-host-keys; if it              wasn't, something may be intercepting the connection",
            target.known_hosts_name()
        ),
    }
}

/// A machine's host keys as this computer has them recorded, for setup's
/// report (#2557, gap 1).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct HostKey {
    /// Each key `known_hosts` holds for the machine, as `ssh-keygen -l`
    /// shows it: `SHA256:<fingerprint> (<type>)`, such as
    /// `SHA256:Ff/jq+6D0FffFMmUM3A/b4cqvZO6ZWvZK7SfjV3LvhU (ED25519)`. Empty
    /// when `ssh` is configured not to record keys.
    pub fingerprints: Vec<String>,
    /// Whether this run recorded them: it met the machine for the first
    /// time and `--accept-new-host-keys` accepted its key. Compare these
    /// with the machine's console or the provider's panel.
    pub newly_accepted: bool,
}

impl HostKey {
    /// The key a machine has after a contact, given the fingerprints
    /// recorded `before` it and `after` it.
    pub fn from_contact(before: &[String], after: Vec<String>) -> Self {
        Self {
            newly_accepted: before.is_empty() && !after.is_empty(),
            fingerprints: after,
        }
    }
}

impl SshTarget {
    /// The name `known_hosts` records this machine under when nothing in
    /// `~/.ssh/config` renames it: `host`, or `[host]:port`.
    fn known_hosts_name(&self) -> String {
        if self.port == 22 {
            self.host.clone()
        } else {
            format!("[{}]:{}", self.host, self.port)
        }
    }
}

/// What `ssh -G` says about where it looks a machine's host key up.
#[derive(Debug, Default, PartialEq, Eq)]
struct KeyLookup {
    /// The name the key is recorded under: `HostKeyAlias`, or the resolved
    /// `HostName` with its port when that isn't 22.
    name: String,
    /// `UserKnownHostsFile`, then `GlobalKnownHostsFile`.
    files: Vec<PathBuf>,
}

impl KeyLookup {
    fn parse(config: &str) -> Result<Self> {
        let mut hostname = None;
        let mut port = 22;
        let mut alias = None;
        let mut user_files = Vec::new();
        let mut global_files = Vec::new();
        for line in config.lines() {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            let words = || value.split_whitespace().map(PathBuf::from);
            match key {
                "hostname" => hostname = Some(value.trim().to_owned()),
                "port" => port = value.trim().parse().unwrap_or(22),
                "hostkeyalias" => alias = Some(value.trim().to_owned()),
                "userknownhostsfile" => user_files.extend(words()),
                "globalknownhostsfile" => global_files.extend(words()),
                _ => {}
            }
        }
        let name = match (alias, hostname) {
            (Some(alias), _) => alias,
            (None, Some(host)) if port == 22 => host,
            (None, Some(host)) => format!("[{host}]:{port}"),
            (None, None) => bail!("ssh -G named no host"),
        };
        user_files.extend(global_files);
        Ok(Self {
            name,
            files: user_files,
        })
    }
}

/// The fingerprints in `ssh-keygen -l -F` output: `SHA256:... (TYPE)`.
fn parse_fingerprints(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut words = line.split_whitespace().skip(1);
            let kind = words.next()?;
            let fingerprint = words.next().filter(|word| word.starts_with("SHA256:"))?;
            Some(format!("{fingerprint} ({kind})"))
        })
        .collect()
}

/// Runs commands on machines through the system `ssh`.
#[derive(Debug, Clone)]
pub struct Ssh {
    executable: PathBuf,
    script: Option<PathBuf>,
    timeout: Duration,
    root: String,
    accept_new_host_keys: bool,
}

impl Ssh {
    /// Use the `ssh` on `PATH`, with a deadline for each command.
    pub fn new(timeout: Duration) -> Self {
        Self {
            executable: PathBuf::from("ssh"),
            script: None,
            timeout,
            root: String::new(),
            accept_new_host_keys: false,
        }
    }

    /// Record an unknown host key on first contact, as
    /// `StrictHostKeyChecking=accept-new` does; a changed one is still
    /// refused (`--accept-new-host-keys`).
    pub fn accepting_new_host_keys(mut self, accept: bool) -> Self {
        self.accept_new_host_keys = accept;
        self
    }

    /// A test stand-in for `ssh`, run by `/bin/sh` as `Lima::shell_script` is.
    /// `root` prefixes the paths files are installed to.
    #[cfg(test)]
    pub(crate) fn shell_script(script: PathBuf, timeout: Duration, root: &str) -> Self {
        Self {
            executable: PathBuf::from("/bin/sh"),
            script: Some(script),
            timeout,
            root: root.to_owned(),
            accept_new_host_keys: false,
        }
    }

    /// The prefix for the paths a script touches: empty on a real machine,
    /// a directory standing in for one in tests.
    pub fn root(&self) -> &str {
        &self.root
    }

    fn command(&self, target: &SshTarget, options: &[&str]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.executable);
        if let Some(script) = &self.script {
            command.arg(script);
        }
        command
            .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"])
            .args(["-o", "ServerAliveInterval=15"]);
        if self.accept_new_host_keys {
            command.args(["-o", "StrictHostKeyChecking=accept-new"]);
        }
        command
            .args(["-p", &target.port.to_string()])
            .args(options)
            .kill_on_drop(true);
        command
    }

    async fn run(
        &self,
        target: &SshTarget,
        remote: String,
        stdin: std::process::Stdio,
    ) -> Result<String> {
        let mut command = self.command(target, &[]);
        command.arg("--").arg(target.destination()).arg(remote);
        command.stdin(stdin);
        let output = tokio::time::timeout(self.timeout, command.output())
            .await
            .with_context(|| format!("{target}: ssh exceeded its deadline"))?
            .context("failed to execute ssh; is OpenSSH installed?")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if let Some(problem) = refused_host_key(&stderr) {
                return Err(HostKeyRefused {
                    problem,
                    message: format!("{target}: {}", stderr.trim()),
                }
                .into());
            }
            if !stderr.trim().is_empty() {
                bail!("{target}: {}", stderr.trim());
            }
            // A machine whose login hangs can drop the session without a
            // word; an empty reason gives the operator nothing to fix.
            let status = output
                .status
                .code()
                .map_or_else(|| "a signal".to_string(), |code| format!("status {code}"));
            let port = if target.port == 22 {
                String::new()
            } else {
                format!("-p {} ", target.port)
            };
            bail!(
                "{target}: ssh exited with {status} and said nothing; check that the machine \
                 accepts a login (`ssh {port}{} true`)",
                target.destination()
            );
        }
        String::from_utf8(output.stdout).context("ssh returned invalid UTF-8")
    }

    /// The host keys this computer has recorded for `target`, wherever its
    /// `ssh` configuration keeps them: `ssh -G` names the files and the
    /// name, and `ssh-keygen -l -F` reads each file, hashed or not.
    pub async fn known_host_keys(&self, target: &SshTarget) -> Result<Vec<String>> {
        let mut command = tokio::process::Command::new(&self.executable);
        if let Some(script) = &self.script {
            command.arg(script);
        }
        command
            .args(["-G", "-p", &target.port.to_string(), "--"])
            .arg(target.destination())
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(self.timeout, command.output())
            .await
            .with_context(|| format!("{target}: ssh -G exceeded its deadline"))?
            .context("failed to execute ssh; is OpenSSH installed?")?;
        if !output.status.success() {
            bail!(
                "{target}: ssh -G failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let lookup = KeyLookup::parse(&String::from_utf8_lossy(&output.stdout))?;
        let mut fingerprints = Vec::new();
        for file in &lookup.files {
            if !tokio::fs::try_exists(file).await.unwrap_or(false) {
                continue;
            }
            let listing = tokio::process::Command::new("ssh-keygen")
                .args(["-l", "-F", &lookup.name, "-f"])
                .arg(file)
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output();
            let listing = tokio::time::timeout(self.timeout, listing)
                .await
                .with_context(|| format!("{target}: ssh-keygen exceeded its deadline"))?
                .context("failed to execute ssh-keygen; is OpenSSH installed?")?;
            // Exit 1 means no key for this name in that file.
            for fingerprint in parse_fingerprints(&String::from_utf8_lossy(&listing.stdout)) {
                if !fingerprints.contains(&fingerprint) {
                    fingerprints.push(fingerprint);
                }
            }
        }
        Ok(fingerprints)
    }

    /// Run `script` as the login user, with `args` as its positional parameters.
    pub async fn user_script(
        &self,
        target: &SshTarget,
        script: &str,
        args: &[&str],
    ) -> Result<String> {
        let remote = remote_command(script, args, false);
        self.run(target, remote, std::process::Stdio::null()).await
    }

    /// Run `script` as root through passwordless `sudo`.
    pub async fn root_script(
        &self,
        target: &SshTarget,
        script: &str,
        args: &[&str],
    ) -> Result<String> {
        let remote = remote_command(script, args, true);
        self.run(target, remote, std::process::Stdio::null()).await
    }

    /// Run `script` as root, reading `input` on its standard input.
    pub async fn root_script_with_input(
        &self,
        target: &SshTarget,
        script: &str,
        args: &[&str],
        input: std::fs::File,
    ) -> Result<String> {
        let remote = remote_command(script, args, true);
        self.run(target, remote, std::process::Stdio::from(input))
            .await
    }

    /// Install `files` as root, each replaced in one `rename`, as
    /// [`super::lima::Lima::install_files`] does for a VM.
    pub async fn install_files(&self, target: &SshTarget, files: Vec<GuestFile>) -> Result<()> {
        let script = install_script(&self.root, &files)?;
        let bundle = tokio::task::spawn_blocking(move || -> Result<std::fs::File> {
            let mut bundle = tempfile::tempfile()?;
            write_bundle(&files, &mut bundle)?;
            std::io::Seek::rewind(&mut bundle)?;
            Ok(bundle)
        })
        .await??;
        self.root_script_with_input(target, &script, &[], bundle)
            .await?;
        Ok(())
    }

    /// Forward a loopback port here to `remote_port` on `target` until the
    /// result drops.
    ///
    /// A machine's firewall may not let this one reach its API, but Bun's
    /// perimeter always admits loopback, so setup can work before the
    /// operator's own address is admitted.
    pub async fn tunnel(
        &self,
        target: &SshTarget,
        local_port: u16,
        remote_port: u16,
    ) -> Result<Tunnel> {
        // The loop below takes "something answers on the local port" to mean
        // the forward is up, so nothing may answer there before ssh starts:
        // otherwise whatever already listens there answers while ssh is still
        // logging in, and setup talks to it instead of Bun (#1608).
        if answers_on(local_port).await {
            bail!(
                "{target}: can't tunnel through port {local_port} on this machine, because \
                 something else is listening on it"
            );
        }
        let forward = format!("127.0.0.1:{local_port}:127.0.0.1:{remote_port}");
        let mut command = self.command(
            target,
            &["-N", "-o", "ExitOnForwardFailure=yes", "-L", &forward],
        );
        command
            .arg("--")
            .arg(target.destination())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        let mut child = command.spawn().context("failed to execute ssh")?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = child.try_wait()? {
                bail!("{target}: the tunnel to port {remote_port} closed ({status})");
            }
            if answers_on(local_port).await {
                return Ok(Tunnel { _child: child });
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("{target}: the tunnel to port {remote_port} didn't open within 15 s");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Whether `ssh`'s complaint is about the machine's host key, and which way.
fn refused_host_key(stderr: &str) -> Option<HostKeyProblem> {
    if !stderr.contains("Host key verification failed") {
        return None;
    }
    if stderr.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") || stderr.contains("has changed") {
        Some(HostKeyProblem::Changed)
    } else {
        Some(HostKeyProblem::Unknown)
    }
}

/// Whether a listener accepts connections on a loopback port.
///
/// A connection to a port nothing listens on can still succeed: when the
/// kernel picks that same port as the connection's source, TCP's
/// "simultaneous open" connects the socket to itself. That only happens on a
/// port in the ephemeral range, which a test's ports are, so such a
/// connection doesn't count.
async fn answers_on(port: u16) -> bool {
    let Ok(stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else {
        return false;
    };
    !matches!(
        (stream.local_addr(), stream.peer_addr()),
        (Ok(local), Ok(peer)) if local == peer
    )
}

/// A running `ssh -L`, killed when dropped.
#[derive(Debug)]
pub struct Tunnel {
    _child: tokio::process::Child,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(text: &str) -> SshTarget {
        text.parse().unwrap()
    }

    #[test]
    fn a_target_takes_an_optional_user_and_port() {
        assert_eq!(
            target("ubuntu@10.0.0.1:2222"),
            SshTarget {
                user: Some("ubuntu".into()),
                host: "10.0.0.1".into(),
                port: 2222
            }
        );
        assert_eq!(
            target("node-1.lan"),
            SshTarget {
                user: None,
                host: "node-1.lan".into(),
                port: 22
            }
        );
    }

    #[test]
    fn a_target_prints_as_it_was_written() {
        assert_eq!(target("ubuntu@a:2222").to_string(), "ubuntu@a:2222");
        assert_eq!(target("ubuntu@a").to_string(), "ubuntu@a");
    }

    /// `ssh -oProxyCommand=...` runs a command, so a host that starts with a
    /// dash must never reach it, and neither must a shell word.
    #[test]
    fn a_target_that_ssh_could_read_as_an_option_is_refused() {
        for bad in [
            "-oProxyCommand=touch /tmp/x",
            "ubuntu@-oProxyCommand=x",
            "-user@host",
            "a b",
            "a;b",
            "$(x)",
            "",
            "@host",
            "user@",
            "host:",
            "host:0",
            "host:70000",
            "[::1]:22",
        ] {
            assert!(bad.parse::<SshTarget>().is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn a_list_keeps_its_order_and_refuses_a_repeat() {
        let targets = parse_targets("u@a,u@b:2222,c").unwrap();
        let hosts: Vec<_> = targets.iter().map(|t| t.host.as_str()).collect();
        assert_eq!(hosts, ["a", "b", "c"]);
        assert!(
            parse_targets("u@a,v@a")
                .unwrap_err()
                .to_string()
                .contains("twice")
        );
        // The same address on another port is another machine: a forwarded VM.
        assert_eq!(parse_targets("a:2222,a:2223").unwrap().len(), 2);
        assert!(parse_targets("a,,b").is_err());
    }

    /// Stands in for `ssh`: skips the options, then hands the remote command
    /// to a real shell, so quoting is tested by being unquoted again.
    fn fake_ssh(directory: &std::path::Path, root: &str) -> Ssh {
        let script = directory.join("ssh");
        std::fs::write(
            &script,
            "while [ \"$1\" != -- ]; do shift; done\nshift\nshift\n\
             sudo() { shift; \"$@\"; }\neval \"$1\"\n",
        )
        .unwrap();
        Ssh::shell_script(script, Duration::from_secs(10), root)
    }

    #[tokio::test]
    async fn arguments_reach_the_remote_script_intact() {
        let directory = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(directory.path(), "");
        let hostile = "it's $HOME `id` \"quoted\" a  b";
        for output in [
            ssh.user_script(&target("a"), "printf '%s' \"$1\"", &[hostile])
                .await,
            ssh.root_script(&target("a"), "printf '%s' \"$1\"", &[hostile])
                .await,
        ] {
            assert_eq!(output.unwrap(), hostile);
        }
    }

    #[tokio::test]
    async fn a_root_script_reads_its_input() {
        let directory = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(directory.path(), "");
        let input = directory.path().join("input");
        std::fs::write(&input, "token").unwrap();
        let output = ssh
            .root_script_with_input(
                &target("a"),
                "cat",
                &[],
                std::fs::File::open(&input).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(output, "token");
    }

    #[tokio::test]
    async fn a_failure_names_the_machine_and_keeps_the_reason() {
        let directory = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(directory.path(), "");
        let error = ssh
            .user_script(&target("u@a"), "echo refused >&2; exit 3", &[])
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, "u@a: refused");
    }

    /// A machine whose login service hung dropped the session without a word
    /// (an 8-machine run on the Mac Studio, 5 November 2026), and the operator
    /// was told to fix `u@a: ` and nothing else.
    #[tokio::test]
    async fn a_silent_failure_says_how_ssh_exited() {
        let directory = tempfile::tempdir().unwrap();
        let ssh = fake_ssh(directory.path(), "");
        let error = ssh
            .user_script(&target("u@a"), "exit 255", &[])
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "u@a: ssh exited with status 255 and said nothing; check that the machine \
             accepts a login (`ssh u@a true`)"
        );
    }

    #[tokio::test]
    async fn ssh_never_prompts_and_ends_its_options_before_the_destination() {
        let directory = tempfile::tempdir().unwrap();
        let record = directory.path().join("args");
        let script = directory.path().join("ssh");
        std::fs::write(
            &script,
            format!("printf '%s\\n' \"$@\" > {}\n", record.display()),
        )
        .unwrap();
        let ssh = Ssh::shell_script(script, Duration::from_secs(10), "");
        ssh.user_script(&target("u@a:2222"), "true", &[])
            .await
            .unwrap();
        let args = std::fs::read_to_string(record).unwrap();
        let args: Vec<_> = args.lines().collect();
        assert!(args.contains(&"BatchMode=yes"));
        let port = args.iter().position(|arg| *arg == "-p").unwrap();
        assert_eq!(args[port + 1], "2222");
        let end = args.iter().position(|arg| *arg == "--").unwrap();
        assert_eq!(args[end + 1], "u@a");
    }

    /// While ssh is still logging in, something else listening on the local
    /// port would answer the tunnel's probe, and setup would talk to it as if
    /// it were Bun: in a test, that waited out the 60 s readiness deadline
    /// (#1608).
    #[tokio::test]
    async fn a_tunnel_refuses_a_local_port_something_else_listens_on() {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("ssh");
        // An ssh that takes its time to log in, as a real one does.
        std::fs::write(&script, "sleep 5\n").unwrap();
        let ssh = Ssh::shell_script(script, Duration::from_secs(10), "");
        let squatter = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = squatter.local_addr().unwrap().port();
        let started = std::time::Instant::now();
        let error = ssh
            .tunnel(&target("u@a"), port, 9117)
            .await
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            format!(
                "u@a: can't tunnel through port {port} on this machine, because something \
                 else is listening on it"
            )
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "it never ran ssh"
        );
    }

    /// What `ssh` prints when `BatchMode` meets a machine it has never seen.
    const UNKNOWN_KEY: &str = "No ED25519 host key is known for 203.0.113.10 and you have \
        requested strict checking.\nHost key verification failed.\n";

    /// What it prints when the machine's key isn't the recorded one, with
    /// or without `StrictHostKeyChecking=accept-new`.
    const CHANGED_KEY: &str = "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
        @    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
        @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
        IT IS POSSIBLE THAT SOMEONE IS DOING SOMETHING NASTY!\n\
        Offending ED25519 key in /home/me/.ssh/known_hosts:3\n\
        Host key for 203.0.113.10 has changed and you have requested strict checking.\n\
        Host key verification failed.\n";

    /// An `ssh` that prints `stderr` and fails, as a real one refusing a
    /// host key does.
    fn refusing_ssh(directory: &std::path::Path, stderr: &str) -> Ssh {
        let script = directory.join("ssh");
        std::fs::write(&script, format!("cat >&2 <<'EOF'\n{stderr}EOF\nexit 255\n")).unwrap();
        Ssh::shell_script(script, Duration::from_secs(10), "")
    }

    /// A refused host key isn't an unreachable machine: it gets its own
    /// problem, unknown or changed, that callers find in the error's chain
    /// to answer with its own code and hint (#2557, gap 1).
    #[tokio::test]
    async fn a_refused_host_key_is_told_apart_from_other_failures() {
        let directory = tempfile::tempdir().unwrap();
        for (stderr, problem) in [
            (UNKNOWN_KEY, HostKeyProblem::Unknown),
            (CHANGED_KEY, HostKeyProblem::Changed),
        ] {
            let ssh = refusing_ssh(directory.path(), stderr);
            let error = ssh
                .user_script(&target("u@203.0.113.10"), "true", &[])
                .await
                .unwrap_err()
                .context("a machine failed its check");
            assert_eq!(host_key_problem(&error), Some(problem), "{error:#}");
            assert!(
                format!("{error:#}").contains("u@203.0.113.10: "),
                "{error:#}"
            );
        }
        let other = refusing_ssh(
            directory.path(),
            "ssh: connect to host a port 22: refused\n",
        )
        .user_script(&target("u@a"), "true", &[])
        .await
        .unwrap_err();
        assert_eq!(host_key_problem(&other), None);
    }

    /// The hint for an unknown key names the flag that accepts it; the one
    /// for a changed key says the flag won't, and how to forget the old key
    /// once the human has checked the new one.
    #[test]
    fn a_host_key_hint_names_the_flag_and_never_offers_it_for_a_changed_key() {
        let unknown = host_key_hint(HostKeyProblem::Unknown, &target("u@a"));
        assert!(unknown.contains("--accept-new-host-keys"), "{unknown}");
        assert!(unknown.contains("console"), "{unknown}");
        assert!(!unknown.contains("by hand"), "{unknown}");
        let changed = host_key_hint(HostKeyProblem::Changed, &target("u@a:2222"));
        assert!(changed.contains("never replaces"), "{changed}");
        assert!(changed.contains("ssh-keygen -R [a]:2222"), "{changed}");
        assert!(changed.contains("intercepting"), "{changed}");
    }

    /// `--accept-new-host-keys` is `accept-new` and nothing weaker: never
    /// `StrictHostKeyChecking=no`, never a throwaway `known_hosts`. Without
    /// it, setup leaves host keys to the person's own `ssh` configuration.
    #[tokio::test]
    async fn accepting_new_host_keys_passes_accept_new_and_nothing_weaker() {
        let directory = tempfile::tempdir().unwrap();
        let record = directory.path().join("args");
        let script = directory.path().join("ssh");
        std::fs::write(
            &script,
            format!("printf '%s\\n' \"$@\" > {}\n", record.display()),
        )
        .unwrap();
        for accept in [false, true] {
            let ssh = Ssh::shell_script(script.clone(), Duration::from_secs(10), "")
                .accepting_new_host_keys(accept);
            ssh.user_script(&target("u@a"), "true", &[]).await.unwrap();
            let args = std::fs::read_to_string(&record).unwrap();
            let options: Vec<_> = args
                .lines()
                .take_while(|arg| *arg != "--")
                .filter(|arg| arg.contains('='))
                .collect();
            let strict: Vec<_> = options
                .iter()
                .filter(|option| option.starts_with("StrictHostKeyChecking"))
                .collect();
            if accept {
                assert_eq!(strict, [&"StrictHostKeyChecking=accept-new"], "{args}");
            } else {
                assert!(strict.is_empty(), "{args}");
            }
            assert!(
                !options
                    .iter()
                    .any(|option| option.contains("KnownHostsFile")),
                "{args}"
            );
        }
    }

    #[test]
    fn ssh_g_says_which_name_and_files_hold_a_machines_key() {
        let lookup = KeyLookup::parse(
            "user u\nhostname 203.0.113.10\nport 22\n\
             userknownhostsfile /home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2\n\
             globalknownhostsfile /etc/ssh/ssh_known_hosts\n",
        )
        .unwrap();
        assert_eq!(lookup.name, "203.0.113.10");
        assert_eq!(
            lookup.files,
            [
                "/home/me/.ssh/known_hosts",
                "/home/me/.ssh/known_hosts2",
                "/etc/ssh/ssh_known_hosts"
            ]
            .map(PathBuf::from)
        );
        let forwarded = KeyLookup::parse("hostname 127.0.0.1\nport 2222\n").unwrap();
        assert_eq!(forwarded.name, "[127.0.0.1]:2222");
        let aliased =
            KeyLookup::parse("hostname 10.0.0.1\nport 2222\nhostkeyalias node-1\n").unwrap();
        assert_eq!(aliased.name, "node-1");
    }

    /// Before and after the first contact: no key, then the one `ssh`
    /// recorded, which is new. A machine known before is not.
    #[test]
    fn a_key_is_newly_accepted_only_when_none_was_recorded_before() {
        let key = vec!["SHA256:abc (ED25519)".to_string()];
        assert!(HostKey::from_contact(&[], key.clone()).newly_accepted);
        assert!(!HostKey::from_contact(&key, key.clone()).newly_accepted);
        assert!(!HostKey::from_contact(&[], Vec::new()).newly_accepted);
    }

    /// Two real public keys, so `ssh-keygen` can fingerprint them.
    const KEY_A: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAOygeqkyPfBX8AzaTI6KF33p5RMJtj7qirhvFUaVKm3";
    const FINGERPRINT_A: &str = "SHA256:6addbOnt1wmoU22a0tQG+yNQKb0Rey3yNAOlkmABOac (ED25519)";
    const KEY_B: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHHM8+hR1bVgyha9JtWmpmxtleuJ06f9O9Wvqa6/ye6q";
    const FINGERPRINT_B: &str = "SHA256:T1XxOa/XjghwiYulCM59lr3MuWBVBkV66URyYCaFj40 (ED25519)";

    /// The fingerprints come from the files `ssh -G` names, hashed entries
    /// included, under the name it uses: `[host]:port` off port 22.
    #[tokio::test]
    async fn known_host_keys_reads_the_files_ssh_names_hashed_or_not() {
        let directory = tempfile::tempdir().unwrap();
        let user = directory.path().join("known_hosts");
        let global = directory.path().join("global_known_hosts");
        let script = directory.path().join("ssh");
        std::fs::write(
            &script,
            format!(
                "[ \"$1\" = -G ] || exit 1\nport=$3\nhost=${{5#*@}}\n\
                 printf 'hostname %s\\nport %s\\nuserknownhostsfile {} {}/missing\\n\
                 globalknownhostsfile {}\\n' \"$host\" \"$port\"\n",
                user.display(),
                directory.path().display(),
                global.display()
            ),
        )
        .unwrap();
        let ssh = Ssh::shell_script(script, Duration::from_secs(10), "");
        assert!(
            ssh.known_host_keys(&target("u@a"))
                .await
                .unwrap()
                .is_empty()
        );

        std::fs::write(
            &user,
            format!("a {KEY_A}\n[a]:2222 {KEY_B}\nother {KEY_B}\n"),
        )
        .unwrap();
        std::fs::write(&global, format!("a {KEY_A}\n")).unwrap();
        assert_eq!(
            ssh.known_host_keys(&target("u@a")).await.unwrap(),
            [FINGERPRINT_A]
        );
        assert_eq!(
            ssh.known_host_keys(&target("u@a:2222")).await.unwrap(),
            [FINGERPRINT_B]
        );

        let hashed = std::process::Command::new("ssh-keygen")
            .args(["-q", "-H", "-f"])
            .arg(&user)
            .output()
            .unwrap();
        assert!(hashed.status.success(), "{hashed:?}");
        let hashed = std::fs::read_to_string(&user).unwrap();
        assert!(
            hashed.lines().all(|line| line.starts_with("|1|")),
            "{hashed}"
        );
        assert_eq!(
            ssh.known_host_keys(&target("u@a:2222")).await.unwrap(),
            [FINGERPRINT_B]
        );
    }

    #[tokio::test]
    async fn files_install_as_they_do_in_a_vm() {
        let directory = tempfile::tempdir().unwrap();
        let machine = directory.path().join("machine");
        std::fs::create_dir_all(machine.join("var/tmp")).unwrap();
        let ssh = fake_ssh(directory.path(), machine.to_str().unwrap());
        let source = directory.path().join("node.toml");
        std::fs::write(&source, "config").unwrap();
        ssh.install_files(
            &target("a"),
            vec![GuestFile::private(source, "/etc/reliaburger/node.toml")],
        )
        .await
        .unwrap();
        let installed = machine.join("etc/reliaburger/node.toml");
        assert_eq!(std::fs::read_to_string(installed).unwrap(), "config");
    }
}
