//! Actual namespace cleanup must fence a delayed mutator whose Bun caller died.
#![cfg(target_os = "linux")]

use std::path::Path;
use std::time::Duration;

use reliaburger::grill::command::{ClaimedCommandExecutor, CommandOutput, RuntimeCommandExecutor};
use reliaburger::grill::netns;
use reliaburger::grill::runc_intent::{IntentConfiguration, IntentJournal, IntentPhase};
use reliaburger::grill::{InstanceId, OciSpec};

#[path = "support/runc_residue.rs"]
mod runc_residue;
use runc_residue::TestNamespaces;

const NODE_INDEX: u16 = 32_766;
const CONTAINER_INDEX: u16 = 500;

fn journal(root: &Path) -> IntentJournal {
    IntentJournal::new(
        root.join("intents"),
        IntentConfiguration {
            bundle_directory: root.join("bundles"),
            state_directory: root.join("state"),
            image_directory: root.join("images"),
            runc_program: "runc".into(),
            rootless: false,
            dns_nameserver: None,
            node_index: NODE_INDEX,
        },
    )
}

async fn create_executor(root: &Path, id: &InstanceId) -> ClaimedCommandExecutor {
    let spec: OciSpec = serde_json::from_value(serde_json::json!({
        "root": {"path": "/", "readonly": true},
        "process": {"args": ["original"], "env": [], "cwd": "/", "user": {"uid": 0, "gid": 0}},
        "mounts": [], "linux": {"namespaces": []}
    }))
    .unwrap();
    let claim = journal(root)
        .claim(id, None)
        .await
        .unwrap()
        .publish(&spec)
        .await
        .unwrap();
    ClaimedCommandExecutor::new(
        claim
            .supervise_commands(env!("CARGO_BIN_EXE_bun").into())
            .unwrap(),
    )
}

#[tokio::test]
#[ignore = "requires root, ip and nft; mutates isolated owned namespaces; run with make test-linux or scripts/release/qualify-oci-interruptions.sh"]
async fn owned_network_setup_and_forwarding_retire_through_the_generation() {
    assert!(nix::unistd::geteuid().is_root());
    let root = tempfile::tempdir().unwrap();
    let id = InstanceId(format!("rbtest-owned-net-{}", std::process::id()));
    // Claimed before it exists: a sweep in a test outside the host-network
    // group must not take it for a dead test's (#2332).
    let _namespaces = TestNamespaces::instance(&id);
    let executor = create_executor(root.path(), &id).await;
    let network = netns::setup_container_network_with_commands(
        &executor,
        &batch_directory(root.path()),
        &id,
        NODE_INDEX,
        CONTAINER_INDEX,
        false,
    )
    .await
    .unwrap();
    assert!(network.namespace_path.exists());
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    let _publication = netns::add_port_mapping_with_commands(&executor, &network, port, 8080)
        .await
        .unwrap();
    let cleanup = executor.seal(Duration::from_secs(30)).await.unwrap();
    netns::retire_address_forwarding_with_commands(&cleanup, network.container_ip)
        .await
        .unwrap();
    netns::teardown_container_network_with_commands(
        &cleanup,
        &batch_directory(root.path()),
        &network,
    )
    .await
    .unwrap();
    cleanup.finish(None).await.unwrap();
    assert!(!network.namespace_path.exists());
    assert!(!link_exists(&network.host_veth));
    assert_eq!(
        journal(root.path()).inventory().await.unwrap()[0].phase,
        IntentPhase::Retired { exit_code: None }
    );
}

