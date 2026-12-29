//! Real rootless OCI ownership, independent of Bun adoption records.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::time::Duration;

use reliaburger::grill::runc::RuncGrill;
use reliaburger::grill::{ContainerState, Grill, ImageStore, InstanceId, OciSpec};

#[path = "support/bun_process.rs"]
mod bun_process;

#[tokio::test]
#[ignore = "requires an unprivileged Linux user and runc in PATH; run with make test-rootless-runc"]
async fn rootless_cluster_refuses_before_ownership_recovery_for_every_selection() {
    assert!(!nix::unistd::geteuid().is_root());
    for runtime in ["runc", "auto"] {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("node.toml");
        std::fs::write(
            &config,
            format!(
                "[storage]\ndata = '{0}/data'\nimages = '{0}/images'\nlogs = '{0}/logs'\nmetrics = '{0}/metrics'\nvolumes = '{0}/volumes'\n",
                root.path().display()
            ),
        ).unwrap();
        // Every test Bun keeps workloads out of the lease range (#2261).
        bun_process::use_test_workload_ports(&config);
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_bun"));
        command
            .args(["--cluster", "--runtime", runtime, "--listen", "127.0.0.1:0"])
            .arg("--config")
            .arg(&config)
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(10), command.output())
            .await
            .expect("unsupported rootless cluster must refuse promptly")
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(
            stderr.contains("rootless runc clusters are unsupported in 0.1.0"),
            "runtime={runtime}: {stderr}"
        );
        assert!(stderr.contains("without --cluster"));
        assert!(stderr.contains("rootful Linux Runc"));
        // The refusal comes before Bun touches storage at all: no state
        // marker, upload lock, upgrade store or runtime ownership (#813).
        // Work started first, such as hashing the 850 MB debug binary, also
        // held the exit for up to 16 s on a loaded host.
        let created: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "node.toml")
            .collect();
        assert!(
            created.is_empty(),
            "runtime={runtime}: refusal touched storage: {created:?}"
        );
    }
}

fn runtime(root: &Path) -> RuncGrill {
    RuncGrill::new(
        root.join("bundles"),
        ImageStore::new(root.join("images")),
        true,
        root.join("state"),
        if root.join("bun-wrapper").exists() {
            root.join("bun-wrapper")
        } else {
            env!("CARGO_BIN_EXE_bun").into()
        },
    )
    .unwrap()
}

fn specification(root: &Path, script: &str) -> OciSpec {
    let mut spec: OciSpec = serde_json::from_value(serde_json::json!({
        "root": {"path": "/empty-fixture", "readonly": true},
        "process": {"args": ["/bin/busybox", "sh", "-c", script], "env": ["PATH=/bin"], "cwd": "/", "user": {"uid": 0, "gid": 0}},
        "mounts": [], "linux": {"namespaces": []}
    })).unwrap();
    spec.mounts = reliaburger::grill::oci::standard_mounts();
    spec.linux.namespaces = reliaburger::grill::oci::standard_namespaces(None);
    std::fs::create_dir_all(root.join("shared")).unwrap();
    spec.mounts.push(reliaburger::grill::oci::OciMount {
        destination: "/work".into(),
        source: Some(root.join("shared")),
        mount_type: Some("bind".into()),
        options: vec!["bind".into(), "rw".into()],
    });
    spec
}

fn install_fixture(root: &Path, id: &InstanceId) {
    let rootfs = root.join("bundles").join(&id.0).join("rootfs");
    std::fs::create_dir_all(rootfs.join("bin")).unwrap();
    std::fs::create_dir_all(rootfs.join("work")).unwrap();
    std::fs::copy("/usr/bin/busybox", rootfs.join("bin/busybox")).unwrap();
}

