//! Deadline-bound Lima commands and private guest file transfer.

use anyhow::{Context, Result, bail};
use std::{net::Ipv4Addr, path::PathBuf, sync::Arc, time::Duration};

/// How long [`Lima::power_off`] waits for a guest to shut itself down before
/// falling back to `limactl stop`. A clean shutdown takes a few seconds.
pub const POWER_OFF_DEADLINE: Duration = Duration::from_secs(120);

/// ssh's exit code when the connection itself fails or drops, as it does when
/// the guest powers off under an open session.
const SSH_CONNECTION_LOST: i32 = 255;

/// A Lima command that ran and exited unsuccessfully.
#[derive(Debug, thiserror::Error)]
#[error("Lima command failed ({status}): {stderr}")]
pub struct CommandFailed {
    status: String,
    /// The exit code, or `None` if a signal ended the command.
    code: Option<i32>,
    stderr: String,
}

/// Whether `error` is a Lima SSH session that ended with ssh's own exit code.
fn is_dropped_session(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<CommandFailed>()
        .is_some_and(|failed| failed.code == Some(SSH_CONNECTION_LOST))
}

/// Runs a selected Lima binary; command errors never include its argument list.
#[derive(Clone)]
pub struct Lima {
    executable: PathBuf,
    /// A script `executable` reads before each command's own arguments.
    /// Only test stand-ins set it, through `Lima::shell_script`.
    script: Option<PathBuf>,
    timeout: Duration,
    home: Option<PathBuf>,
    /// Shared by every clone, so only one VM restarts at a time; see `restart`.
    restarts: Arc<tokio::sync::Mutex<()>>,
}

impl Lima {
    /// Use an explicit executable and a deadline for each child process.
    pub fn new(executable: PathBuf, timeout: Duration) -> Self {
        Self {
            executable,
            script: None,
            timeout,
            home: None,
            restarts: Arc::default(),
        }
    }

    /// A test stand-in for `limactl`: every command runs `/bin/sh script
    /// <args>`, so the script is read as data and never launched itself.
    /// macOS assesses each newly written executable on its first launch, one
    /// at a time across the whole host, so a fresh script can wait behind
    /// another process's large binary for over a minute (#762). `/bin/sh` is
    /// part of the system and never waits.
    #[cfg(test)]
    pub(crate) fn shell_script(script: PathBuf, timeout: Duration) -> Self {
        Self {
            script: Some(script),
            ..Self::new(PathBuf::from("/bin/sh"), timeout)
        }
    }

    /// Isolate managed VM metadata, networking and SSH keys from global Lima settings.
    pub fn with_home(mut self, home: PathBuf) -> Self {
        self.home = Some(home);
        self
    }

    /// Execute a command, killing its direct child if the deadline expires.
    pub async fn command(&self, args: &[&str]) -> Result<String> {
        self.run(args, std::process::Stdio::null()).await
    }

    /// Execute a command that reads `input` on its standard input, such as a
    /// guest shell receiving a file over Lima's SSH connection.
    pub async fn command_with_input(&self, args: &[&str], input: std::fs::File) -> Result<String> {
        self.run(args, std::process::Stdio::from(input)).await
    }

    async fn run(&self, args: &[&str], stdin: std::process::Stdio) -> Result<String> {
        let mut command = tokio::process::Command::new(&self.executable);
        if let Some(script) = &self.script {
            command.arg(script);
        }
        if let Some(home) = &self.home {
            command.env("LIMA_HOME", home);
        }
        command.args(args).kill_on_drop(true).stdin(stdin);
        let output = tokio::time::timeout(self.timeout, command.output())
            .await
            .context("Lima command exceeded its deadline")?
            .context("failed to execute Lima")?;
        if !output.status.success() {
            return Err(CommandFailed {
                status: output.status.to_string(),
                code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            }
            .into());
        }
        String::from_utf8(output.stdout).context("Lima returned invalid UTF-8")
    }