#[tokio::test]
#[ignore = "requires root and ip; SIGKILL during real namespace preparation; run with make test-linux or scripts/release/qualify-oci-interruptions.sh"]
async fn killed_network_caller_cannot_publish_a_veth_after_recovered_retirement() {
    assert!(nix::unistd::geteuid().is_root());
    let root = tempfile::tempdir().unwrap();
    let id = InstanceId(format!("rbtest-killed-net-{}", std::process::id()));
    let _namespaces = TestNamespaces::instance(&id);
    let planned = netns::planned_container_network(&id, NODE_INDEX, CONTAINER_INDEX).unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "owned_network_fixture",
            "--nocapture",
        ])
        .env("RELIABURGER_NETWORK_FIXTURE", root.path())
        .env("RELIABURGER_NETWORK_ID", &id.0)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while !root.path().join("ready").exists() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "fixture exited before the delayed mutation"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // A prefix of the batch ran: the namespace and the veth, but not the
    // host end's address.
    assert!(planned.namespace_path.exists());
    assert!(link_exists(&planned.host_veth));
    assert!(!ip_output(&["-4", "address", "show", "dev", &planned.host_veth]).contains("inet"));
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    // The killed caller never unlinked its batch file. It stays in the
    // node's own directory, which Bun clears at startup, not in /tmp.
    let leftovers = std::fs::read_dir(batch_directory(root.path()))
        .unwrap()
        .count();
    assert_eq!(leftovers, 1);
    netns::remove_ip_batch_leftovers(&batch_directory(root.path())).unwrap();
    assert!(!batch_directory(root.path()).exists());
    let journal = journal(root.path());
    let claim = journal
        .claim(&id, journal.observe(&id).await.unwrap())
        .await
        .unwrap();
    let executor = ClaimedCommandExecutor::new(
        claim
            .supervise_commands(env!("CARGO_BIN_EXE_bun").into())
            .unwrap(),
    );
    let cleanup = executor.seal(Duration::from_secs(15)).await.unwrap();
    netns::teardown_container_network_with_commands(
        &cleanup,
        &batch_directory(root.path()),
        &planned,
    )
    .await
    .unwrap();
    cleanup.finish(None).await.unwrap();
    std::fs::write(root.path().join("release"), "continue").unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!planned.namespace_path.exists());
    assert!(!link_exists(&planned.host_veth));
    assert_eq!(
        journal.inventory().await.unwrap()[0].phase,
        IntentPhase::Retired { exit_code: None }
    );
}