async fn read_page(url: &str) -> String {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match client.get(url).send().await {
                Ok(response) => return response.error_for_status().unwrap().text().await.unwrap(),
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .unwrap()
}

async fn stopped(runtime: &RuncGrill, id: &InstanceId) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while runtime.state(id).await.unwrap() != ContainerState::Stopped {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires unprivileged Linux user, rootless runc, slirp4netns and static busybox; run with make test-rootless-runc"]
async fn rootless_short_job_has_network_before_its_first_instruction() {
    assert!(!nix::unistd::geteuid().is_root());
    let root = tempfile::tempdir().unwrap();
    let id = InstanceId("rootless-short".into());
    let first = runtime(root.path());
    first
        .create(
            &id,
            &specification(
                root.path(),
                "/bin/busybox ip link show tap0 >/dev/null || exit 91; printf network-ready; exit 7",
            ),
        )
        .await
        .unwrap();
    install_fixture(root.path(), &id);
    first.start(&id).await.unwrap();
    drop(first);
    let recovered = runtime(root.path());
    stopped(&recovered, &id).await;
    assert_eq!(recovered.exit_code(&id).await.unwrap(), Some(7));
    assert!(recovered.logs(&id).await.unwrap().contains("network-ready"));
    assert!(!root.path().join("state").join(&id.0).exists());
}

/// #3274: rootless runc takes a managed volume's `nosuid,nodev` too (a
/// user namespace may add mount flags, never clear them), and the
/// container sees both on the mount.
#[tokio::test]
#[ignore = "requires unprivileged Linux user, rootless runc, slirp4netns and static busybox; run with make test-rootless-runc"]
async fn rootless_managed_volume_mount_is_nosuid_and_nodev() {
    assert!(!nix::unistd::geteuid().is_root());
    let root = tempfile::tempdir().unwrap();
    let id = InstanceId("rootless-nosuid".into());
    let runtime = runtime(root.path());
    let mut spec = specification(
        root.path(),
        "/bin/busybox grep ' /work ' /proc/self/mounts; exit 0",
    );
    let work = spec
        .mounts
        .iter_mut()
        .find(|mount| mount.destination == Path::new("/work"))
        .unwrap();
    work.options = reliaburger::grill::oci::VOLUME_MOUNT_OPTIONS
        .iter()
        .map(|option| option.to_string())
        .collect();
    runtime.create(&id, &spec).await.unwrap();
    install_fixture(root.path(), &id);
    runtime.start(&id).await.unwrap();
    stopped(&runtime, &id).await;
    let logs = runtime.logs(&id).await.unwrap();
    assert_eq!(runtime.exit_code(&id).await.unwrap(), Some(0), "{logs}");
    let options = logs
        .split_whitespace()
        .nth(3)
        .unwrap_or_else(|| panic!("no /work mount: {logs}"));
    let options: Vec<_> = options.split(',').collect();
    assert!(
        options.contains(&"nosuid") && options.contains(&"nodev"),
        "{logs}"
    );
}

/// #3336: rootless runc mounts a host-path volume `nosuid,nodev` too, with
/// the options the spec builder picks for one.
#[tokio::test]
#[ignore = "requires unprivileged Linux user, rootless runc, slirp4netns and static busybox; run with make test-rootless-runc"]
async fn rootless_host_path_volume_mount_is_nosuid_and_nodev() {
    assert!(!nix::unistd::geteuid().is_root());
    let root = tempfile::tempdir().unwrap();
    let id = InstanceId("rootless-hostpath".into());
    let runtime = runtime(root.path());
    let mut spec = specification(
        root.path(),
        "/bin/busybox grep ' /work ' /proc/self/mounts; exit 0",
    );
    let work = spec
        .mounts
        .iter_mut()
        .find(|mount| mount.destination == Path::new("/work"))
        .unwrap();
    let volume = reliaburger::config::types::VolumeSpec {
        path: work.destination.clone(),
        source: work.source.clone(),
        size: None,
        holds_devices: false,
    };
    work.options = reliaburger::grill::oci::volume_mount_options(&volume)
        .iter()
        .map(|option| option.to_string())
        .collect();
    runtime.create(&id, &spec).await.unwrap();
    install_fixture(root.path(), &id);
    runtime.start(&id).await.unwrap();
    stopped(&runtime, &id).await;
    let logs = runtime.logs(&id).await.unwrap();
    assert_eq!(runtime.exit_code(&id).await.unwrap(), Some(0), "{logs}");
    let options = logs
        .split_whitespace()
        .nth(3)
        .unwrap_or_else(|| panic!("no /work mount: {logs}"));
    let options: Vec<_> = options.split(',').collect();
    assert!(
        options.contains(&"nosuid") && options.contains(&"nodev"),
        "{logs}"
    );
}

#[tokio::test]
#[ignore = "requires unprivileged Linux user, rootless runc, slirp4netns and static busybox; run with make test-rootless-runc"]
async fn rootless_port_and_launcher_survive_recovery_and_helper_replacement() {
    use reliaburger::grill::oci::PortMapping;
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("long-data-path-".repeat(12));
    std::fs::create_dir(&data).unwrap();
    let id = InstanceId("rootless-port".into());
    // Slirp binds this on every helper start. A `bind(0)` port would come
    // from the ephemeral range other tests' Bun processes rebind from (#734).
    let host_port = bun_process::reserve_port_block_lease(1);
    let port = host_port.base;
    let mut spec = specification(
        &data,
        "printf launch >> /work/launches; exec /bin/busybox httpd -f -p 8080 -h /work",
    );
    spec.port_mapping = Some(PortMapping {
        host_port: port,
        container_port: 8080,
    });
    std::fs::write(data.join("shared/index.html"), "owned-rootless").unwrap();
    let first = runtime(&data);
    first.create(&id, &spec).await.unwrap();
    install_fixture(&data, &id);
    first.start(&id).await.unwrap();
    let launcher = first.pid(&id).await.unwrap().unwrap();
    let network = first.rootless_network_record(&id).await.unwrap();
    let url = format!("http://127.0.0.1:{port}");
    assert_eq!(read_page(&url).await, "owned-rootless");
    drop(first);
    let recovered = runtime(&data);
    assert_eq!(recovered.state(&id).await.unwrap(), ContainerState::Running);
    assert_eq!(recovered.pid(&id).await.unwrap(), Some(launcher));
    // Fault injection against a just-observed helper; production recovery uses its owner.
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(network.owner_pid as i32),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            recovered.state(&id).await.unwrap();
            if recovered
                .rootless_network_record(&id)
                .await
                .is_some_and(|record| record.owner_pid != network.owner_pid)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(recovered.pid(&id).await.unwrap(), Some(launcher));
    assert_eq!(
        std::fs::read_to_string(data.join("shared/launches")).unwrap(),
        "launch"
    );
    assert_eq!(read_page(&url).await, "owned-rootless");
    let socket = recovered
        .rootless_network_record(&id)
        .await
        .unwrap()
        .api_socket;
    recovered.kill(&id).await.unwrap();
    assert!(!socket.exists());
    assert!(!data.join("state").join(&id.0).exists());
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
    );
}

/// A published rootless httpd, started through `bun-wrapper` so a test can
/// break later helper starts. Returns the runtime, its helper and its URL.
async fn start_published_with_wrapper(
    data: &Path,
    id: &InstanceId,
) -> (
    RuncGrill,
    reliaburger::grill::records::RootlessNetworkRecord,
    String,
) {
    use reliaburger::grill::oci::PortMapping;
    use std::os::unix::fs::PermissionsExt;
    let quote = |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"));
    // With the marker present, every new helper exits before it serves its API.
    std::fs::write(
        data.join("bun-wrapper"),
        format!(
            "#!/bin/sh\nif [ \"$1\" = __rootless-network ] && [ -e {} ]; then\n  echo broken-helper >&2\n  exit 1\nfi\nexec {} \"$@\"\n",
            quote(&data.join("break-helper")),
            quote(Path::new(env!("CARGO_BIN_EXE_bun")))
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        data.join("bun-wrapper"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    // Slirp binds this on every helper start. A `bind(0)` port would come
    // from the ephemeral range other tests' Bun processes rebind from (#734).
    let host_port = bun_process::reserve_port_block_lease(1);
    let port = host_port.base;
    let mut spec = specification(data, "exec /bin/busybox httpd -f -p 8080 -h /work");
    spec.port_mapping = Some(PortMapping {
        host_port: port,
        container_port: 8080,
    });
    std::fs::write(data.join("shared/index.html"), "owned-rootless").unwrap();
    let runtime = runtime(data);
    runtime.create(id, &spec).await.unwrap();
    install_fixture(data, id);
    runtime.start(id).await.unwrap();
    let network = runtime.rootless_network_record(id).await.unwrap();
    let url = format!("http://127.0.0.1:{port}");
    assert_eq!(read_page(&url).await, "owned-rootless");
    (runtime, network, url)
}

#[tokio::test]
#[ignore = "requires unprivileged Linux user, rootless runc, slirp4netns and static busybox; run with make test-rootless-runc"]
async fn rootless_helper_dying_while_its_readiness_is_probed_is_replaced() {
    let root = tempfile::tempdir().unwrap();
    let id = InstanceId("rootless-probed".into());
    let (runtime, network, url) = start_published_with_wrapper(root.path(), &id).await;
    // Leave a dead socket file where the helper's API was, so supervision sees
    // a helper its owner still reports running but whose API refuses. That is
    // the window between a helper's death and its owner reaping it.
    std::fs::remove_file(&network.api_socket).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&network.api_socket).unwrap());
    let helper = nix::unistd::Pid::from_raw(network.owner_pid as i32);
    let killer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        nix::sys::signal::kill(helper, nix::sys::signal::Signal::SIGKILL).unwrap();
    });
    assert_eq!(runtime.state(&id).await.unwrap(), ContainerState::Running);
    killer.await.unwrap();
    let replacement = runtime.rootless_network_record(&id).await.unwrap();
    assert_ne!(replacement.owner_pid, network.owner_pid);
    assert_eq!(read_page(&url).await, "owned-rootless");
    runtime.kill(&id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires unprivileged Linux user, rootless runc, slirp4netns and static busybox; run with make test-rootless-runc"]
async fn rootless_helper_that_keeps_dying_is_reported_then_recovers() {
    let root = tempfile::tempdir().unwrap();
    let id = InstanceId("rootless-broken".into());
    let (runtime, network, url) = start_published_with_wrapper(root.path(), &id).await;
    std::fs::write(root.path().join("break-helper"), "").unwrap();
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(network.owner_pid as i32),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    let error = runtime.state(&id).await.unwrap_err().to_string();
    assert!(
        error.contains("exited before readiness") && error.contains("broken-helper"),
        "{error}"
    );
    std::fs::remove_file(root.path().join("break-helper")).unwrap();
    assert_eq!(runtime.state(&id).await.unwrap(), ContainerState::Running);
    assert_eq!(read_page(&url).await, "owned-rootless");
    runtime.kill(&id).await.unwrap();
}

/// A status read asks for the launcher's pid while state reads hold the
/// instance: here, each one retrying a network helper that keeps dying,
/// with backoff (#358). Nothing they do changes the launcher, so its pid
/// answers at once instead of queueing behind them past the status
/// deadline, and so do the exit code and the liveness check status reads
/// beside it (#456). A fresh runtime stands in for the Bun that just
/// exec'd.
#[tokio::test]
#[ignore = "requires unprivileged Linux user, rootless runc, slirp4netns and static busybox; run with make test-rootless-runc"]
async fn rootless_pid_answers_while_state_reads_hold_the_instance() {
    let root = tempfile::tempdir().unwrap();
    let id = InstanceId("rootless-busy".into());
    let (first, network, url) = start_published_with_wrapper(root.path(), &id).await;
    let launcher = first.pid(&id).await.unwrap().unwrap();
    drop(first);
    let runtime = runtime(root.path());
    assert_eq!(runtime.state(&id).await.unwrap(), ContainerState::Running);

    std::fs::write(root.path().join("break-helper"), "").unwrap();
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(network.owner_pid as i32),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    let busy: Vec<_> = (0..4)
        .map(|_| {
            let runtime = runtime.clone();
            let id = id.clone();
            tokio::spawn(async move { runtime.state(&id).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Each state read starts up to three helpers, with backoff, while it
    // holds the instance, so the four of them take seconds one after
    // another. A read queued behind them would answer only once the last had
    // finished. So the test asks whether one is still going when the answer
    // comes, not how long the answer took, which a busy host stretches
    // whatever the code does (#2955).
    let still_busy =
        |busy: &[tokio::task::JoinHandle<_>]| busy.iter().any(|read| !read.is_finished());
    assert_eq!(runtime.pid(&id).await.unwrap(), Some(launcher));
    assert!(still_busy(&busy), "the pid waited behind every state read");
    // Status asks for the exit code and whether the instance has exited
    // beside the pid, and a live launcher answers both too (#456).
    assert_eq!(runtime.exit_code(&id).await.unwrap(), None);
    assert!(
        still_busy(&busy),
        "the exit code waited behind every state read"
    );
    assert!(!runtime.has_exited(&id).await.unwrap());
    assert!(
        still_busy(&busy),
        "the liveness check waited behind every state read"
    );
    for read in busy {
        // Each fails or recovers; only whether the pid queued is under test.
        let _ = read.await.unwrap();
    }

    std::fs::remove_file(root.path().join("break-helper")).unwrap();
    assert_eq!(runtime.state(&id).await.unwrap(), ContainerState::Running);
    assert_eq!(read_page(&url).await, "owned-rootless");
    runtime.kill(&id).await.unwrap();
    assert_eq!(runtime.pid(&id).await.unwrap(), None);
}

#[tokio::test]
#[ignore = "requires unprivileged Linux user, rootless runc, slirp4netns and static busybox; run with make test-rootless-runc"]
async fn rootless_caller_death_recovers_without_an_adoption_record() {
    let root = tempfile::tempdir().unwrap();
    let mut caller = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "owned_rootless_fixture",
            "--ignored",
            "--nocapture",
        ])
        .env("RELIABURGER_OWNED_ROOTLESS_FIXTURE", root.path())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !root.path().join("ready").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    caller.kill().await.unwrap();
    caller.wait().await.unwrap();
    let recovered = runtime(root.path());
    let inventory = recovered.launch_inventory().await.unwrap().unwrap();
    assert_eq!(inventory.len(), 1);
    let id = &inventory[0].instance_id;
    assert_eq!(recovered.state(id).await.unwrap(), ContainerState::Running);
    assert_eq!(
        recovered
            .exec(
                id,
                &["/bin/busybox".into(), "echo".into(), "recovered".into()]
            )
            .await
            .unwrap()
            .output
            .trim(),
        "recovered"
    );
    recovered.kill(id).await.unwrap();
    assert_eq!(recovered.state(id).await.unwrap(), ContainerState::Stopped);
}

#[tokio::test]
#[ignore = "subprocess fixture for rootless caller death"]
async fn owned_rootless_fixture() {
    let Some(root) = std::env::var_os("RELIABURGER_OWNED_ROOTLESS_FIXTURE") else {
        return;
    };
    let root = PathBuf::from(root);
    let id = InstanceId("rootless-crash".into());
    let blocked = std::env::var_os("RELIABURGER_ROOTLESS_BLOCK_HELPER").is_some();
    if blocked {
        use std::os::unix::fs::PermissionsExt;
        let quote = |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"));
        std::fs::write(root.join("bun-wrapper"), format!("#!/bin/sh\nif [ \"$1\" = __rootless-network ]; then\n  : > {}\n  while [ ! -e {} ]; do sleep 0.02; done\nfi\nexec {} \"$@\"\n", quote(&root.join("helper-entered")), quote(&root.join("release-helper")), quote(Path::new(env!("CARGO_BIN_EXE_bun"))))).unwrap();
        std::fs::set_permissions(
            root.join("bun-wrapper"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }
    let runtime = runtime(&root);
    runtime
        .create(
            &id,
            &specification(
                &root,
                "printf launched > /work/launched; exec /bin/busybox sleep 60",
            ),
        )
        .await
        .unwrap();
    install_fixture(&root, &id);
    runtime.start(&id).await.unwrap();
    std::fs::write(root.join("ready"), "ready").unwrap();
    std::future::pending::<()>().await;
}

#[tokio::test]
#[ignore = "requires unprivileged Linux user, rootless runc, slirp4netns and static busybox; run with make test-rootless-runc"]
async fn caller_death_during_rootless_helper_startup_cannot_release_the_payload_later() {
    let root = tempfile::tempdir().unwrap();
    let mut caller = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "owned_rootless_fixture",
            "--ignored",
            "--nocapture",
        ])
        .env("RELIABURGER_OWNED_ROOTLESS_FIXTURE", root.path())
        .env("RELIABURGER_ROOTLESS_BLOCK_HELPER", "1")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !root.path().join("helper-entered").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    caller.kill().await.unwrap();
    caller.wait().await.unwrap();
    let recovered = runtime(root.path());
    let id = InstanceId("rootless-crash".into());
    recovered.kill(&id).await.unwrap();
    std::fs::write(root.path().join("release-helper"), "continue").unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(recovered.state(&id).await.unwrap(), ContainerState::Stopped);
    assert!(!root.path().join("shared/launched").exists());
    assert!(!root.path().join("state").join(&id.0).exists());
}

#[test]
fn rootless_helper_refuses_the_host_namespace_without_starting_slirp() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.path().join("api.sock");
    let error = reliaburger::grill::rootless::run_owned_helper(
        &root.path().join("missing-launcher"),
        std::process::id(),
        &socket,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("namespaces do not belong"),
        "{error}"
    );
    assert!(!socket.exists());
}

#[tokio::test]
#[ignore = "requires unprivileged Linux user, rootless runc, slirp4netns and static busybox; run with make test-rootless-runc"]
async fn helper_refuses_a_container_belonging_to_a_different_live_owner() {
    use reliaburger::grill::command::OwnedCommands;
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let id = InstanceId("rootless-parent-check".into());
    let runtime = runtime(root.path());
    runtime
        .create(
            &id,
            &specification(root.path(), "exec /bin/busybox sleep 60"),
        )
        .await
        .unwrap();
    install_fixture(root.path(), &id);
    runtime.start(&id).await.unwrap();
    let network = runtime.rootless_network_record(&id).await.unwrap();
    let other = OwnedCommands::new(root.path().join("other"), env!("CARGO_BIN_EXE_bun").into());
    let attempt = other
        .prepare(Path::new("/bin/sleep"), &["60".into()], &BTreeMap::new())
        .await
        .unwrap();
    other.start(&attempt).await.unwrap();
    let stem = other.log_stem(&attempt).unwrap();
    let api_directory = root.path().join("other-api");
    std::fs::create_dir(&api_directory).unwrap();
    std::fs::set_permissions(&api_directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = api_directory.join("api.sock");
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_bun"))
            .arg("__rootless-network")
            .arg("--launcher")
            .arg(stem.parent().unwrap())
            .arg("--container-pid")
            .arg(network.container_pid.to_string())
            .arg("--api-socket")
            .arg(&socket)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    other
        .retire(&attempt, Duration::from_secs(10))
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("namespaces do not belong"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!socket.exists());
    assert_eq!(runtime.state(&id).await.unwrap(), ContainerState::Running);
    assert_eq!(
        runtime
            .rootless_network_record(&id)
            .await
            .unwrap()
            .owner_pid,
        network.owner_pid
    );
    runtime.kill(&id).await.unwrap();
}
