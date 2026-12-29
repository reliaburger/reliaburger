/// Apple Container runtime (macOS only).
///
/// Implements the `Grill` trait by calling Apple's `container` CLI
/// (github.com/apple/container). Runs Linux containers in lightweight
/// VMs on Apple Silicon. Each VM gets its own vmnet interface with a
/// unique IP address, providing network isolation without us touching
/// any kernel networking.
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Arc;

use tokio::sync::Mutex;

use super::oci::OciSpec;
use super::state::ContainerState;
use super::{GrillError, InstanceId};

/// Entry for an Apple Container-managed instance.
struct AppleEntry {
    spec: OciSpec,
    #[allow(dead_code)]
    image: String,
    /// The container's IP address, discovered via `container inspect`.
    /// Set after the container is started.
    container_ip: Option<Ipv4Addr>,
}

/// Apple Container-based Grill implementation.
///
/// Calls the `container` CLI for each operation. Requires Apple's
/// container tool installed and `container system start` to have been run.
/// macOS 15+ on Apple Silicon only.
#[derive(Clone)]
pub struct AppleContainerGrill {
    entries: Arc<Mutex<HashMap<InstanceId, AppleEntry>>>,
    container_program: std::path::PathBuf,
    /// Deadline for one `container inspect`, after which the CLI is reaped.
    inspection_timeout: std::time::Duration,
    #[cfg(test)]
    inspection_spawn_observer: Option<tokio::sync::watch::Sender<Option<u32>>>,
}