/// What `ip args…` prints.
fn ip_output(args: &[&str]) -> String {
    let output = std::process::Command::new("ip")
        .args(args)
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The node's private directory for `ip -batch` files, as a runc node
/// keeps it beside its bundles.
fn batch_directory(root: &Path) -> std::path::PathBuf {
    root.join(".ip-batch")
}

/// Whether a link named `name` exists in this process's network namespace.
///
/// `/sys/class/net` lists the links of the namespace that mounted sysfs, not
/// the caller's: under `unshare --net`, as qualify-oci-interruptions.sh runs
/// this binary, a veth made in the new namespace is missing there and a
/// deleted one is never seen.
fn link_exists(name: &str) -> bool {
    std::process::Command::new("ip")
        .args(["link", "show", "dev", name])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// A batch that fails part way leaves its prefix, as a sequence of single
/// commands that failed at the same step did (#2621). Here a link already
/// holds the veth's name, so the batch makes the namespace and stops at the
/// veth. Teardown deletes both by name, and nothing is left.
#[tokio::test]
#[ignore = "requires root and ip; mutates isolated owned namespaces; run with make test-linux"]
async fn a_batch_that_fails_part_way_is_torn_down_like_single_commands() {
    assert!(nix::unistd::geteuid().is_root());
    let root = tempfile::tempdir().unwrap();
    let id = InstanceId(format!("rbtest-partial-net-{}", std::process::id()));
    let _namespaces = TestNamespaces::instance(&id);
    let planned = netns::planned_container_network(&id, NODE_INDEX, CONTAINER_INDEX).unwrap();
    ip(&["link", "add", &planned.host_veth, "type", "dummy"]);
    let executor = create_executor(root.path(), &id).await;
    let error = netns::setup_container_network_with_commands(
        &executor,
        &batch_directory(root.path()),
        &id,
        NODE_INDEX,
        CONTAINER_INDEX,
        false,
    )
    .await
    .err()
    .expect("a taken veth name fails the setup");
    assert!(error.to_string().contains("veth pair"), "{error}");
    assert!(
        planned.namespace_path.exists(),
        "the batch's first line ran"
    );
    assert!(
        !ip_output(&["-n", &format!("rb-{}", id.0), "link", "show", "eth0"]).contains("eth0"),
        "the batch went past the line that failed"
    );
    let cleanup = executor.seal(Duration::from_secs(30)).await.unwrap();
    netns::teardown_container_network_with_commands(
        &cleanup,
        &batch_directory(root.path()),
        &planned,
    )
    .await
    .unwrap();
    cleanup.finish(None).await.unwrap();
    assert!(!planned.namespace_path.exists());
    assert!(!link_exists(&planned.host_veth));
}

/// Make network namespace `name` the way `ip netns add` does for a test
/// with no guard.
fn add_namespace(name: &str) {
    let status = std::process::Command::new("ip")
        .args(["netns", "add", name])
        .status()
        .unwrap();
    assert!(status.success(), "ip netns add {name} failed");
}

/// The test that had no guard (#2332): another test's guard sweeps while
/// this one's namespace exists, unclaimed and young. Deleting it because
/// nothing claims it is what made `owned_network` lose its namespace half
/// way through setup. It stays, and goes only once it is older than any
/// test takes to claim one.
#[test]
#[ignore = "requires root and ip; run with make test-linux"]
fn a_sweep_leaves_a_young_unclaimed_test_namespace_alone() {
    assert!(nix::unistd::geteuid().is_root());
    let name = format!("rb-rbtest-unguarded-{}", std::process::id());
    let namespace = Path::new("/var/run/netns").join(&name);
    add_namespace(&name);
    drop(TestNamespaces::new([]));
    drop(runc_residue::RuncRoot::new());
    runc_residue::sweep_stale();
    assert!(namespace.exists(), "the sweep deleted a live test's {name}");

    runc_residue::sweep_stale_namespaces(Duration::ZERO);
    assert!(!namespace.exists(), "an old unclaimed {name} survived");
}

/// A namespace a live guard claims stays however old it is, and goes with
/// the guard.
#[test]
#[ignore = "requires root and ip; run with make test-linux"]
fn a_sweep_leaves_a_claimed_namespace_alone_and_its_guard_deletes_it() {
    assert!(nix::unistd::geteuid().is_root());
    let name = format!("rb-rbtest-claimed-{}", std::process::id());
    let namespace = Path::new("/var/run/netns").join(&name);
    let guard = TestNamespaces::new([name.clone()]);
    add_namespace(&name);
    runc_residue::sweep_stale_namespaces(Duration::ZERO);
    assert!(namespace.exists(), "the sweep deleted a claimed {name}");
    drop(guard);
    assert!(!namespace.exists(), "the guard left {name} behind");
}

/// A test killed outright leaves its claim naming a process that no longer
/// runs. The next guard's sweep releases that test's namespace at once.
#[test]
#[ignore = "requires root and ip; run with make test-linux"]
fn a_sweep_releases_the_namespace_of_a_test_that_died() {
    assert!(nix::unistd::geteuid().is_root());
    let name = format!("rb-rbtest-died-{}", std::process::id());
    let namespace = Path::new("/var/run/netns").join(&name);
    let guard = TestNamespaces::new([name.clone()]);
    add_namespace(&name);
    guard.abandon();
    assert!(namespace.exists());
    drop(TestNamespaces::new([]));
    assert!(
        !namespace.exists(),
        "a dead test's {name} survived the sweep"
    );
}

/// Runs the host side's `ip -batch` only part way, as a crash inside the
/// batch leaves it (#2621): its first two lines, the namespace and the veth
/// pair, and then, once the test releases it, the whole file.
struct PartlyAppliedBatch {
    executor: ClaimedCommandExecutor,
    root: std::path::PathBuf,
}

impl RuntimeCommandExecutor for PartlyAppliedBatch {
    async fn output(&self, program: &str, arguments: &[&str]) -> std::io::Result<CommandOutput> {
        if program == "ip" && arguments.first() == Some(&"-batch") {
            let ready = self.root.join("ready");
            let release = self.root.join("release");
            let mut gated = vec![
                "-c",
                "ready=$1; release=$2; file=$4; shift 2; head -n 2 \"$file\" | ip -batch - || exit 1; touch \"$ready\"; attempts=0; while [ ! -f \"$release\" ]; do attempts=$((attempts+1)); [ \"$attempts\" -le 1000 ] || exit 1; sleep 0.02; done; exec ip \"$@\"",
                "fixture",
                ready.to_str().unwrap(),
                release.to_str().unwrap(),
            ];
            gated.extend_from_slice(arguments);
            self.executor.output("/bin/sh", &gated).await
        } else {
            self.executor.output(program, arguments).await
        }
    }
}

#[tokio::test]
#[ignore = "subprocess fixture for owned namespace crash recovery"]
async fn owned_network_fixture() {
    let Some(root) = std::env::var_os("RELIABURGER_NETWORK_FIXTURE") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let id = InstanceId(std::env::var("RELIABURGER_NETWORK_ID").unwrap());
    let batch_directory = batch_directory(&root);
    let executor = PartlyAppliedBatch {
        executor: create_executor(&root, &id).await,
        root,
    };
    netns::setup_container_network_with_commands(
        &executor,
        &batch_directory,
        &id,
        NODE_INDEX,
        CONTAINER_INDEX,
        false,
    )
    .await
    .unwrap();
}

struct UncertainDeletion {
    added: std::sync::atomic::AtomicBool,
}

impl RuntimeCommandExecutor for UncertainDeletion {
    async fn output(&self, program: &str, arguments: &[&str]) -> std::io::Result<CommandOutput> {
        if program == "ip" || arguments.starts_with(&["delete", "element"]) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "old deletion may still execute",
            ));
        }
        if arguments.starts_with(&["add", "element"]) {
            self.added.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: b"masquerade @portmap".to_vec(),
            stderr: Vec::new(),
        })
    }
}