    /// Create Lima's shared SSH key before any VM starts.
    ///
    /// Lima generates `$LIMA_HOME/_config/user` on first start, but it checks
    /// for the key before taking its lock and never checks again, so VMs
    /// created concurrently can overwrite each other's key. That is still true
    /// of `DefaultPubKeys` in `pkg/sshutil` in 2.2.1 and on Lima's `master`
    /// (checked 17 October 2026). We generate
    /// the same ed25519 key it would, publishing the public half first because
    /// Lima treats the private file as proof that both exist.
    pub async fn ensure_user_key(&self) -> Result<()> {
        let home = self
            .home
            .as_ref()
            .context("managed Lima has no private home")?;
        let config = home.join("_config");
        let private = config.join("user");
        if tokio::fs::try_exists(&private).await? {
            return Ok(());
        }
        let staging = {
            let config = config.clone();
            tokio::task::spawn_blocking(move || -> Result<tempfile::TempDir> {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(&config)?;
                Ok(tempfile::Builder::new()
                    .prefix(".user-key-")
                    .tempdir_in(&config)?)
            })
            .await??
        };
        let key = staging.path().join("user");
        let status = tokio::time::timeout(
            Duration::from_secs(30),
            tokio::process::Command::new("ssh-keygen")
                .args(["-t", "ed25519", "-q", "-N", "", "-C", "lima", "-f"])
                .arg(&key)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await
        .context("ssh-keygen exceeded its deadline")?
        .context("failed to run ssh-keygen; Lima needs OpenSSH on the host")?;
        if !status.success() {
            bail!("ssh-keygen failed ({status})");
        }
        tokio::fs::rename(key.with_extension("pub"), config.join("user.pub")).await?;
        tokio::fs::rename(&key, &private).await?;
        Ok(())
    }

    /// True once the VM has written anything to its serial console.
    ///
    /// Lima's VZ driver logs to `serialv.log` and QEMU to `serial.log`; a
    /// guest that has started its firmware and kernel always writes one.
    pub async fn console_started(&self, name: &str) -> bool {
        let Some(home) = &self.home else {
            return true;
        };
        let Ok(mut entries) = tokio::fs::read_dir(home.join(name)).await else {
            return false;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let file_name = entry.file_name();
            let file_name = file_name.to_string_lossy();
            if file_name.starts_with("serial")
                && file_name.ends_with(".log")
                && entry.metadata().await.is_ok_and(|meta| meta.len() > 0)
            {
                return true;
            }
        }
        false
    }

    /// True once Lima has started the VM's host agent.
    ///
    /// Lima prepares the disk first (about five seconds on a fast Mac, more on
    /// a slow disk) and only then starts the host agent, which writes `ha.pid`
    /// and boots the VM straight away. A boot is timed from here.
    pub async fn host_agent_started(&self, name: &str) -> bool {
        let Some(home) = &self.home else {
            return true;
        };
        tokio::fs::try_exists(home.join(name).join("ha.pid"))
            .await
            .unwrap_or(false)
    }

    /// True once Lima's shared `user-v2` network daemon is running.
    ///
    /// The first `limactl start` launches it, again without re-checking under
    /// its lock, so peers wait for it rather than racing to start a second one.
    pub async fn shared_network_running(&self) -> bool {
        let Some(home) = &self.home else {
            return false;
        };
        let network = home.join("_networks/user-v2");
        let Ok(pid) = tokio::fs::read_to_string(network.join("usernet_user-v2.pid")).await else {
            return false;
        };
        let Ok(pid) = pid.trim().parse::<i32>() else {
            return false;
        };
        process_alive(pid)
            && tokio::fs::try_exists(network.join("user-v2_fd.sock"))
                .await
                .unwrap_or(false)
    }

    /// Force a VM off and start it again, one VM at a time.
    ///
    /// `limactl stop` stops the shared `user-v2` daemon when no instance is
    /// `Running`, and a VM that is still starting doesn't count. Two restarts
    /// at once can therefore take the daemon away from the first VM's start,
    /// whose host agent then fails to dial its socket (issue #333). Each
    /// restart holds the gate until its VM reports `Running`, so the next
    /// restart's `stop` sees the daemon in use; the rest of the boot overlaps.
    pub async fn restart(&self, name: &str) -> Result<()> {
        let turn = self.restarts.lock().await;
        self.command(&["stop", "--force", name]).await?;
        let args = ["start", "--tty=false", name];
        let mut start = std::pin::pin!(self.command(&args));
        let running = async {
            while !matches!(self.status(name).await, Ok(Some(status)) if status == "Running") {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        };
        tokio::select! {
            result = &mut start => return result.map(drop),
            () = running => {}
        }
        drop(turn);
        start.await.map(drop)
    }

    /// Shut a VM down cleanly, keeping its disk consistent.
    ///
    /// `limactl stop` is not a clean shutdown with the vz driver: the Linux
    /// guest ignores its `RequestStop()`, and after 30 s Lima kills the VM
    /// (issue #1023). So the guest powers itself off through systemd, which
    /// stops `bun` and unmounts the disks first, and we wait up to `deadline`
    /// for Lima to report it `Stopped`. Only if the guest can't be asked, or
    /// doesn't stop in time, do we fall back to `limactl stop`, and say so.
    pub async fn power_off(&self, name: &str, deadline: Duration) -> Result<()> {
        // `--no-block` queues the shutdown and returns, so the SSH session
        // ends before systemd takes the network down under it.
        // Even so, the guest can go down before ssh has seen the session
        // close, and ssh then exits 255 (#2935). That's the poweroff
        // working, so wait for Stopped as on success. Any other failure means
        // the request never reached systemd.
        let request = self
            .command(&["shell", name, "sudo", "systemctl", "poweroff", "--no-block"])
            .await;
        if let Err(error) = request
            && !is_dropped_session(&error)
        {
            eprintln!(
                "could not power {name} off from inside ({error:#}); falling back to limactl stop"
            );
            return self.command(&["stop", name]).await.map(drop);
        }
        let stopped = async {
            while !matches!(self.status(name).await, Ok(Some(status)) if status == "Stopped") {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        };
        if tokio::time::timeout(deadline, stopped).await.is_ok() {
            return Ok(());
        }
        eprintln!(
            "{name} did not power off within {} s; falling back to limactl stop",
            deadline.as_secs()
        );
        self.command(&["stop", name]).await.map(drop)
    }

    /// Read the status of exactly one owned VM; absence is not a command failure.
    pub async fn status(&self, name: &str) -> Result<Option<String>> {
        let output = self.command(&["list", "--json"]).await?;
        for line in output.lines().filter(|line| !line.trim().is_empty()) {
            let value: serde_json::Value = serde_json::from_str(line)?;
            if value["name"].as_str() == Some(name) {
                return Ok(Some(
                    value["status"]
                        .as_str()
                        .context("missing VM status")?
                        .to_owned(),
                ));
            }
        }
        Ok(None)
    }

    /// Get the peer-reachable address; never fall back to Lima's isolated NAT IP.
    pub async fn address(&self, name: &str) -> Result<Ipv4Addr> {
        // This asks the kernel for a route; it sends no packet to this address.
        let output = self
            .command(&["shell", name, "ip", "-j", "-4", "route", "get", "1.1.1.1"])
            .await?;
        shared_address(&output)
    }

    /// Wait for provisioning after an interrupted start left a running but unfinished VM.
    pub async fn wait_for_guest(&self, name: &str) -> Result<()> {
        tokio::time::timeout(self.timeout, async {
            loop {
                if self.command(&["shell", name, "sudo", "sh", "-c",
                    "test -f /run/lima-boot-done && command -v runc >/dev/null && command -v btrfs >/dev/null && command -v nft >/dev/null"])
                    .await.is_ok() { return; }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }).await.context("guest provisioning did not finish before its deadline")?;
        Ok(())
    }

    /// Install several host files in a guest with one Lima call.
    ///
    /// The files travel as one tar stream on the guest shell's standard
    /// input, unpack into a private root-owned staging directory, and then
    /// replace their destinations one `rename` at a time, in the given order.
    /// A reader therefore sees either the old file or the complete new one,
    /// and a file that must appear last (a commit marker) goes last.
    pub async fn install_files(&self, vm: &str, files: Vec<GuestFile>) -> Result<()> {
        let script = install_script("", &files)?;
        let bundle = tokio::task::spawn_blocking(move || -> Result<std::fs::File> {
            // An anonymous temporary file: private, and gone when closed.
            let mut bundle = tempfile::tempfile()?;
            write_bundle(&files, &mut bundle)?;
            std::io::Seek::rewind(&mut bundle)?;
            Ok(bundle)
        })
        .await??;
        self.command_with_input(&["shell", vm, "sudo", "sh", "-c", &script], bundle)
            .await?;
        Ok(())
    }
}

/// One host file and where, with which permissions, it lands in a guest.
#[derive(Debug, Clone)]
pub struct GuestFile {
    /// Readable file on the host.
    pub source: PathBuf,
    /// Absolute guest path.
    pub destination: String,
    /// Final permission bits, for example `0o600`.
    pub mode: u32,
}

impl GuestFile {
    /// A root-only file, for configuration and credentials.
    pub fn private(source: PathBuf, destination: &str) -> Self {
        Self {
            source,
            destination: destination.to_owned(),
            mode: 0o600,
        }
    }

    /// A world-executable program.
    pub fn executable(source: PathBuf, destination: &str) -> Self {
        Self {
            source,
            destination: destination.to_owned(),
            mode: 0o755,
        }
    }

    fn relative(&self) -> Result<&str> {
        let relative = self
            .destination
            .strip_prefix('/')
            .context("guest destinations must be absolute")?;
        // The path is interpolated into a shell script, so allow only plain names.
        if relative.is_empty()
            || relative
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
            || !relative
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
        {
            bail!("invalid guest destination {:?}", self.destination);
        }
        Ok(relative)
    }
}

/// Write `files` as a tar stream owned by root, with each file's final mode.
pub(super) fn write_bundle(files: &[GuestFile], output: &mut std::fs::File) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let mut builder = tar::Builder::new(output);
    for file in files {
        let source = std::fs::File::open(&file.source)
            .with_context(|| format!("failed to open {}", file.source.display()))?;
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(source.metadata()?.len());
        header.set_mode(file.mode);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(now);
        builder.append_data(&mut header, file.relative()?, source)?;
    }
    builder.into_inner()?;
    Ok(())
}

/// The guest-side script that unpacks a bundle from standard input under
/// `root` (empty in production; a temporary directory in tests).
pub(super) fn install_script(root: &str, files: &[GuestFile]) -> Result<String> {
    let mut script = format!(
        "set -eu\numask 077\nstage=$(mktemp -d '{root}/var/tmp/rb-install.XXXXXXXXXX')\n\
         trap 'rm -rf -- \"$stage\"' EXIT\ntar -x -p -f - -C \"$stage\"\n"
    );
    for file in files {
        let relative = file.relative()?;
        let parent = relative.rsplit_once('/').map_or("", |(parent, _)| parent);
        script.push_str(&format!(
            "mkdir -p -- '{root}/{parent}'\nmv -f -- \"$stage/{relative}\" '{root}/{relative}'\n"
        ));
    }
    Ok(script)
}

fn process_alive(pid: i32) -> bool {
    #[cfg(unix)]
    {
        use nix::{errno::Errno, sys::signal::kill, unistd::Pid};
        // Signal 0 only checks existence; EPERM still means the process exists.
        pid > 0 && matches!(kill(Pid::from_raw(pid), None), Ok(()) | Err(Errno::EPERM))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn shared_address(route: &str) -> Result<Ipv4Addr> {
    let routes: Vec<serde_json::Value> = serde_json::from_str(route)?;
    if routes.len() != 1 {
        bail!("guest has no unambiguous default route");
    }
    let address: Ipv4Addr = routes[0]["prefsrc"]
        .as_str()
        .context("guest route has no source IPv4 address")?
        .parse()?;
    if !address.is_private() || address.octets()[..3] == [192, 168, 5] {
        bail!("guest default route is not on the shared private network");
    }
    Ok(address)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn shared_address_uses_route_source_instead_of_an_interface_name() {
        let route = r#"[{"dev":"eth0","gateway":"192.168.104.2","prefsrc":"192.168.104.7"}]"#;
        assert_eq!(
            shared_address(route).unwrap(),
            "192.168.104.7".parse::<Ipv4Addr>().unwrap()
        );
        for route in [
            r#"[{"prefsrc":"192.168.5.15"}]"#,
            r#"[{"prefsrc":"127.0.0.1"}]"#,
            r#"[{"prefsrc":"203.0.113.1"}]"#,
            "[]",
        ] {
            assert!(shared_address(route).is_err());
        }
    }

    #[tokio::test]
    async fn shared_key_is_created_once_in_the_format_lima_expects() {
        let home = tempfile::tempdir().unwrap();
        let lima =
            Lima::new("/bin/sh".into(), Duration::from_secs(2)).with_home(home.path().to_owned());
        lima.ensure_user_key().await.unwrap();
        let config = home.path().join("_config");
        let public = std::fs::read_to_string(config.join("user.pub")).unwrap();
        assert!(public.starts_with("ssh-ed25519 "), "{public}");
        assert!(public.trim_end().ends_with(" lima"), "{public}");
        let private = std::fs::read(config.join("user")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&config.join("user")), 0o600);
        assert_eq!(mode(&config), 0o700);
        // Only the key pair is left behind, never a staging directory.
        assert_eq!(std::fs::read_dir(&config).unwrap().count(), 2);
        lima.ensure_user_key().await.unwrap();
        assert_eq!(std::fs::read(config.join("user")).unwrap(), private);
    }

    #[tokio::test]
    async fn shared_network_needs_a_live_daemon_and_its_socket() {
        let home = tempfile::tempdir().unwrap();
        let lima =
            Lima::new("/bin/sh".into(), Duration::from_secs(2)).with_home(home.path().to_owned());
        assert!(!lima.shared_network_running().await);
        let network = home.path().join("_networks/user-v2");
        std::fs::create_dir_all(&network).unwrap();
        std::fs::write(network.join("user-v2_fd.sock"), b"").unwrap();
        // A stale PID file from a stopped cluster must not count as running.
        let mut exited = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        let stale = exited.id();
        exited.wait().unwrap();
        std::fs::write(network.join("usernet_user-v2.pid"), stale.to_string()).unwrap();
        assert!(!lima.shared_network_running().await);
        std::fs::write(
            network.join("usernet_user-v2.pid"),
            std::process::id().to_string(),
        )
        .unwrap();
        assert!(lima.shared_network_running().await);
        std::fs::remove_file(network.join("user-v2_fd.sock")).unwrap();
        assert!(!lima.shared_network_running().await);
    }

    fn sample_files(root: &Path) -> Vec<GuestFile> {
        std::fs::write(root.join("bun"), b"new bun").unwrap();
        std::fs::write(root.join("node.toml"), b"[node]").unwrap();
        std::fs::write(root.join("committed"), b"").unwrap();
        vec![
            GuestFile::executable(root.join("bun"), "/usr/local/bin/bun"),
            GuestFile::private(root.join("node.toml"), "/etc/reliaburger/node.toml"),
            GuestFile::private(
                root.join("committed"),
                "/etc/reliaburger/identity/bundle.committed",
            ),
        ]
    }

    #[test]
    fn bundle_carries_every_file_owned_by_root_with_its_final_mode() {
        let host = tempfile::tempdir().unwrap();
        let files = sample_files(host.path());
        let mut bundle = tempfile::tempfile().unwrap();
        write_bundle(&files, &mut bundle).unwrap();
        std::io::Seek::rewind(&mut bundle).unwrap();
        let mut archive = tar::Archive::new(bundle);
        let entries: Vec<_> = archive
            .entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let header = entry.header().clone();
                let mut body = String::new();
                std::io::Read::read_to_string(&mut entry, &mut body).unwrap();
                (
                    entry.path().unwrap().display().to_string(),
                    header.mode().unwrap(),
                    header.uid().unwrap(),
                    body,
                )
            })
            .collect();
        assert_eq!(
            entries,
            vec![
                ("usr/local/bin/bun".into(), 0o755, 0, "new bun".into()),
                (
                    "etc/reliaburger/node.toml".into(),
                    0o600,
                    0,
                    "[node]".into()
                ),
                (
                    "etc/reliaburger/identity/bundle.committed".into(),
                    0o600,
                    0,
                    String::new()
                ),
            ]
        );
    }

    #[test]
    fn guest_destinations_cannot_escape_or_inject_shell_syntax() {
        for destination in [
            "relative/path",
            "/",
            "/etc/../root/.ssh/authorized_keys",
            "/etc//reliaburger",
            "/etc/reliaburger/'$(reboot)'",
            "/etc/reliaburger/a b",
        ] {
            let file = GuestFile::private("/dev/null".into(), destination);
            assert!(
                install_script("", &[file]).is_err(),
                "accepted {destination}"
            );
        }
    }

    #[tokio::test]
    async fn install_script_replaces_files_in_order_and_leaves_no_staging() {
        let host = tempfile::tempdir().unwrap();
        let guest = tempfile::tempdir().unwrap();
        let root = guest.path().to_str().unwrap();
        std::fs::create_dir_all(guest.path().join("var/tmp")).unwrap();
        std::fs::create_dir_all(guest.path().join("usr/local/bin")).unwrap();
        std::fs::write(guest.path().join("usr/local/bin/bun"), b"old bun").unwrap();
        let files = sample_files(host.path());
        let script = install_script(root, &files).unwrap();
        // The committed marker is moved into place last.
        let positions: Vec<_> = ["bin/bun", "node.toml", "bundle.committed"]
            .iter()
            .map(|name| script.find(name).unwrap())
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        let mut bundle = tempfile::tempfile().unwrap();
        write_bundle(&files, &mut bundle).unwrap();
        std::io::Seek::rewind(&mut bundle).unwrap();
        let shell = Lima::new("/bin/sh".into(), Duration::from_secs(10));
        shell
            .command_with_input(&["-c", &script], bundle)
            .await
            .unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &str| {
            std::fs::metadata(guest.path().join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(
            std::fs::read(guest.path().join("usr/local/bin/bun")).unwrap(),
            b"new bun"
        );
        assert_eq!(mode("usr/local/bin/bun"), 0o755);
        assert_eq!(mode("etc/reliaburger/node.toml"), 0o600);
        assert_eq!(mode("etc/reliaburger/identity"), 0o700);
        assert!(
            guest
                .path()
                .join("etc/reliaburger/identity/bundle.committed")
                .exists()
        );
        assert_eq!(
            std::fs::read_dir(guest.path().join("var/tmp"))
                .unwrap()
                .count(),
            0
        );
    }

    /// A stand-in `limactl` for `power_off`: it logs each call, answers
    /// `list --json` from `list.json`, and on `shell` either fails (when
    /// `shell-fails` exists) or, when `guest-obeys` exists, marks the VM
    /// `Stopped` the way a guest that powers off would.
    fn power_off_fake(status: &str) -> (tempfile::TempDir, Lima) {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("limactl.sh");
        std::fs::write(
            &script,
            r#"dir=${0%/*}
printf '%s\n' "$*" >> "$dir/calls.log"
case "$1" in
  list) cat "$dir/list.json" ;;
  shell)
    if [ -f "$dir/guest-obeys" ]; then
      printf '{"name":"%s","status":"Stopped"}\n' "$2" > "$dir/list.json"
    fi
    if [ -f "$dir/shell-fails" ]; then exit "$(cat "$dir/shell-fails")"; fi ;;
esac
"#,
        )
        .unwrap();
        std::fs::write(
            directory.path().join("list.json"),
            format!(r#"{{"name":"rb-laptop-1","status":"{status}"}}"#),
        )
        .unwrap();
        let lima = Lima::shell_script(script, Duration::from_secs(5));
        (directory, lima)
    }

    /// Every call except the `list` reads.
    fn power_off_actions(directory: &Path) -> Vec<String> {
        std::fs::read_to_string(directory.join("calls.log"))
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.starts_with("list"))
            .map(str::to_string)
            .collect()
    }

    const POWER_OFF: &str = "shell rb-laptop-1 sudo systemctl poweroff --no-block";

    #[tokio::test]
    async fn power_off_shuts_the_guest_down_from_inside_and_waits_for_stopped() {
        let (directory, lima) = power_off_fake("Running");
        std::fs::write(directory.path().join("guest-obeys"), "").unwrap();

        lima.power_off("rb-laptop-1", Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(power_off_actions(directory.path()), vec![POWER_OFF]);
        assert_eq!(
            lima.status("rb-laptop-1").await.unwrap().as_deref(),
            Some("Stopped")
        );
    }

    #[tokio::test]
    async fn power_off_falls_back_to_limactl_stop_when_the_guest_keeps_running() {
        let (directory, lima) = power_off_fake("Running");

        lima.power_off("rb-laptop-1", Duration::from_millis(300))
            .await
            .unwrap();
        assert_eq!(
            power_off_actions(directory.path()),
            vec![POWER_OFF, "stop rb-laptop-1"]
        );
    }

    #[tokio::test]
    async fn power_off_falls_back_to_limactl_stop_when_the_guest_shell_fails() {
        let (directory, lima) = power_off_fake("Running");
        std::fs::write(directory.path().join("shell-fails"), "1").unwrap();

        lima.power_off("rb-laptop-1", Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(
            power_off_actions(directory.path()),
            vec![POWER_OFF, "stop rb-laptop-1"]
        );
    }

    /// The guest powering off takes the SSH session down with it, and ssh
    /// then exits 255 (#2935). That's the request working, not failing: no
    /// fallback, and so no "could not power off" message.
    #[tokio::test]
    async fn power_off_treats_a_dropped_session_as_the_guest_going_down() {
        let (directory, lima) = power_off_fake("Running");
        std::fs::write(directory.path().join("guest-obeys"), "").unwrap();
        std::fs::write(directory.path().join("shell-fails"), "255").unwrap();

        lima.power_off("rb-laptop-1", Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(power_off_actions(directory.path()), vec![POWER_OFF]);
    }

    #[tokio::test]
    async fn power_off_falls_back_when_the_session_drops_but_the_guest_keeps_running() {
        let (directory, lima) = power_off_fake("Running");
        std::fs::write(directory.path().join("shell-fails"), "255").unwrap();

        lima.power_off("rb-laptop-1", Duration::from_millis(300))
            .await
            .unwrap();
        assert_eq!(
            power_off_actions(directory.path()),
            vec![POWER_OFF, "stop rb-laptop-1"]
        );
    }

    #[tokio::test]
    async fn command_failure_keeps_the_exit_code() {
        let lima = Lima::new("/bin/sh".into(), Duration::from_secs(2));
        let error = lima.command(&["-c", "exit 255"]).await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<CommandFailed>().and_then(|f| f.code),
            Some(255)
        );
    }

    #[tokio::test]
    async fn command_input_reaches_the_child_standard_input() {
        let host = tempfile::tempdir().unwrap();
        std::fs::write(host.path().join("token"), b"secret-token").unwrap();
        let input = std::fs::File::open(host.path().join("token")).unwrap();
        let lima = Lima::new("/bin/sh".into(), Duration::from_secs(2));
        assert_eq!(
            lima.command_with_input(&["-c", "cat"], input)
                .await
                .unwrap(),
            "secret-token"
        );
    }

    #[tokio::test]
    async fn a_shell_script_stand_in_runs_without_being_executable() {
        // Mode 0644: executing the file itself would fail, so a pass shows
        // the shell reads it as data and no new executable is launched.
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("limactl.sh");
        std::fs::write(&script, "printf '%s|' \"$0\" \"$@\"\n").unwrap();
        let lima = Lima::shell_script(script.clone(), Duration::from_secs(2));
        assert_eq!(
            lima.command(&["stop", "rb-laptop-1"]).await.unwrap(),
            format!("{}|stop|rb-laptop-1|", script.display())
        );
    }

    #[tokio::test]
    async fn managed_lima_uses_its_own_home_instead_of_user_overrides() {
        let lima = Lima::new("/bin/sh".into(), Duration::from_secs(2))
            .with_home("/private/managed-lima".into());
        assert_eq!(
            lima.command(&["-c", "printf '%s' \"$LIMA_HOME\""])
                .await
                .unwrap(),
            "/private/managed-lima"
        );
    }

    #[tokio::test]
    async fn command_timeout_is_bounded_and_does_not_print_arguments() {
        let lima = Lima::new("/bin/sh".into(), Duration::from_millis(50));
        let error = lima
            .command(&["-c", "sleep 5", "sensitive-value"])
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("sensitive-value"));
        assert!(error.to_string().contains("deadline"));
    }

    #[tokio::test]
    async fn command_failure_is_reported_instead_of_empty_success() {
        let lima = Lima::new("/bin/sh".into(), Duration::from_secs(2));
        assert!(
            lima.command(&["-c", "exit 17"])
                .await
                .unwrap_err()
                .to_string()
                .contains("17")
        );
        assert_eq!(
            lima.command(&["-c", "printf ready"]).await.unwrap(),
            "ready"
        );
    }
}