impl AppleContainerGrill {
    /// Create a new AppleContainerGrill.
    pub fn new() -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            container_program: "container".into(),
            inspection_timeout: std::time::Duration::from_secs(10),
            #[cfg(test)]
            inspection_spawn_observer: None,
        }
    }

    /// Discover a container's IP address from `container inspect`.
    ///
    /// Apple Container VMs get their IP via vmnet. The inspect output
    /// contains the IP in various possible JSON paths.
    async fn discover_container_ip(&self, instance: &InstanceId) -> Result<Ipv4Addr, GrillError> {
        let inspect = self.inspect_container(instance).await?;

        Self::parse_container_ip(&inspect).ok_or_else(|| GrillError::StartFailed {
            instance: instance.clone(),
            reason: "no IPv4 address found in container inspect output".to_string(),
        })
    }

    /// Apple's `container inspect` returns a single-element JSON array. Return
    /// the first object so the field lookups work whether the CLI hands us the
    /// array or (in older shapes) a bare object.
    fn inspect_root(inspect_json: &serde_json::Value) -> &serde_json::Value {
        inspect_json
            .as_array()
            .and_then(|entries| entries.first())
            .unwrap_or(inspect_json)
    }

    /// Extract the container's IPv4 address from an inspect document.
    ///
    /// The `container` CLI reports it at `status.networks[0].ipv4Address`
    /// (1.x) or `networks[0].ipv4Address` (0.x) as a CIDR string (e.g.
    /// `192.168.64.3/24`), so we keep only the address part. The
    /// older guessed paths stay as fallbacks in case the schema shifts again.
    /// Pulled out of `discover_container_ip` so it's testable against fixture
    /// JSON without a running Apple Container.
    fn parse_container_ip(inspect_json: &serde_json::Value) -> Option<Ipv4Addr> {
        let root = Self::inspect_root(inspect_json);
        let ip_str = root["status"]["networks"][0]["ipv4Address"]
            .as_str()
            .or_else(|| root["networks"][0]["ipv4Address"].as_str())
            .or_else(|| root["NetworkSettings"]["IPAddress"].as_str())
            .or_else(|| root["networkSettings"]["ipAddress"].as_str())
            .or_else(|| root["network"]["ip"].as_str())?;
        // Strip the `/prefix` suffix; vmnet hands out addresses as CIDR.
        let address = ip_str.split('/').next().unwrap_or(ip_str);
        address.parse::<Ipv4Addr>().ok()
    }

    /// Map an Apple `container inspect` JSON document to a [`ContainerState`].
    ///
    /// Apple's CLI reports the status as a lowercase string, at
    /// `status.state` in 1.x and as a top-level `status` in 0.x (e.g.
    /// `running`, `stopped`). Older/other shapes
    /// (`State.Status`, `state.status`, `Status`) stay as fallbacks. Pulled out
    /// of `state()` so the adoption and status logic can be tested against
    /// fixture JSON without a running Apple Container.
    fn parse_state(
        inspect_json: &serde_json::Value,
        instance: &InstanceId,
    ) -> Result<ContainerState, GrillError> {
        let root = Self::inspect_root(inspect_json);
        let status = root["status"]
            .as_str()
            .or_else(|| root["status"]["state"].as_str())
            .or_else(|| root["State"]["Status"].as_str())
            .or_else(|| root["state"]["status"].as_str())
            .or_else(|| root["Status"].as_str())
            .unwrap_or("unknown");

        match status {
            "created" => Ok(ContainerState::Pending),
            "running" => Ok(ContainerState::Running),
            "exited" | "stopped" | "dead" => Ok(ContainerState::Stopped),
            "paused" => Ok(ContainerState::Stopping),
            other => Err(GrillError::StartFailed {
                instance: instance.clone(),
                reason: format!("unknown container state: {other}"),
            }),
        }
    }

    /// Inspect one named container, retaining errors unless absence is explicit.
    async fn inspect_container(
        &self,
        instance: &InstanceId,
    ) -> Result<serde_json::Value, GrillError> {
        let unavailable = |reason: String| GrillError::StateUnavailable {
            instance: instance.clone(),
            reason,
        };
        let output = tokio::time::timeout(
            self.inspection_timeout,
            self.container_command(&["inspect", &instance.0], instance),
        )
        .await
        .map_err(|_| unavailable("container inspection timed out".into()))?
        .map_err(|error| unavailable(error.to_string()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // `container` 1.x reports an absent name as a failure that names
            // it; only that exact line counts as absence (#1535).
            let not_found = format!("Error: container not found: {}", instance.0);
            if stderr.lines().any(|line| line.trim() == not_found) {
                return Err(GrillError::NotFound {
                    instance: instance.clone(),
                });
            }
            return Err(unavailable(format!(
                "container inspect failed: {}",
                stderr.trim()
            )));
        }
        let document: serde_json::Value = serde_json::from_slice(&output.stdout)
            .map_err(|error| unavailable(format!("invalid container inspection: {error}")))?;
        // Apple's CLI returns an empty array for a name absent from a successful
        // daemon inventory. A command failure never establishes that absence.
        let root = match document {
            serde_json::Value::Array(mut entries) if entries.len() == 1 => entries.remove(0),
            serde_json::Value::Array(entries) if entries.is_empty() => {
                return Err(GrillError::NotFound {
                    instance: instance.clone(),
                });
            }
            serde_json::Value::Object(_) => document,
            _ => {
                return Err(unavailable(
                    "expected exactly one inspected container".into(),
                ));
            }
        };
        if root["configuration"]["id"].as_str() != Some(instance.0.as_str()) {
            return Err(unavailable(
                "inspected container identity does not match".into(),
            ));
        }
        Ok(root)
    }

    /// Run a container CLI command and return its output.
    async fn container_command(
        &self,
        args: &[&str],
        instance: &InstanceId,
    ) -> Result<std::process::Output, GrillError> {
        let mut command = tokio::process::Command::new(&self.container_program);
        command.args(args).kill_on_drop(true);
        #[cfg(test)]
        if args.first() == Some(&"inspect")
            && let Some(observer) = &self.inspection_spawn_observer
        {
            // Command::output uses these pipes internally. Observe the child
            // immediately after the same spawn, before awaiting any output.
            command
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let child = command.spawn().map_err(|error| GrillError::StartFailed {
                instance: instance.clone(),
                reason: format!("failed to run container CLI: {error}"),
            })?;
            observer.send_replace(child.id());
            return child
                .wait_with_output()
                .await
                .map_err(|error| GrillError::StartFailed {
                    instance: instance.clone(),
                    reason: format!("failed to run container CLI: {error}"),
                });
        }
        command
            .output()
            .await
            .map_err(|error| GrillError::StartFailed {
                instance: instance.clone(),
                reason: format!("failed to run container CLI: {error}"),
            })
    }

    fn create_command_args(
        instance: &InstanceId,
        spec: &OciSpec,
    ) -> Result<Vec<String>, GrillError> {
        let invalid = |reason: &str| GrillError::StartFailed {
            instance: instance.clone(),
            reason: reason.to_string(),
        };
        if let Some(problem) = spec.runtime_knobs_refusal("Apple Container") {
            return Err(GrillError::LaunchRefused {
                instance: instance.clone(),
                problem,
            });
        }
        // Each Apple container is a VM with its own network stack, and the
        // CLI has no way to put one into another's (#1120). Admission
        // refuses sidecars here first; this keeps a stray one from starting
        // with a network of its own, where `localhost` isn't its app.
        if spec.joined_network().is_some() {
            return Err(invalid(
                "a sidecar shares its app's network namespace, and Apple Container gives \
                 every container a VM of its own",
            ));
        }
        let mut args: Vec<String> = vec![
            "create".to_string(),
            "--name".to_string(),
            instance.0.clone(),
        ];

        // Environment variables
        for env_str in &spec.process.env {
            args.push("-e".to_string());
            args.push(env_str.clone());
        }

        // Memory limit
        if let Some(ref resources) = spec.linux.resources {
            if let Some(ref mem) = resources.memory {
                args.push("--memory".to_string());
                args.push(mem.limit.to_string());
            }
            if let Some(ref cpu) = resources.cpu {
                if cpu.period == 0
                    || cpu.quota <= 0
                    || !(cpu.quota as u64).is_multiple_of(cpu.period)
                {
                    return Err(invalid(
                        "Apple Container requires a positive whole number of CPUs",
                    ));
                }
                args.push("--cpus".to_string());
                args.push((cpu.quota as u64 / cpu.period).to_string());
            }
        }

        args.extend([
            "--workdir".into(),
            spec.process.cwd.clone(),
            "--user".into(),
            format!("{}:{}", spec.process.user.uid, spec.process.user.gid),
        ]);
        if spec.root.readonly {
            args.push("--read-only".into());
        }
        if let Some(mapping) = spec.port_mapping {
            args.extend([
                "--publish".into(),
                format!(
                    "0.0.0.0:{}:{}/tcp",
                    mapping.host_port, mapping.container_port
                ),
            ]);
        }
        let standard_mounts = super::oci::standard_mounts();
        for mount in &spec.mounts {
            // Apple supplies /proc, /dev and /sys inside its Linux VM.
            if standard_mounts.contains(mount) {
                continue;
            }
            if mount.mount_type.as_deref() != Some("bind")
                || mount
                    .options
                    .iter()
                    .any(|option| !matches!(option.as_str(), "bind" | "rbind" | "ro" | "rw"))
            {
                return Err(invalid(
                    "Apple Container supports bind mounts with ro/rw options only",
                ));
            }
            let Some(source) = mount.source.as_ref().and_then(|path| path.to_str()) else {
                return Err(invalid("Apple Container bind source must be a UTF-8 path"));
            };
            let Some(target) = mount.destination.to_str() else {
                return Err(invalid("Apple Container bind target must be a UTF-8 path"));
            };
            for path in [source, target] {
                if !std::path::Path::new(path).is_absolute() || path.contains([',', '\n', '\r']) {
                    return Err(invalid(
                        "Apple Container mount paths must be absolute and contain no commas or newlines",
                    ));
                }
            }
            let mut mount_arg = format!("type=bind,source={source},target={target}");
            if mount.options.iter().any(|option| option == "ro") {
                mount_arg.push_str(",readonly");
            }
            args.extend(["--mount".into(), mount_arg]);
        }

        // Image
        args.push(spec.root.path.clone());

        // Command args
        for arg in &spec.process.args {
            args.push(arg.clone());
        }

        Ok(args)
    }

    /// Build `container exec` arguments.
    ///
    /// Apple's CLI treats a Docker-style `--` after the container name as the
    /// executable itself. The command therefore follows the name directly.
    fn exec_command_args(instance: &InstanceId, command: &[String]) -> Vec<String> {
        let mut args = vec!["exec".to_string(), instance.0.clone()];
        args.extend(command.iter().cloned());
        args
    }

    /// Build the arguments that ask a workload to stop: `container kill`
    /// with its stop signal (#1121), which signals and returns.
    ///
    /// Not `container stop`: that waits for the exit itself and kills the
    /// workload after its own `--time`, 5 s by default, so an app's
    /// `stop_grace` would end after 5 s on macOS (#1435). Bun owns the
    /// grace, as it does on every runtime, and sends the kill when it ends.
    fn stop_command_args(instance: &InstanceId, signal: super::stop::StopSignal) -> Vec<String> {
        vec![
            "kill".to_string(),
            "--signal".to_string(),
            signal.name().to_string(),
            instance.0.clone(),
        ]
    }
}