#[tokio::test]
async fn port_publication_refuses_an_uncertain_previous_deletion() {
    let executor = UncertainDeletion {
        added: std::sync::atomic::AtomicBool::new(false),
    };
    let network =
        netns::planned_container_network(&InstanceId("no-kernel-effects".into()), 1, 1).unwrap();
    let result = netns::add_port_mapping_with_commands(&executor, &network, 12000, 8080).await;
    assert!(
        result.is_err(),
        "unknown deletion was mistaken for a completed absent mapping"
    );
    assert!(!executor.added.load(std::sync::atomic::Ordering::Relaxed));
}

#[tokio::test]
async fn teardown_refuses_unknown_deletion_even_when_resources_currently_appear_absent() {
    let executor = UncertainDeletion {
        added: std::sync::atomic::AtomicBool::new(false),
    };
    let network =
        netns::planned_container_network(&InstanceId("no-kernel-effects".into()), 1, 1).unwrap();
    let root = tempfile::tempdir().unwrap();
    assert!(
        netns::teardown_container_network_with_commands(
            &executor,
            &batch_directory(root.path()),
            &network
        )
        .await
        .is_err()
    );
}

#[tokio::test]
#[ignore = "requires root, ip and ping; creates two isolated container networks; run with make test-linux or scripts/release/qualify-oci-interruptions.sh"]
async fn same_node_containers_have_independent_host_and_peer_routes() {
    assert!(nix::unistd::geteuid().is_root());
    if std::env::var_os("RELIABURGER_ISOLATED_PEER_ROUTES").is_none() {
        // Host forwarding policy belongs to the operator. Exercise routes in a
        // private network and mount tree without relaxing an unrelated firewall.
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            tokio::process::Command::new("unshare")
                .args([
                    "--net",
                    "--mount",
                    "--propagation",
                    "private",
                    "/bin/sh",
                    "-ec",
                    "mount -t tmpfs tmpfs /run; mkdir /run/netns; ip link set lo up; exec \"$@\"",
                    "peer-route-fixture",
                ])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "same_node_containers_have_independent_host_and_peer_routes",
                    "--nocapture",
                ])
                .env("RELIABURGER_ISOLATED_PEER_ROUTES", "1")
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            output.status.success(),
            "isolated peer routes failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut networks = Vec::new();
    let exercise = async {
        for index in 0..2 {
            let id = InstanceId(format!("rbtest-peer-route-{}-{index}", std::process::id()));
            networks.push(netns::setup_container_network(&id, NODE_INDEX - 1, index, false).await?);
        }
        for source in 0..2 {
            let destination = networks[1 - source].container_ip.to_string();
            let namespace = networks[source]
                .namespace_path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap();
            for (label, args) in [
                (
                    "host",
                    vec!["ping", "-c", "1", "-W", "1", destination.as_str()],
                ),
                (
                    "peer",
                    vec![
                        "ip",
                        "netns",
                        "exec",
                        namespace,
                        "ping",
                        "-c",
                        "1",
                        "-W",
                        "1",
                        destination.as_str(),
                    ],
                ),
            ] {
                let output = tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::process::Command::new(args[0])
                        .args(&args[1..])
                        .kill_on_drop(true)
                        .output(),
                )
                .await??;
                anyhow::ensure!(
                    output.status.success(),
                    "{label} cannot reach {destination}: {} {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    for network in networks.iter().rev() {
        netns::teardown_container_network(network).await.unwrap();
    }
    exercise.unwrap();
}

/// Deletes the test's network namespaces (and with them the veth pair).
struct NamespaceCleanup(Vec<String>);

impl Drop for NamespaceCleanup {
    fn drop(&mut self) {
        for name in &self.0 {
            let _ = std::process::Command::new("ip")
                .args(["netns", "del", name])
                .status();
        }
    }
}

fn ip(args: &[&str]) {
    let status = std::process::Command::new("ip")
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "ip {args:?} failed");
}

/// Run `work` on a thread that has joined the named network namespace, so
/// every socket it creates lives there.
fn in_namespace<T: Send + 'static>(name: &str, work: impl FnOnce() -> T + Send + 'static) -> T {
    let file = std::fs::File::open(format!("/run/netns/{name}")).unwrap();
    std::thread::spawn(move || {
        nix::sched::setns(file, nix::sched::CloneFlags::CLONE_NEWNET).unwrap();
        work()
    })
    .join()
    .unwrap()
}