impl Default for AppleContainerGrill {
    fn default() -> Self {
        Self::new()
    }
}

impl super::Grill for AppleContainerGrill {
    fn runtime_kind(&self) -> super::records::RuntimeKind {
        super::records::RuntimeKind::Apple
    }

    /// Adopt a running Apple Container instance after a bun exec or restart
    /// (UPG2). Unlike runc/process, an Apple workload runs *inside a VM*
    /// managed by the `container` daemon, not as a child pid of bun, so the
    /// pid-based liveness check doesn't apply. The recoverable handle is the
    /// container itself: `container inspect <id>` reporting `running` means
    /// the VM survived our restart, so we re-track the entry (rebuilt from
    /// the record's OCI spec) and re-discover its IP instead of tearing the
    /// workload down and starting fresh.
    async fn adopt(
        &self,
        instance: &InstanceId,
        record: &super::records::InstanceRecord,
    ) -> Result<bool, GrillError> {
        match self.state(instance).await {
            Ok(ContainerState::Running) => {}
            Ok(ContainerState::Stopped) | Err(GrillError::NotFound { .. }) => return Ok(false),
            Ok(state) => {
                return Err(GrillError::StateUnavailable {
                    instance: instance.clone(),
                    reason: format!("container cannot be adopted while {state:?}"),
                });
            }
            Err(error) => return Err(error),
        }

        let mut entries = self.entries.lock().await;
        entries.insert(
            instance.clone(),
            AppleEntry {
                spec: record.oci_spec.clone(),
                image: record.image.clone(),
                container_ip: None,
            },
        );
        drop(entries);

        // Re-discover the IP the same way `start()` does; a failure here is
        // non-fatal (the container is adopted, service discovery re-resolves
        // it on the next inspect).
        if let Ok(ip) = self.discover_container_ip(instance).await {
            let mut entries = self.entries.lock().await;
            if let Some(entry) = entries.get_mut(instance) {
                entry.container_ip = Some(ip);
            }
        }

        Ok(true)
    }