/// Whether a TCP connect from `source` to `server:port` completes within a
/// short deadline. A dropped SYN shows up as a timeout.
fn connects_from(source: std::net::Ipv4Addr, server: std::net::Ipv4Addr, port: u16) -> bool {
    use std::net::SocketAddrV4;
    use std::os::fd::AsRawFd;

    use nix::sys::socket::{
        AddressFamily, SockFlag, SockType, SockaddrIn, bind, connect, setsockopt, socket, sockopt,
    };
    use nix::sys::time::{TimeVal, TimeValLike};

    let fd = socket(
        AddressFamily::Inet,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .unwrap();
    bind(
        fd.as_raw_fd(),
        &SockaddrIn::from(SocketAddrV4::new(source, 0)),
    )
    .unwrap();
    // On Linux a blocking connect honours SO_SNDTIMEO.
    setsockopt(&fd, sockopt::SendTimeout, &TimeVal::milliseconds(1500)).unwrap();
    connect(
        fd.as_raw_fd(),
        &SockaddrIn::from(SocketAddrV4::new(server, port)),
    )
    .is_ok()
}

/// `[security] operator_cidrs` admits the operator's address to the API port
/// and nothing else, as the kernel actually filters it: the perimeter
/// ruleset is applied inside a throwaway namespace, never the host's.
#[test]
#[ignore = "requires root, ip and nft; applies the perimeter ruleset inside isolated namespaces; run with make test-linux or scripts/release/qualify-oci-interruptions.sh"]
fn operator_cidr_reaches_the_api_port_but_not_cluster_ports() {
    use reliaburger::firewall::rules::{ClusterNodes, PerimeterConfig, generate_ruleset};
    use std::io::Write;
    use std::net::Ipv4Addr;

    assert!(nix::unistd::geteuid().is_root());
    let pid = std::process::id();
    let server_ns = format!("rbop-srv-{pid}");
    let client_ns = format!("rbop-cli-{pid}");
    let _cleanup = NamespaceCleanup(vec![server_ns.clone(), client_ns.clone()]);
    let server_link = format!("rbops{pid}");
    let client_link = format!("rbopc{pid}");

    ip(&["netns", "add", &server_ns]);
    ip(&["netns", "add", &client_ns]);
    ip(&[
        "link",
        "add",
        &server_link,
        "netns",
        &server_ns,
        "type",
        "veth",
        "peer",
        "name",
        &client_link,
        "netns",
        &client_ns,
    ]);
    ip(&[
        "-n",
        &server_ns,
        "addr",
        "add",
        "198.18.77.1/24",
        "dev",
        &server_link,
    ]);
    ip(&["-n", &server_ns, "link", "set", &server_link, "up"]);
    ip(&["-n", &server_ns, "link", "set", "lo", "up"]);
    ip(&[
        "-n",
        &client_ns,
        "addr",
        "add",
        "198.18.77.2/24",
        "dev",
        &client_link,
    ]);
    ip(&[
        "-n",
        &client_ns,
        "addr",
        "add",
        "198.18.77.3/24",
        "dev",
        &client_link,
    ]);
    ip(&["-n", &client_ns, "link", "set", &client_link, "up"]);

    let config = PerimeterConfig {
        enabled: true,
        operator_cidrs: vec!["198.18.77.2/32".to_string()],
        ..PerimeterConfig::default()
    };
    let ruleset = generate_ruleset(&config, &ClusterNodes::new(), &Default::default()).unwrap();
    let mut nft = std::process::Command::new("ip")
        .args(["netns", "exec", &server_ns, "nft", "-f", "-"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    nft.stdin
        .take()
        .unwrap()
        .write_all(ruleset.as_bytes())
        .unwrap();
    assert!(nft.wait().unwrap().success(), "nft rejected:\n{ruleset}");

    let server = Ipv4Addr::new(198, 18, 77, 1);
    let _listeners = in_namespace(&server_ns, move || {
        [9117, 9443].map(|port| std::net::TcpListener::bind((server, port)).unwrap())
    });

    let operator = Ipv4Addr::new(198, 18, 77, 2);
    let outsider = Ipv4Addr::new(198, 18, 77, 3);
    let results = in_namespace(&client_ns, move || {
        (
            connects_from(operator, server, 9117),
            connects_from(operator, server, 9443),
            connects_from(outsider, server, 9117),
        )
    });
    assert_eq!(
        results,
        (true, false, false),
        "(operator→API, operator→Raft, outsider→API)"
    );
}

/// Connect from `source` to `server:port` and read the one byte the far end
/// writes on accept, which says which listener answered. `None` when the
/// connection or the read doesn't complete within a short deadline.
fn greeting_from(source: std::net::Ipv4Addr, server: std::net::Ipv4Addr, port: u16) -> Option<u8> {
    use std::io::Read;
    use std::net::SocketAddrV4;
    use std::os::fd::AsRawFd;

    use nix::sys::socket::{
        AddressFamily, SockFlag, SockType, SockaddrIn, bind, connect, setsockopt, socket, sockopt,
    };
    use nix::sys::time::{TimeVal, TimeValLike};

    let fd = socket(
        AddressFamily::Inet,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .unwrap();
    bind(
        fd.as_raw_fd(),
        &SockaddrIn::from(SocketAddrV4::new(source, 0)),
    )
    .unwrap();
    setsockopt(&fd, sockopt::SendTimeout, &TimeVal::milliseconds(1500)).unwrap();
    connect(
        fd.as_raw_fd(),
        &SockaddrIn::from(SocketAddrV4::new(server, port)),
    )
    .ok()?;
    let mut stream = std::net::TcpStream::from(fd);
    stream
        .set_read_timeout(Some(Duration::from_millis(1500)))
        .unwrap();
    let mut byte = [0u8];
    stream.read_exact(&mut byte).ok()?;
    Some(byte[0])
}

/// Bind `address:port` inside `namespace` and answer every connection with
/// `greeting`, on a thread that lives as long as the test process.
fn greeter(namespace: &str, address: std::net::Ipv4Addr, port: u16, greeting: u8) {
    use std::io::Write;

    let listener = in_namespace(namespace, move || {
        std::net::TcpListener::bind((address, port)).unwrap()
    });
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.write_all(&[greeting]);
        }
    });
}

fn nft_in(namespace: &str, args: &[String]) {
    let status = std::process::Command::new("ip")
        .args(["netns", "exec", namespace, "nft"])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "nft {args:?} failed in {namespace}");
}

/// A published host port answers cluster members and nobody else, and the
/// port map rewrites only connections addressed to this node. Built from the
/// real port map rule and perimeter ruleset inside throwaway namespaces: a
/// node, one container behind a `veth-…` link, and a network holding a
/// cluster member (which also listens on the same port number) and an
/// outsider, who is also an operator allowed to the API port. That port sits
/// inside the host-port range and must stay reachable.
#[test]
#[ignore = "requires root, ip and nft; applies the port map and perimeter inside isolated namespaces; run with make test-linux or scripts/release/qualify-oci-interruptions.sh"]
fn published_ports_answer_members_only_and_rewrite_only_local_destinations() {
    use reliaburger::firewall::rules::{ClusterNodes, PerimeterConfig, generate_ruleset};
    use reliaburger::grill::portmap;
    use std::io::Write;
    use std::net::Ipv4Addr;

    assert!(nix::unistd::geteuid().is_root());
    let pid = std::process::id();
    let node_ns = format!("rbpm-node-{pid}");
    let network_ns = format!("rbpm-net-{pid}");
    let container_ns = format!("rbpm-ctr-{pid}");
    let _cleanup = NamespaceCleanup(vec![
        node_ns.clone(),
        network_ns.clone(),
        container_ns.clone(),
    ]);
    let uplink = format!("rbpmu{pid}");
    let peer = format!("rbpmp{pid}");
    let host_veth = format!("veth-{pid}");
    let container_veth = format!("rbpmc{pid}");

    for namespace in [&node_ns, &network_ns, &container_ns] {
        ip(&["netns", "add", namespace]);
        ip(&["-n", namespace, "link", "set", "lo", "up"]);
    }
    ip(&[
        "link",
        "add",
        &uplink,
        "netns",
        &node_ns,
        "type",
        "veth",
        "peer",
        "name",
        &peer,
        "netns",
        &network_ns,
    ]);
    ip(&[
        "link",
        "add",
        &host_veth,
        "netns",
        &node_ns,
        "type",
        "veth",
        "peer",
        "name",
        &container_veth,
        "netns",
        &container_ns,
    ]);
    ip(&[
        "-n",
        &node_ns,
        "addr",
        "add",
        "198.18.78.1/24",
        "dev",
        &uplink,
    ]);
    ip(&[
        "-n",
        &node_ns,
        "addr",
        "add",
        "10.98.0.1/24",
        "dev",
        &host_veth,
    ]);
    ip(&[
        "-n",
        &network_ns,
        "addr",
        "add",
        "198.18.78.2/24",
        "dev",
        &peer,
    ]);
    ip(&[
        "-n",
        &network_ns,
        "addr",
        "add",
        "198.18.78.3/24",
        "dev",
        &peer,
    ]);
    ip(&[
        "-n",
        &container_ns,
        "addr",
        "add",
        "10.98.0.2/24",
        "dev",
        &container_veth,
    ]);
    ip(&["-n", &node_ns, "link", "set", &uplink, "up"]);
    ip(&["-n", &node_ns, "link", "set", &host_veth, "up"]);
    ip(&["-n", &network_ns, "link", "set", &peer, "up"]);
    ip(&["-n", &container_ns, "link", "set", &container_veth, "up"]);
    ip(&[
        "-n",
        &container_ns,
        "route",
        "add",
        "default",
        "via",
        "10.98.0.1",
    ]);
    let forwarding = std::process::Command::new("ip")
        .args([
            "netns",
            "exec",
            &node_ns,
            "sysctl",
            "-qw",
            "net.ipv4.ip_forward=1",
        ])
        .status()
        .unwrap();
    assert!(forwarding.success());

    // The node's `reliaburger` table as `grill::netns` builds it.
    let words = |text: &str| text.split(' ').map(String::from).collect::<Vec<_>>();
    nft_in(&node_ns, &words("add table ip reliaburger"));
    for (chain, priority) in [("prerouting", -100), ("postrouting", 100)] {
        nft_in(
            &node_ns,
            &[
                "add".into(),
                "chain".into(),
                "ip".into(),
                "reliaburger".into(),
                chain.into(),
                format!("{{ type nat hook {chain} priority {priority} ; }}"),
            ],
        );
    }
    nft_in(
        &node_ns,
        &words("add rule ip reliaburger postrouting ip saddr 10.0.0.0/8 masquerade"),
    );
    nft_in(&node_ns, &portmap::portmap_definition());
    nft_in(&node_ns, &portmap::map_rule());
    nft_in(
        &node_ns,
        &portmap::element_add(&portmap::PortMapEntry {
            host_port: 21000,
            container_ip: Ipv4Addr::new(10, 98, 0, 2),
            container_port: 8080,
        }),
    );

    let node = Ipv4Addr::new(198, 18, 78, 1);
    let member = Ipv4Addr::new(198, 18, 78, 2);
    let outsider = Ipv4Addr::new(198, 18, 78, 3);
    let container = Ipv4Addr::new(10, 98, 0, 2);
    let nodes: ClusterNodes = [std::net::IpAddr::V4(member)].into();
    // The API port sits inside the host-port range, as the soak's 29117
    // does, and the outsider is an operator allowed to reach it.
    let config = PerimeterConfig {
        management_port: 29117,
        operator_cidrs: vec![format!("{outsider}/32")],
        ..PerimeterConfig::default()
    };
    // Only the published port is in the set: ingress, also inside the
    // range, answers everyone.
    let ruleset = generate_ruleset(&config, &nodes, &[21000].into()).unwrap();
    let mut nft = std::process::Command::new("ip")
        .args(["netns", "exec", &node_ns, "nft", "-f", "-"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    nft.stdin
        .take()
        .unwrap()
        .write_all(ruleset.as_bytes())
        .unwrap();
    assert!(nft.wait().unwrap().success(), "nft rejected:\n{ruleset}");

    // The local container behind host port 21000, and the member's own
    // service on the same port number.
    greeter(&container_ns, container, 8080, b'L');
    greeter(&network_ns, member, 21000, b'R');
    // Bun's own API, on the node, on a port inside the range.
    greeter(&node_ns, node, 29117, b'A');
    greeter(&node_ns, node, 28080, b'I');
    // A third address on the network: neither member nor operator.
    ip(&[
        "-n",
        &network_ns,
        "addr",
        "add",
        "198.18.78.4/24",
        "dev",
        &peer,
    ]);
    let stranger = Ipv4Addr::new(198, 18, 78, 4);

    let (member_reached, outsider_reached, operator_reached_api, stranger_reached) =
        in_namespace(&network_ns, move || {
            (
                greeting_from(member, node, 21000),
                greeting_from(outsider, node, 21000),
                greeting_from(outsider, node, 29117),
                (
                    greeting_from(stranger, node, 28080),
                    greeting_from(stranger, node, 29117),
                    greeting_from(stranger, node, 21000),
                ),
            )
        });
    let container_reached = in_namespace(&container_ns, move || {
        greeting_from(container, member, 21000)
    });
    assert_eq!(
        (
            member_reached,
            outsider_reached,
            container_reached,
            operator_reached_api,
            stranger_reached,
        ),
        (
            Some(b'L'),
            None,
            Some(b'R'),
            Some(b'A'),
            (Some(b'I'), None, None)
        ),
        "(member→published port, outsider→published port, container→member's port, \
         operator→API port inside the range, \
         stranger→(ingress inside the range, API, published port))"
    );
}

/// #2537: the perimeter closes the ports Bun has published and leaves the
/// rest of `[network] port_range` to whoever listens there. Two workloads'
/// ports, covered through the real `PublishedPorts` with `nft` inside a
/// throwaway namespace, answer the cluster member and not the outsider; a
/// host listener on a port nobody allocated answers both.
///
/// Then Bun "crashes": a new `PublishedPorts` starts from nothing, its
/// allocator holding only the adopted workload's port. Its first rebuild
/// keeps that port closed and lets the gone workload's port go.
#[tokio::test]
#[ignore = "requires root, ip and nft; applies the perimeter ruleset inside isolated namespaces; run with make test-linux or scripts/release/qualify-oci-interruptions.sh"]
async fn an_outsider_reaches_an_unused_port_in_the_range_but_not_the_published_ones() {
    use reliaburger::firewall::published::{Nft, PublishedPorts};
    use reliaburger::firewall::rules::{ClusterNodes, PerimeterConfig, generate_ruleset};
    use reliaburger::grill::port::PortAllocator;
    use std::net::Ipv4Addr;

    assert!(nix::unistd::geteuid().is_root());
    let pid = std::process::id();
    let node_ns = format!("rbpub-node-{pid}");
    let network_ns = format!("rbpub-net-{pid}");
    let _cleanup = NamespaceCleanup(vec![node_ns.clone(), network_ns.clone()]);
    let node_link = format!("rbpubn{pid}");
    let network_link = format!("rbpubc{pid}");
    for namespace in [&node_ns, &network_ns] {
        ip(&["netns", "add", namespace]);
        ip(&["-n", namespace, "link", "set", "lo", "up"]);
    }
    ip(&[
        "link",
        "add",
        &node_link,
        "netns",
        &node_ns,
        "type",
        "veth",
        "peer",
        "name",
        &network_link,
        "netns",
        &network_ns,
    ]);
    let node = Ipv4Addr::new(198, 18, 79, 1);
    let member = Ipv4Addr::new(198, 18, 79, 2);
    let outsider = Ipv4Addr::new(198, 18, 79, 3);
    ip(&[
        "-n",
        &node_ns,
        "addr",
        "add",
        "198.18.79.1/24",
        "dev",
        &node_link,
    ]);
    for address in ["198.18.79.2/24", "198.18.79.3/24"] {
        ip(&[
            "-n",
            &network_ns,
            "addr",
            "add",
            address,
            "dev",
            &network_link,
        ]);
    }
    ip(&["-n", &node_ns, "link", "set", &node_link, "up"]);
    ip(&["-n", &network_ns, "link", "set", &network_link, "up"]);

    let nft = || {
        Nft::with_command(
            ["ip", "netns", "exec", &node_ns, "nft"]
                .map(String::from)
                .to_vec(),
        )
    };
    let config = PerimeterConfig::default();
    let nodes: ClusterNodes = [std::net::IpAddr::V4(member)].into();
    let render = |ports: &std::collections::BTreeSet<u16>| generate_ruleset(&config, &nodes, ports);

    let allocator = PortAllocator::new(21000, 21003).without_host_probe();
    let published = PublishedPorts::new(allocator.clone(), nft());
    published.set_enabled(true);
    published.rebuild(render).await.unwrap();

    // Two workloads publish their ports: each is covered before its
    // listener exists, as a launch does.
    let first = allocator.allocate().await.unwrap();
    let second = allocator.allocate().await.unwrap();
    published.cover(first).await.unwrap();
    published.cover(second).await.unwrap();
    let unused = (21000..21003)
        .find(|port| ![first, second].contains(port))
        .unwrap();
    greeter(&node_ns, node, first, b'1');
    greeter(&node_ns, node, second, b'2');
    // Someone else's service, inside the range, on a port Bun never gave out.
    greeter(&node_ns, node, unused, b'H');

    let reach = |from: Ipv4Addr| {
        in_namespace(&network_ns, move || {
            [first, second, unused].map(|port| greeting_from(from, node, port))
        })
    };
    assert_eq!(
        (reach(outsider), reach(member)),
        (
            [None, None, Some(b'H')],
            [Some(b'1'), Some(b'2'), Some(b'H')]
        ),
        "(outsider, member) → (first published, second published, unused)"
    );

    // A new Bun after a crash: only the first workload was adopted, so only
    // its port is reserved. Covering a new port waits for the rebuild, which
    // renders the adopted port and lets the gone workload's go.
    let allocator = PortAllocator::new(21000, 21003).without_host_probe();
    allocator.reserve(first).await.unwrap();
    let restarted = PublishedPorts::new(allocator.clone(), nft());
    restarted.set_enabled(true);
    assert!(restarted.needs_rebuild());
    assert_eq!(restarted.rebuild(render).await.unwrap(), [first].into());
    assert_eq!(
        reach(outsider),
        [None, Some(b'2'), Some(b'H')],
        "after the restart's rebuild: (adopted, released, unused)"
    );
}