    async fn create(&self, instance: &InstanceId, spec: &OciSpec) -> Result<(), GrillError> {
        // Extract image from OCI root path. The root.path holds the image
        // reference for Apple Container (it's the OCI image, not a rootfs path).
        let image = spec.root.path.clone();

        let args = Self::create_command_args(instance, spec)?;

        let args_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let output = self.container_command(&args_refs, instance).await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GrillError::StartFailed {
                instance: instance.clone(),
                reason: format!("container create failed: {stderr}"),
            });
        }

        let mut entries = self.entries.lock().await;
        entries.insert(
            instance.clone(),
            AppleEntry {
                spec: spec.clone(),
                image,
                container_ip: None,
            },
        );

        Ok(())
    }

    async fn start(&self, instance: &InstanceId) -> Result<(), GrillError> {
        let output = self
            .container_command(&["start", &instance.0], instance)
            .await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GrillError::StartFailed {
                instance: instance.clone(),
                reason: format!("container start failed: {stderr}"),
            });
        }

        // Discover the container's IP address from its VM's network interface
        if let Ok(ip) = self.discover_container_ip(instance).await {
            let mut entries = self.entries.lock().await;
            if let Some(entry) = entries.get_mut(instance) {
                entry.container_ip = Some(ip);
            }
        }

        Ok(())
    }

    async fn stop(&self, instance: &InstanceId) -> Result<(), GrillError> {
        let signal = self
            .entries
            .lock()
            .await
            .get(instance)
            .map(|entry| entry.spec.stop_signal())
            .unwrap_or_default();
        let args = Self::stop_command_args(instance, signal);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = self.container_command(&args, instance).await?;

        // `container kill` refuses a workload that has already exited, which
        // a stop has nothing left to do for.
        if !output.status.success()
            && self.state(instance).await.ok() != Some(ContainerState::Stopped)
        {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GrillError::StartFailed {
                instance: instance.clone(),
                reason: format!("container stop signal failed: {stderr}"),
            });
        }

        Ok(())
    }

    async fn kill(&self, instance: &InstanceId) -> Result<(), GrillError> {
        let output = self
            .container_command(&["kill", &instance.0], instance)
            .await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GrillError::StartFailed {
                instance: instance.clone(),
                reason: format!("container kill failed: {stderr}"),
            });
        }

        Ok(())
    }

    async fn logs(&self, instance: &InstanceId) -> Result<String, GrillError> {
        let output = self
            .container_command(&["logs", &instance.0], instance)
            .await?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    async fn exec(
        &self,
        instance: &InstanceId,
        command: &[String],
    ) -> Result<super::ExecOutput, GrillError> {
        if command.is_empty() {
            return Err(GrillError::StartFailed {
                instance: instance.clone(),
                reason: "no command specified".to_string(),
            });
        }

        let args = Self::exec_command_args(instance, command);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();

        let output = self.container_command(&args, instance).await?;
        let mut result = String::from_utf8_lossy(&output.stdout).into_owned();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.is_empty() {
                if !result.is_empty() && !result.ends_with('\n') {
                    result.push('\n');
                }
                result.push_str(&stderr);
            }
        }
        Ok(super::ExecOutput {
            output: result,
            // `container exec` passes the command's status through; a
            // signal-killed command has none, so report a plain failure.
            exit_code: output.status.code().unwrap_or(1),
            start_failure: None,
        })
    }

    async fn follow_logs(
        &self,
        instance: &InstanceId,
        lines_tx: tokio::sync::mpsc::Sender<crate::ketchup::types::CapturedLine>,
        _resume: &crate::ketchup::types::CaptureOffsets,
    ) {
        let mut child = match tokio::process::Command::new(&self.container_program)
            .args(["logs", "--follow", &instance.0])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return,
        };

        if let Some(stdout) = child.stdout.take() {
            let reader = tokio::io::BufReader::new(stdout);
            let mut lines = tokio::io::AsyncBufReadExt::lines(reader);
            while let Ok(Some(line)) = lines.next_line().await {
                // `container logs` gives no byte offsets, so a restarted agent
                // re-ingests an adopted Apple container's earlier output.
                let captured = crate::ketchup::types::CapturedLine {
                    stream: crate::ketchup::types::LogStream::Stdout,
                    line,
                    position: None,
                };
                if lines_tx.send(captured).await.is_err() {
                    break;
                }
            }
        }

        let _ = child.kill().await;
    }

    async fn state(&self, instance: &InstanceId) -> Result<ContainerState, GrillError> {
        let inspect_json = self.inspect_container(instance).await?;
        Self::parse_state(&inspect_json, instance)
    }

    async fn exit_code(&self, instance: &InstanceId) -> Result<Option<i32>, GrillError> {
        let output = self
            .container_command(&["inspect", &instance.0], instance)
            .await?;
        if !output.status.success() {
            return Ok(None);
        }
        let inspect: serde_json::Value =
            serde_json::from_slice(&output.stdout).map_err(|error| {
                GrillError::StateUnavailable {
                    instance: instance.clone(),
                    reason: format!("unreadable inspect output: {error}"),
                }
            })?;
        // Apple's `container inspect` does not currently surface the process
        // exit code, so this normally yields None; we still probe the shapes we
        // might see if a future CLI adds it.
        let root = Self::inspect_root(&inspect);
        Ok(root["State"]["ExitCode"]
            .as_i64()
            .or_else(|| root["state"]["exitCode"].as_i64())
            .or_else(|| root["exitCode"].as_i64())
            .or_else(|| root["ExitCode"].as_i64())
            .map(|code| code as i32))
    }

    /// The container IP discovered during `start()` (see `discover_container_ip`).
    async fn container_ip(&self, instance: &InstanceId) -> Option<Ipv4Addr> {
        let entries = self.entries.lock().await;
        entries.get(instance).and_then(|e| e.container_ip)
    }
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use super::*;
    #[allow(unused_imports)]
    use crate::grill::Grill;

    #[tokio::test]
    async fn adoption_requires_positive_runtime_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("container-fixture");
        // A shared, already-launched script, so the ten-second inspection
        // bound times the inspection rather than macOS assessing a new file
        // (#1149). A timeout would also pass the first, refusing case
        // silently.
        crate::first_launch::install_script(
            &program,
            "#!/bin/sh\ndir=${0%/*}\ncat \"$dir/output\"\nexit \"$(cat \"$dir/status\")\"\n",
        );
        let id = InstanceId("apple-evidence".into());
        let record = serde_json::from_value(serde_json::json!({
            "schema": crate::grill::records::RECORD_SCHEMA, "instance_id": id.0, "namespace": "default",
            "app_name": "apple-evidence", "replica_index": 0,
            "image": "unused", "runtime": "Apple",
            "pid": 0, "pid_started_at": 0,
            "oci_spec": {
                "root": {"path": "unused", "readonly": true},
                "process": {"args": [], "env": [], "cwd": "/", "user": {"uid": 0, "gid": 0}},
                "mounts": [], "linux": {"namespaces": []}
            }
        }))
        .unwrap();
        for (status, output) in [
            (1, "daemon unavailable"),
            (0, "invalid json"),
            (0, r#"[{"status":"running"}]"#),
            (
                0,
                r#"[{"configuration":{"id":"apple-evidence"},"status":"unknown"}]"#,
            ),
            (
                0,
                r#"[{"configuration":{"id":"apple-evidence"},"status":"paused"}]"#,
            ),
            (
                0,
                r#"[{"configuration":{"id":"apple-evidence"},"status":"created"}]"#,
            ),
            (
                0,
                r#"[{"configuration":{"id":"someone-else"},"status":"running"}]"#,
            ),
            (0, r#"[{"status":"running"},{"status":"stopped"}]"#),
        ] {
            std::fs::write(directory.path().join("output"), output).unwrap();
            std::fs::write(directory.path().join("status"), status.to_string()).unwrap();
            let mut grill = AppleContainerGrill::new();
            grill.container_program = program.clone();
            assert!(
                grill.adopt(&id, &record).await.is_err(),
                "uncertain inspection was accepted: {status}: {output}"
            );
            assert!(grill.entries.lock().await.is_empty());
        }
        for (output, expected) in [
            ("[]", false),
            (
                r#"[{"configuration":{"id":"apple-evidence"},"status":"stopped"}]"#,
                false,
            ),
            (
                r#"[{"configuration":{"id":"apple-evidence"},"status":"running"}]"#,
                true,
            ),
        ] {
            std::fs::write(directory.path().join("output"), output).unwrap();
            std::fs::write(directory.path().join("status"), "0").unwrap();
            let mut grill = AppleContainerGrill::new();
            grill.container_program = program.clone();
            assert_eq!(
                grill.adopt(&id, &record).await.unwrap(),
                expected,
                "{output}"
            );
            assert_eq!(grill.entries.lock().await.contains_key(&id), expected);
        }
    }

    /// `container` 1.x answers an inspect of an absent name with exit 1 and
    /// `Error: container not found: <id>` (#1535), where 0.x printed `[]`.
    /// That names our container, so it's explicit absence; the same failure
    /// naming another container, or any other failure, still proves nothing.
    #[tokio::test]
    async fn container_1_x_not_found_for_our_id_is_absence() {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("container-fixture");
        crate::first_launch::install_script(
            &program,
            "#!/bin/sh\ndir=${0%/*}\ncat \"$dir/stderr\" >&2\nexit 1\n",
        );
        let id = InstanceId("apple-evidence".into());
        let record = serde_json::from_value(serde_json::json!({
            "schema": crate::grill::records::RECORD_SCHEMA, "instance_id": id.0, "namespace": "default",
            "app_name": "apple-evidence", "replica_index": 0,
            "image": "unused", "runtime": "Apple",
            "pid": 0, "pid_started_at": 0,
            "oci_spec": {
                "root": {"path": "unused", "readonly": true},
                "process": {"args": [], "env": [], "cwd": "/", "user": {"uid": 0, "gid": 0}},
                "mounts": [], "linux": {"namespaces": []}
            }
        }))
        .unwrap();
        for (stderr, absent) in [
            ("Error: container not found: apple-evidence\n", true),
            ("Error: container not found: apple-evidence-2\n", false),
            ("Error: container not found: someone-else\n", false),
            ("Error: XPC connection error\n", false),
        ] {
            std::fs::write(directory.path().join("stderr"), stderr).unwrap();
            let mut grill = AppleContainerGrill::new();
            grill.container_program = program.clone();
            let adopted = grill.adopt(&id, &record).await;
            if absent {
                assert!(!adopted.unwrap(), "{stderr}");
            } else {
                assert!(adopted.is_err(), "absence accepted from: {stderr}");
            }
            assert!(grill.entries.lock().await.is_empty());
        }
    }

    #[tokio::test]
    async fn stalled_inspection_times_out_and_reaps_the_cli() {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("container-fixture");
        // A shared, already-launched script, so the two-second bound times
        // the inspection rather than macOS assessing a new file (#582).
        crate::first_launch::install_script(&program, "#!/bin/sh\nexec sleep 60\n");
        let mut grill = AppleContainerGrill::new();
        grill.container_program = program;
        // Observe the real child even if its first shell instruction has not
        // run. Keep the existing two-second bound and production ten seconds.
        grill.inspection_timeout = std::time::Duration::from_secs(2);
        let (observed, pid_receiver) = tokio::sync::watch::channel(None);
        grill.inspection_spawn_observer = Some(observed);
        let started = tokio::time::Instant::now();
        let error = grill
            .state(&InstanceId("stalled-inspection".into()))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("inspection timed out"),
            "{error}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(15));
        let pid = (*pid_receiver.borrow()).expect("inspection timed out before an owned CLI spawn");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while super::super::records::process_start_time(pid).is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed-out container CLI was left alive");
    }

    /// #1120: a sidecar's spec joins its parent's network namespace, which
    /// an Apple Container VM can't, so it's refused before the CLI runs.
    #[test]
    fn create_refuses_a_sidecar_that_would_join_another_network() {
        let app: crate::config::app::AppSpec =
            toml::from_str("image = \"web:1\"\n[[sidecar]]\nname = \"proxy\"\n").unwrap();
        let parent = InstanceId("default__web-0".into());
        let app_spec = crate::grill::oci::generate_oci_spec(
            "web", "default", &app, &parent.0, None, "/cg", None, None,
        );
        let sidecar =
            crate::grill::oci::generate_sidecar_oci_spec(&app.sidecar[0], &app_spec, &parent);
        let error = AppleContainerGrill::create_command_args(
            &crate::grill::oci::sidecar_instance_id(&parent, "proxy"),
            &sidecar,
        )
        .unwrap_err();
        assert!(error.to_string().contains("VM of its own"), "{error}");
    }

    /// #1498: an init container's own env reaches the `container` CLI, on
    /// top of the app's.
    #[test]
    fn create_passes_an_init_containers_own_env() {
        let app: crate::config::app::AppSpec =
            toml::from_str("image = \"web:1\"\nenv = { MODE = \"app\" }\n").unwrap();
        let parent = InstanceId("default__web-0".into());
        let app_spec = crate::grill::oci::generate_oci_spec(
            "web", "default", &app, &parent.0, None, "/cg", None, None,
        );
        let init: crate::config::app::InitContainerSpec =
            toml::from_str("command = [\"wait\"]\nenv = { ADDR = \"frontend:80\" }\n").unwrap();
        let args = AppleContainerGrill::create_command_args(
            &InstanceId("default__web-0__init-0".into()),
            &crate::grill::oci::generate_init_oci_spec(&init, &app_spec),
        )
        .unwrap();
        for pair in [["-e", "ADDR=frontend:80"], ["-e", "MODE=app"]] {
            assert!(
                args.windows(2).any(|args| args == pair),
                "missing {pair:?}: {args:?}"
            );
        }
    }

    /// #3336: Apple Container can't mount `nosuid,nodev`, so it refuses a
    /// host-path volume rather than mount it without them, and takes one
    /// that says `holds_devices = true`.
    #[test]
    fn a_host_path_volume_is_refused_unless_it_holds_devices() {
        let args = |holds_devices: bool| {
            let app: crate::config::app::AppSpec = toml::from_str(&format!(
                "image = \"example:v1\"\n[[volumes]]\npath = \"/data\"\n\
                 source = \"/srv/data\"\nholds_devices = {holds_devices}\n"
            ))
            .unwrap();
            let spec = crate::grill::oci::generate_oci_spec(
                "web", "default", &app, "web-0", None, "/unused", None, None,
            );
            AppleContainerGrill::create_command_args(&InstanceId("apple-volume".into()), &spec)
        };
        let refusal = args(false).unwrap_err();
        assert!(
            refusal.to_string().contains("ro/rw options only"),
            "{refusal}"
        );
        let accepted = args(true).unwrap();
        assert!(
            accepted
                .iter()
                .any(|arg| arg == "type=bind,source=/srv/data,target=/data"),
            "{accepted:?}"
        );
    }

    #[test]
    fn create_preserves_mounts_identity_ports_and_process_settings() {
        let spec: OciSpec = serde_json::from_value(serde_json::json!({
            "root": {"path":"example:v1", "readonly":true},
            "process":{"args":["/bin/sleep","30"],"env":["KEY=value"],"cwd":"/work","user":{"uid":123,"gid":456}},
            "mounts":[{"destination":"/work","source":"/tmp/source with spaces","type":"bind","options":["bind","ro"]}],
            "linux":{"namespaces":[]},
            "port_mapping":{"host_port":30000,"container_port":8080}
        })).unwrap();
        let args =
            AppleContainerGrill::create_command_args(&InstanceId("apple-settings".into()), &spec)
                .unwrap();
        for pair in [
            ["--workdir", "/work"],
            ["--user", "123:456"],
            ["--publish", "0.0.0.0:30000:8080/tcp"],
            [
                "--mount",
                "type=bind,source=/tmp/source with spaces,target=/work,readonly",
            ],
        ] {
            assert!(
                args.windows(2).any(|args| args == pair),
                "missing {pair:?}: {args:?}"
            );
        }
        assert!(args.iter().any(|arg| arg == "--read-only"));
        assert!(args.ends_with(&["example:v1".into(), "/bin/sleep".into(), "30".into()]));
        for (quota, period) in [(50_000, 100_000), (100_000, 0), (0, 100_000)] {
            let mut fractional = spec.clone();
            fractional.linux.resources = Some(
                serde_json::from_value(serde_json::json!({"cpu":{"quota":quota,"period":period}}))
                    .unwrap(),
            );
            assert!(
                AppleContainerGrill::create_command_args(
                    &InstanceId("apple-cpu".into()),
                    &fractional
                )
                .is_err()
            );
        }
        let mut unsupported = spec.clone();
        unsupported.mounts[0].options.push("nosuid".into());
        assert!(
            AppleContainerGrill::create_command_args(
                &InstanceId("apple-settings".into()),
                &unsupported
            )
            .is_err()
        );
        let mut knobbed = spec.clone();
        knobbed.runtime_knobs =
            Some(toml::from_str("devices = [{ path = \"/dev/fuse\" }]\n").unwrap());
        let refusal = AppleContainerGrill::create_command_args(
            &InstanceId("apple-settings".into()),
            &knobbed,
        )
        .unwrap_err();
        assert!(
            refusal
                .to_string()
                .contains("runtime.devices /dev/fuse can't be applied"),
            "{refusal}"
        );
        assert!(refusal.to_string().contains("Apple Container"), "{refusal}");
        unsupported = spec;
        unsupported.mounts[0].source = Some("/tmp/source,target=/escape".into());
        assert!(
            AppleContainerGrill::create_command_args(
                &InstanceId("apple-settings".into()),
                &unsupported
            )
            .is_err()
        );
    }

    #[tokio::test]
    #[ignore = "requires Apple Container and RELIABURGER_APPLE_CONTAINER_TESTS=1; run with make test-apple"]
    async fn apple_serves_a_readonly_bind_mount_with_requested_identity_and_port() {
        assert!(apple_tests_enabled());
        let directory = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        tokio::fs::write(directory.path().join("index.html"), "apple-settings-work")
            .await
            .unwrap();
        // Leased: Apple Container binds it later, and a released `bind(0)`
        // port can be another process's by then (#3030).
        let port = crate::testkit::ports::reserve_port_block(1).unwrap();
        let id = InstanceId(format!("rb-apple-settings-{}", std::process::id()));
        let spec: OciSpec = serde_json::from_value(serde_json::json!({
            "root": {"path":crate::testkit::PINNED_TEST_WORKLOAD_IMAGE.replacen("docker.io/library/", "public.ecr.aws/docker/library/", 1), "readonly":true},
            "process":{"args":["/bin/httpd","-f","-p","8080","-h","/work"],"env":[],"cwd":"/work","user":{"uid":123,"gid":456}},
            "mounts":[{"destination":"/work","source":directory.path(),"type":"bind","options":["bind","ro"]}],
            "linux":{"namespaces":[]},
            "port_mapping":{"host_port":port,"container_port":8080}
        })).unwrap();
        let grill = AppleContainerGrill::new();
        let result: Result<(), String> = async {
            grill.create(&id, &spec).await.map_err(|e| e.to_string())?;
            grill.start(&id).await.map_err(|e| e.to_string())?;
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(3))
                .build()
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(20), async {
                loop {
                    if let Ok(response) =
                        client.get(format!("http://127.0.0.1:{port}/")).send().await
                        && response.status().is_success()
                        && response
                            .text()
                            .await
                            .is_ok_and(|body| body == "apple-settings-work")
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            })
            .await
            .map_err(|_| "published port did not serve the bind mount".to_string())?;
            let output = grill
                .exec(
                    &id,
                    &[
                        "/bin/sh".into(),
                        "-c".into(),
                        "id -u; id -g; pwd; awk '$2 == \"/\" {print $4}' /proc/mounts".into(),
                    ],
                )
                .await
                .map_err(|e| e.to_string())?
                .output;
            let lines: Vec<_> = output.lines().collect();
            if lines.len() < 4
                || lines[..3] != ["123", "456", "/work"]
                || !lines[3].split(',').any(|option| option == "ro")
            {
                return Err(format!("process settings were not applied: {output}"));
            }
            Ok(())
        }
        .await;
        let _ = grill.kill(&id).await;
        let _ = AppleContainerGrill::new()
            .container_command(&["rm", "-f", &id.0], &id)
            .await;
        result.unwrap();
    }

    fn apple_tests_enabled() -> bool {
        std::env::var("RELIABURGER_APPLE_CONTAINER_TESTS").is_ok()
    }

    #[test]
    fn parse_state_recognises_running_for_adoption() {
        // The real `container inspect` shape adoption keys off: a JSON array
        // whose entry carries a top-level lowercase `status`. A running
        // container is adoptable, a stopped one is not.
        let id = InstanceId("apple-0".to_string());
        let running = serde_json::json!([{
            "id": "apple-0",
            "status": "running",
            "networks": [{ "ipv4Address": "192.168.64.3/24" }]
        }]);
        assert_eq!(
            AppleContainerGrill::parse_state(&running, &id).unwrap(),
            ContainerState::Running
        );
        let stopped = serde_json::json!([{ "id": "apple-0", "status": "stopped" }]);
        assert_eq!(
            AppleContainerGrill::parse_state(&stopped, &id).unwrap(),
            ContainerState::Stopped
        );
    }

    #[test]
    fn parse_state_accepts_alternate_json_shapes() {
        let id = InstanceId("apple-0".to_string());
        // Bare-object and nested variants kept as fallbacks in case the CLI
        // schema shifts again.
        let lower = serde_json::json!({ "state": { "status": "running" } });
        assert_eq!(
            AppleContainerGrill::parse_state(&lower, &id).unwrap(),
            ContainerState::Running
        );
        let flat = serde_json::json!({ "Status": "created" });
        assert_eq!(
            AppleContainerGrill::parse_state(&flat, &id).unwrap(),
            ContainerState::Pending
        );
    }

    #[test]
    fn parse_container_ip_reads_the_networks_cidr_address() {
        // Real inspect shape: a single-element array with the IPv4 address as
        // CIDR under `networks[0].ipv4Address`. The prefix must be stripped.
        let inspect = serde_json::json!([{
            "id": "apple-0",
            "status": "running",
            "networks": [{
                "ipv4Address": "192.168.64.3/24",
                "ipv4Gateway": "192.168.64.1"
            }]
        }]);
        assert_eq!(
            AppleContainerGrill::parse_container_ip(&inspect),
            Some("192.168.64.3".parse().unwrap())
        );
        // No network information yields None rather than a bogus address.
        let empty = serde_json::json!([{ "id": "apple-0", "status": "running" }]);
        assert_eq!(AppleContainerGrill::parse_container_ip(&empty), None);
    }

    /// `container` 1.x moved the state and networks under a `status` object
    /// (#1535): `{"status": {"state": "running", "networks": [...]}}`, captured
    /// from `container inspect` 1.6.1 on 5 November 2026.
    #[test]
    fn parse_reads_the_status_object_of_container_1_x() {
        let id = InstanceId("apple-adopt-0".to_string());
        let running = serde_json::json!([{
            "configuration": { "id": "apple-adopt-0" },
            "id": "apple-adopt-0",
            "status": {
                "networks": [{
                    "hostname": "apple-adopt-0",
                    "ipv4Address": "192.168.64.6/24",
                    "ipv4Gateway": "192.168.64.1",
                    "network": "default"
                }],
                "startedDate": "2026-11-05T03:45:04Z",
                "state": "running"
            }
        }]);
        assert_eq!(
            AppleContainerGrill::parse_state(&running, &id).unwrap(),
            ContainerState::Running
        );
        assert_eq!(
            AppleContainerGrill::parse_container_ip(&running),
            Some("192.168.64.6".parse().unwrap())
        );
        let stopped = serde_json::json!([{
            "configuration": { "id": "apple-adopt-0" },
            "status": { "networks": [], "state": "stopped" }
        }]);
        assert_eq!(
            AppleContainerGrill::parse_state(&stopped, &id).unwrap(),
            ContainerState::Stopped
        );
        assert_eq!(AppleContainerGrill::parse_container_ip(&stopped), None);
    }

    #[test]
    fn parse_state_rejects_unknown_status() {
        let id = InstanceId("apple-0".to_string());
        let weird = serde_json::json!({ "State": { "Status": "banana" } });
        assert!(AppleContainerGrill::parse_state(&weird, &id).is_err());
    }

    #[test]
    fn a_stop_only_sends_the_stop_signal() {
        let id = InstanceId("apple-0".to_string());
        assert_eq!(
            AppleContainerGrill::stop_command_args(&id, super::super::stop::StopSignal::Term),
            ["kill", "--signal", "SIGTERM", "apple-0"]
        );
        assert_eq!(
            AppleContainerGrill::stop_command_args(&id, super::super::stop::StopSignal::Int),
            ["kill", "--signal", "SIGINT", "apple-0"]
        );
    }

    #[test]
    fn exec_command_does_not_insert_a_docker_style_separator() {
        let id = InstanceId("apple-0".to_string());
        let args = AppleContainerGrill::exec_command_args(
            &id,
            &[
                "/bin/sh".to_string(),
                "-c".to_string(),
                "printf ok".to_string(),
            ],
        );
        assert_eq!(args, ["exec", "apple-0", "/bin/sh", "-c", "printf ok"]);
        assert!(!args.iter().any(|argument| argument == "--"));
    }

    #[tokio::test]
    #[ignore = "requires Apple Container and RELIABURGER_APPLE_CONTAINER_TESTS=1; run with make test-apple"]
    async fn pinned_test_workload_runs_under_apple_container() {
        assert!(
            apple_tests_enabled(),
            "set RELIABURGER_APPLE_CONTAINER_TESTS=1 after installing and starting Apple Container"
        );

        let grill = AppleContainerGrill::new();
        let id = InstanceId("apple-pinned-workload-0".to_string());
        let _ = AppleContainerGrill::new()
            .container_command(&["rm", "-f", &id.0], &id)
            .await;
        let spec = crate::grill::oci::OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease: false,
            port_mapping: None,
            stop: None,
            root: crate::grill::oci::OciRoot {
                path: crate::testkit::PINNED_TEST_WORKLOAD_IMAGE.to_string(),
                readonly: false,
            },
            process: crate::grill::oci::OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec!["/bin/sleep".to_string(), "30".to_string()],
                env: vec!["TEST=1".to_string()],
                provider_env: Vec::new(),
                cwd: "/".to_string(),
                user: crate::grill::oci::OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: vec![],
            linux: crate::grill::oci::OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: vec![],
                resources: None,
                cgroups_path: None,
                uid_mappings: None,
                gid_mappings: None,
                sysctl: Default::default(),
                devices: Vec::new(),
            },
            runtime_knobs: None,
        };

        let result: Result<(), String> = async {
            grill
                .create(&id, &spec)
                .await
                .map_err(|error| format!("pinned image create failed: {error}"))?;
            grill
                .start(&id)
                .await
                .map_err(|error| format!("pinned image start failed: {error}"))?;
            if grill.state(&id).await.ok() != Some(ContainerState::Running) {
                return Err("pinned image did not reach running".to_string());
            }
            let output = grill
                .exec(
                    &id,
                    &[
                        "/bin/sh".to_string(),
                        "-c".to_string(),
                        "printf reliaburger-pinned-workload".to_string(),
                    ],
                )
                .await
                .map_err(|error| format!("pinned image exec failed: {error}"))?
                .output;
            if output != "reliaburger-pinned-workload" {
                return Err(format!("unexpected pinned image output: {output:?}"));
            }
            Ok(())
        }
        .await;

        let _ = grill.kill(&id).await;
        let _ = AppleContainerGrill::new()
            .container_command(&["rm", "-f", &id.0], &id)
            .await;
        result.unwrap_or_else(|reason| panic!("{reason}"));
    }

    /// #1435: `container stop` gives a workload 5 s before it kills it,
    /// whatever the app's `stop_grace`. Bun owns the grace, so a stop only
    /// signals: a workload that takes 10 s to finish its work after SIGTERM
    /// gets to finish it.
    #[tokio::test]
    #[ignore = "requires Apple Container and RELIABURGER_APPLE_CONTAINER_TESTS=1; run with make test-apple"]
    async fn a_stop_only_signals_so_a_slow_workload_finishes_within_bun_s_grace() {
        assert!(
            apple_tests_enabled(),
            "set RELIABURGER_APPLE_CONTAINER_TESTS=1 after installing and starting Apple Container"
        );

        let grill = AppleContainerGrill::new();
        let id = InstanceId("apple-slow-stop-0".to_string());
        let _ = grill.container_command(&["rm", "-f", &id.0], &id).await;
        let spec = crate::grill::oci::OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease: false,
            port_mapping: None,
            stop: None,
            root: crate::grill::oci::OciRoot {
                path: crate::testkit::PINNED_TEST_WORKLOAD_IMAGE.to_string(),
                readonly: false,
            },
            process: crate::grill::oci::OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "trap 'sleep 10; echo finished-cleanly; exit 0' TERM; echo trapping; \
                     while true; do sleep 1; done"
                        .to_string(),
                ],
                env: vec![],
                provider_env: Vec::new(),
                cwd: "/".to_string(),
                user: crate::grill::oci::OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: vec![],
            linux: crate::grill::oci::OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: vec![],
                resources: None,
                cgroups_path: None,
                uid_mappings: None,
                gid_mappings: None,
                sysctl: Default::default(),
                devices: Vec::new(),
            },
            runtime_knobs: None,
        };

        let result: Result<(), String> = async {
            grill.create(&id, &spec).await.map_err(|e| e.to_string())?;
            grill.start(&id).await.map_err(|e| e.to_string())?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !grill
                .logs(&id)
                .await
                .unwrap_or_default()
                .contains("trapping")
            {
                if std::time::Instant::now() > deadline {
                    return Err("the workload never set its trap".into());
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }

            let begun = std::time::Instant::now();
            grill.stop(&id).await.map_err(|e| e.to_string())?;
            // The trap takes 10 s to finish, and `container stop` would kill
            // it at 5 s. So a stop that only signalled returns with the
            // workload still running; one that waited returns with it gone,
            // killed or finished. That's the check, not how long the stop
            // took, which a busy host stretches (#2955).
            if grill.state(&id).await.ok() == Some(ContainerState::Stopped) {
                return Err(format!(
                    "stop waited {:?}, until the workload had gone: it must only signal",
                    begun.elapsed()
                ));
            }
            // Bun's side of a 30 s grace: wait for the exit, then look.
            let deadline = begun + std::time::Duration::from_secs(30);
            while grill.state(&id).await.ok() != Some(ContainerState::Stopped) {
                if std::time::Instant::now() > deadline {
                    return Err("the workload never exited".into());
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            let logs = grill.logs(&id).await.unwrap_or_default();
            if !logs.contains("finished-cleanly") {
                return Err(format!(
                    "killed after {:?}, before its work was done: {logs:?}",
                    begun.elapsed()
                ));
            }
            // Stopping a workload that has already gone is no error.
            grill
                .stop(&id)
                .await
                .map_err(|e| format!("second stop: {e}"))
        }
        .await;

        let _ = grill.kill(&id).await;
        let _ = grill.container_command(&["rm", "-f", &id.0], &id).await;
        result.unwrap_or_else(|reason| panic!("{reason}"));
    }

    #[tokio::test]
    #[ignore = "requires Apple Container and RELIABURGER_APPLE_CONTAINER_TESTS=1; run with make test-apple"]
    async fn adopt_re_tracks_a_running_apple_container() {
        assert!(
            apple_tests_enabled(),
            "set RELIABURGER_APPLE_CONTAINER_TESTS=1 after installing and starting Apple Container"
        );

        let id = InstanceId("apple-adopt-0".to_string());
        let spec = crate::grill::oci::OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease: false,
            port_mapping: None,
            stop: None,
            root: crate::grill::oci::OciRoot {
                path: crate::testkit::PINNED_TEST_WORKLOAD_IMAGE.to_string(),
                readonly: false,
            },
            process: crate::grill::oci::OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec!["sleep".to_string(), "300".to_string()],
                env: vec![],
                provider_env: Vec::new(),
                cwd: "/".to_string(),
                user: crate::grill::oci::OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: vec![],
            linux: crate::grill::oci::OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: vec![],
                resources: None,
                cgroups_path: None,
                uid_mappings: None,
                gid_mappings: None,
                sysctl: Default::default(),
                devices: Vec::new(),
            },
            runtime_knobs: None,
        };

        // Best-effort cleanup of any leftover from an earlier aborted run, so
        // the test is idempotent (Apple keeps stopped containers around).
        let _ = AppleContainerGrill::new()
            .container_command(&["rm", "-f", &id.0], &id)
            .await;

        // One grill starts the container; a FRESH grill (as after a bun
        // exec, with empty in-memory state) adopts it.
        let starter = AppleContainerGrill::new();
        starter.create(&id, &spec).await.expect("create");
        starter.start(&id).await.expect("start");

        let record = crate::grill::records::InstanceRecord {
            schema: crate::grill::records::RECORD_SCHEMA,
            instance_id: id.0.clone(),
            namespace: "default".to_string(),
            app_name: "apple-adopt".to_string(),
            replica_index: 0,
            image: crate::testkit::PINNED_TEST_WORKLOAD_IMAGE.to_string(),
            runtime: crate::grill::records::RuntimeKind::Apple,
            pid: 0,
            pid_started_at: 0,
            boot_id: None,
            runc_container_id: None,
            log_stem: None,
            host_port: None,
            app_spec: None,
            oci_spec: spec.clone(),
            rootless_network: None,
            sidecar_restarts: None,
        };

        let fresh = AppleContainerGrill::new();
        let adopted = fresh.adopt(&id, &record).await.expect("adopt");
        assert!(adopted, "a running Apple container should be adopted");
        assert_eq!(
            fresh.state(&id).await.ok(),
            Some(ContainerState::Running),
            "adopted container should still be running"
        );

        // A vanished container declines adoption.
        let _ = AppleContainerGrill::new()
            .container_command(&["rm", "-f", &id.0], &id)
            .await;
        let after_removal = AppleContainerGrill::new()
            .adopt(&id, &record)
            .await
            .expect("adopt after removal");
        assert!(!after_removal, "a removed container must not be adopted");
    }
}
