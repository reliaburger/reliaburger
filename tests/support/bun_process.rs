//! Shared fixtures for black-box tests that launch the real `bun` binary.
//!
//! Each test gets a Bun child process with its own config and ports, drives
//! it through the compiled `relish` CLI (or `BunClient`), and tears it down on
//! `Drop`, including while unwinding from a panic. Included with
//! `#[path = "support/bun_process.rs"] mod bun_process;` (or
//! `"../support/bun_process.rs"` from `tests/suite/main.rs`).
//!
//! Not every consumer uses every helper, so the module allows dead code
//! rather than making each test binary import everything.
#![allow(dead_code)]

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

// A `#[path]` here is relative to this file's directory, so every binary that
// includes this module gets the helper without declaring it itself. A binary
// that also needs it directly reaches it as `bun_process::first_launch`.
#[path = "first_launch.rs"]
pub mod first_launch;
// Stops what a killed Bun left under its data directory (#3017).
#[path = "root_processes.rs"]
pub mod root_processes;

/// Pay the first launch of `bun`, `relish` and `testapp` in this test
/// process, all at once, before any helper starts a deadline (#1149). On
/// macOS a launch that `syspolicyd` hasn't assessed yet waits in a host-wide
/// queue, and nextest runs each test in a process of its own; see
/// `first_launch.rs`. Later calls in the same process return at once.
pub fn first_launch_binaries() {
    first_launch::first_launch(&[
        (Path::new(env!("CARGO_BIN_EXE_bun")), &["--version"]),
        (Path::new(env!("CARGO_BIN_EXE_relish")), &["--version"]),
        (Path::new(env!("CARGO_BIN_EXE_testapp")), &["--version"]),
    ]);
}

/// Keep a readable Bun log unchanged, or expose only the failed read's kind.
/// Error text and paths can contain sensitive fixture data and are omitted.
pub fn bun_log_diagnostic(log_path: &Path) -> String {
    match std::fs::read_to_string(log_path) {
        Ok(log) => log,
        Err(error) => format!("bun log-read-error kind={:?}", error.kind()),
    }
}

thread_local! {
    static TRACE_FIRST_RUN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Enable phase-only diagnostics on this first-run test thread. No argv, token
/// value, subprocess output or security-file contents are logged by the tracer.
pub fn enable_phase_diagnostics() {
    TRACE_FIRST_RUN.with(|enabled| enabled.set(true));
}

pub struct FixturePhase {
    name: &'static str,
    started: Instant,
    enabled: bool,
}

impl Drop for FixturePhase {
    fn drop(&mut self) {
        if self.enabled {
            eprintln!(
                "first-run phase={} end elapsed={:?} panicking={}",
                self.name,
                self.started.elapsed(),
                std::thread::panicking()
            );
        }
    }
}

pub fn fixture_phase(name: &'static str) -> FixturePhase {
    let enabled = TRACE_FIRST_RUN.with(std::cell::Cell::get);
    if enabled {
        eprintln!("first-run phase={name} begin");
    }
    FixturePhase {
        name,
        started: Instant::now(),
        enabled,
    }
}

fn safe_relish_phase(args: &[&str]) -> &'static str {
    // Only fixed semantic labels leave this function. Never interpolate args.
    if args.first() == Some(&"init") {
        return "cluster-init-command";
    }
    if args.first() == Some(&"join") {
        return "join-command";
    }
    if args.windows(2).any(|pair| pair == ["join-token", "create"]) {
        return "join-token-mint-command";
    }
    if args.windows(2).any(|pair| pair == ["token", "create"]) {
        return "bearer-mint-command";
    }
    if args.windows(2).any(|pair| pair == ["token", "list"]) {
        return "token-replication-probe-command";
    }
    if args.contains(&"nodes") {
        return "membership-nodes-command";
    }
    if args.contains(&"council") {
        return "membership-council-command";
    }
    if args.contains(&"apps") {
        return "apps-command";
    }
    if args.contains(&"status") {
        return "status-command";
    }
    if args.contains(&"apply") {
        return "apply-command";
    }
    "relish-command"
}

/// How long a helper waits for Bun or Relish before failing the test. A
/// hang guard: start-up takes seconds, but a debug or coverage Bun on a busy
/// host can take several times that, and the failure each wait catches is
/// "never" (#2955).
pub const WAIT: Duration = Duration::from_secs(90);

/// Stop a Mac idle-sleeping while the process `pid` runs.
///
/// A fixture's leases expire by the wall clock, which keeps running while
/// the Mac sleeps, but the test's own deadlines are `Instant`s, which on
/// macOS don't. A laptop that idles into sleep mid-test wakes with its
/// leases expired and their cleanup done, and the test fails as if the
/// product had lost its work (#1527). `caffeinate -i -w` holds an
/// idle-sleep assertion until `pid` exits. A closed lid still sleeps; the
/// runner's report names that case. Elsewhere this does nothing.
fn keep_host_awake_while_running(pid: u32) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let Ok(mut caffeinate) = Command::new("/usr/bin/caffeinate")
        .args(["-i", "-w", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    // caffeinate exits once `pid` does; reap it then.
    std::thread::spawn(move || {
        let _ = caffeinate.wait();
    });
}

/// A running `bun` child, terminated (SIGTERM, then SIGKILL) on drop.
///
/// Dropping it also stops whatever still runs under its data directory: the
/// process owners Bun launched, which outlive a Bun that was killed rather
/// than stopped, and with them their workloads (#3017).
///
/// To restart Bun on the same data directory, drop the old handle before
/// spawning the new one. A reassignment, `bun = BunProcess::spawn(..)`,
/// spawns the new Bun first and drops the old handle after, so that drop's
/// sweep finds the new Bun's owners under the shared directory and sends
/// them SIGTERM:
///
/// ```ignore
/// drop(bun);
/// let bun = BunProcess::spawn(&config, address, clustered, log_path);
/// ```
pub struct BunProcess {
    pub child: Child,
    pub log_path: PathBuf,
    /// The config's `[storage] data`, under which Bun's owners run. `None`
    /// when the config names none, and then nothing is swept.
    pub data: Option<PathBuf>,
}

/// How long the owners a Bun left behind get to stop their workloads after
/// SIGTERM before they're killed.
const OWNER_PATIENCE: Duration = Duration::from_secs(10);

/// The `[storage] data` directory `config` names, if it can be read.
pub fn data_directory(config: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(config).ok()?;
    let config = text.parse::<toml_edit::DocumentMut>().ok()?;
    let data = config.get("storage")?.get("data")?.as_str()?;
    Some(PathBuf::from(data))
}

impl BunProcess {
    /// Start Bun with the process runtime.
    pub fn spawn(config: &Path, address: SocketAddr, clustered: bool, log_path: PathBuf) -> Self {
        Self::spawn_runtime(config, address, clustered, log_path, "process")
    }

    /// Start Bun with the named runtime, logging stdout and stderr to `log_path`.
    pub fn spawn_runtime(
        config: &Path,
        address: SocketAddr,
        clustered: bool,
        log_path: PathBuf,
        runtime: &str,
    ) -> Self {
        first_launch_binaries();
        let _phase = fixture_phase("bun-child-spawn");
        use_test_workload_ports(config);
        let log = std::fs::File::create(&log_path).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_bun"));
        command
            .arg("--config")
            .arg(config)
            .arg("--listen")
            .arg(address.to_string())
            .arg("--runtime")
            .arg(runtime)
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log));
        if clustered {
            command.arg("--cluster");
        }
        let child = command.spawn().unwrap();
        keep_host_awake_while_running(child.id());
        Self {
            child,
            log_path,
            data: data_directory(config),
        }
    }

    /// Panic with Bun's log if the process has already exited.
    pub fn assert_running(&mut self) {
        if let Some(status) = self.child.try_wait().unwrap() {
            let log = bun_log_diagnostic(&self.log_path);
            panic!("bun exited before the first-run command ({status}):\n{log}");
        }
    }
}

impl Drop for BunProcess {
    fn drop(&mut self) {
        self.stop();
        // A Bun that stopped cleanly retired its owners, and this finds
        // nothing. One the test killed, or that crashed, left them running
        // for good, each in a process group of its own beyond any group
        // kill (#3017).
        if let Some(data) = &self.data {
            let killed = root_processes::stop_named(data, OWNER_PATIENCE);
            if !killed.is_empty() {
                eprintln!("bun fixture: SIGKILLed {killed:?}, which ignored SIGTERM");
            }
        }
    }
}

impl BunProcess {
    /// SIGTERM Bun and wait for it to stop its workloads and exit, then
    /// SIGKILL it if it hasn't.
    fn stop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        #[cfg(unix)]
        {
            let pid = nix::unistd::Pid::from_raw(self.child.id() as i32);
            let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
        }
        // Bun stops every workload before it exits, for up to
        // `shutdown_completion_bound()`. Killing it sooner would leave them
        // running with nobody to stop them.
        let deadline = Instant::now()
            + reliaburger::bun::agent::shutdown_completion_bound()
            + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Where test ports come from: below every ephemeral range the runners use
/// (Linux 32768–60999, macOS 49152–65535) and clear of the fixed ports the
/// in-process cluster suites hard-code (15000–26999, 30000 and up).
///
/// Ports the OS hands out with `bind(0)` are the wrong source. macOS assigns
/// ephemeral ports sequentially to `bind(0)` and `connect()` alike, so the
/// released port, and the next few after it, are exactly what the next
/// outgoing connections anywhere on the host receive. On a busy runner one of
/// them usually has before Bun binds, and Bun exits with "Address already in
/// use" however often the harness retries.
///
/// A port in this range is safe only while its lease is held, and only from
/// processes that take leases: every fixture's port comes from here, and no
/// test Bun hands a workload a port from here ([`TEST_WORKLOAD_PORTS`]).
pub const TEST_PORTS: std::ops::Range<u16> = 27000..30000;

/// The `[network] port_range` every test Bun gets, so the host ports it
/// hands workloads never land on a port another test holds a lease for
/// (#2261). Bun's default, 10000–32767, covers all of [`TEST_PORTS`]: a
/// workload could take a leased port while its owner's Bun was down between
/// a kill and a restart, and the restart then failed with "Address already
/// in use". This range lies below the fixed ports the in-process suites use
/// (15000–26999) and below every ephemeral range.
pub const TEST_WORKLOAD_PORTS: std::ops::Range<u16> = 10000..15000;

/// Give the node config at `path` [`TEST_WORKLOAD_PORTS`] as its
/// `[network] port_range`, unless it sets one that stays out of
/// [`TEST_PORTS`]. A range that overlaps the lease range is replaced: that's
/// almost always Bun's default, written out by a config that went through
/// `NodeConfig` and back, as every config built from `relish init`'s output
/// does. Every helper here that starts Bun calls it; a test that starts Bun
/// itself calls it on its config first. Edits in place and keeps the file's
/// comments. A missing or malformed file is left alone, for the tests that
/// start Bun on one to see it refused.
pub fn use_test_workload_ports(path: &Path) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(mut config) = text.parse::<toml_edit::DocumentMut>() else {
        return;
    };
    let range = config
        .get("network")
        .and_then(|network| network.get("port_range"));
    let bound = |key: &str| range.and_then(|range| range.get(key)?.as_integer());
    if let (Some(start), Some(end)) = (bound("start"), bound("end"))
        && (end <= i64::from(TEST_PORTS.start) || start >= i64::from(TEST_PORTS.end))
    {
        return;
    }
    let mut range = toml_edit::InlineTable::new();
    range.insert("start", i64::from(TEST_WORKLOAD_PORTS.start).into());
    range.insert("end", i64::from(TEST_WORKLOAD_PORTS.end).into());
    config["network"]["port_range"] = toml_edit::value(range);
    std::fs::write(path, config.to_string()).unwrap();
}

/// Leases taken by [`reserve_port_block`], held until this test process
/// exits (#2261). nextest runs every test in a process of its own, so that's
/// the test's lifetime: long enough for the Bun that binds the ports to
/// start, restart and stop. Dropping the lease as the helper returned let a
/// leasing fixture in another test take the same port before this test's
/// Bun bound it, and whichever bound second failed.
///
/// A `std` mutex, not tokio's: callers are synchronous, and nothing holds
/// it across an `.await`.
static HELD_FOR_THE_PROCESS: std::sync::Mutex<Vec<PortBlockReservation>> =
    std::sync::Mutex::new(Vec::new());

/// A block held by a crash fixture while its Bun is offline.
#[derive(Debug)]
pub struct PortBlockReservation {
    pub base: u16,
    _leases: Vec<reliaburger::file_lock::FileLock>,
}

impl PortBlockReservation {
    /// Claim an exact block if both protocols and the fixture leases are free.
    ///
    /// The check binds and closes every port, and on macOS a child this
    /// process spawns meanwhile can inherit one of those sockets and hold
    /// the port until it exits (#2597). A fixture that binds the block at
    /// once should treat `AddrInUse` as "lease another block", as
    /// `cluster_failover` does with `cluster::is_port_taken`.
    pub fn try_reserve(base: u16, count: u16) -> Option<Self> {
        let end = base.checked_add(count)?;
        if count == 0 || base < TEST_PORTS.start || end > TEST_PORTS.end {
            return None;
        }
        use reliaburger::file_lock::{FileLock, FileLockError};
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let directory =
            std::env::temp_dir().join(format!("reliaburger-test-ports-{}", nix::unistd::geteuid()));
        match std::fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => panic!("cannot create port lease directory: {error}"),
        }
        let mut leases = Vec::with_capacity(usize::from(count));
        for port in base..end {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(directory.join(port.to_string()))
                .unwrap();
            match FileLock::try_lock(file) {
                Ok(lease) => leases.push(lease),
                Err(FileLockError::Busy) => return None,
                Err(error) => panic!("cannot take port lease: {error}"),
            }
        }
        let held: Option<Vec<_>> = (base..end)
            .map(|port| {
                let tcp = TcpListener::bind(("127.0.0.1", port)).ok()?;
                let udp = std::net::UdpSocket::bind(("127.0.0.1", port)).ok()?;
                Some((tcp, udp))
            })
            .collect();
        let _held = held?;
        Some(Self {
            base,
            _leases: leases,
        })
    }
}

/// Reserve a block until its returned guard is dropped, including downtime.
pub fn reserve_port_block_lease(count: u16) -> PortBlockReservation {
    use rand::RngExt;
    assert!(count > 0 && count < TEST_PORTS.end - TEST_PORTS.start);
    let mut random = rand::rng();
    for _ in 0..1_000 {
        let base = random.random_range(TEST_PORTS.start..TEST_PORTS.end - count);
        if let Some(reservation) = PortBlockReservation::try_reserve(base, count) {
            return reservation;
        }
    }
    panic!("no free block of {count} test ports in {TEST_PORTS:?}");
}

/// Find currently TCP/UDP-free ports, respecting other fixtures' leases, and
/// keep their lease until this test process exits.
pub fn reserve_port_block(count: u16) -> u16 {
    let reservation = reserve_port_block_lease(count);
    let base = reservation.base;
    HELD_FOR_THE_PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(reservation);
    base
}

/// A free loopback address for a Bun listener, leased until this test
/// process exits.
pub fn reserve_address() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], reserve_port_block(1)))
}

/// Three free loopback ports for gossip, Raft and reporting, leased until
/// this test process exits.
pub fn reserve_ports() -> [u16; 3] {
    let base = reserve_port_block(3);
    [base, base + 1, base + 2]
}

/// How a freshly spawned bun came up.
pub enum BunStart {
    /// The API answered on its address; every earlier bind succeeded.
    Ready(SocketAddr),
    /// Bun exited with "Address already in use": between reserving a port
    /// and bun binding it, another process on the runner grabbed it.
    PortRace,
}

/// Wait until `bun` accepts TCP on its API address, distinguishing the
/// reserved-port race from a genuine startup failure (which still panics).
pub fn wait_for_bind(bun: &mut BunProcess, address: SocketAddr) -> BunStart {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(status) = bun.child.try_wait().unwrap() {
            let log = bun_log_diagnostic(&bun.log_path);
            if log.contains("Address already in use") {
                return BunStart::PortRace;
            }
            panic!("bun exited before binding its listeners ({status}):\n{log}");
        }
        // A connection to a reserved address may reach the process that stole
        // it. Only this child's own announcement proves its binds succeeded.
        let bound_address = bun_log_diagnostic(&bun.log_path)
            .lines()
            .find_map(|line| line.strip_prefix("bun: API server listening on "))
            .and_then(|bound| bound.parse::<SocketAddr>().ok())
            .filter(|bound| bound.port() != 0 && (address.port() == 0 || *bound == address));
        if let Some(address) = bound_address
            && TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_ok()
        {
            return BunStart::Ready(address);
        }
        if Instant::now() >= deadline {
            let log = bun_log_diagnostic(&bun.log_path);
            panic!("bun never listened on {address}:\n{log}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Spawn a bun and wait for its API listener, re-reserving every port and
/// respawning when it loses the reserve-then-bind race.
///
/// `reserve_ports` keeps its lease but releases its probe listeners before
/// bun binds the ports, so a process that takes no lease (a tool outside the
/// test suites) can still take one in between; with harness retries
/// deliberately at zero, that host-level race must be healed here, scoped to
/// the exact "Address already in use" exit. `build` reserves fresh ports,
/// writes the config and returns `(config, api_address, log_path)`; on the
/// race it runs again, so nothing from the lost attempt is reused.
pub fn spawn_bun_with_port_retry<F>(clustered: bool, build: F) -> (BunProcess, SocketAddr)
where
    F: FnMut() -> (PathBuf, SocketAddr, PathBuf),
{
    spawn_bun_with_runtime_port_retry(clustered, "process", build)
}

/// [`spawn_bun_with_port_retry`] for a named runtime.
pub fn spawn_bun_with_runtime_port_retry<F>(
    clustered: bool,
    runtime: &str,
    mut build: F,
) -> (BunProcess, SocketAddr)
where
    F: FnMut() -> (PathBuf, SocketAddr, PathBuf),
{
    let _phase = fixture_phase("bun-listener-readiness");
    const ATTEMPTS: usize = 3;
    for attempt in 1..=ATTEMPTS {
        let (config, address, log_path) = build();
        let mut bun = BunProcess::spawn_runtime(&config, address, clustered, log_path, runtime);
        match wait_for_bind(&mut bun, address) {
            BunStart::Ready(address) => return (bun, address),
            BunStart::PortRace => {
                let log = bun_log_diagnostic(&bun.log_path);
                assert!(
                    attempt < ATTEMPTS,
                    "bun lost the reserved-port race {ATTEMPTS} times in a row:\n{log}"
                );
                eprintln!(
                    "bun lost the reserved-port race (attempt {attempt}); \
                     retrying with freshly reserved ports"
                );
            }
        }
    }
    unreachable!("the retry loop returns on success and panics on exhaustion");
}

/// Write a single-node config under `root` with freshly reserved ports.
pub fn write_portable_node_config(root: &Path) -> PathBuf {
    write_portable_node_config_with_ports(root, reserve_ports())
}

/// Write a single-node config under `root` using the given
/// gossip, Raft and reporting ports.
pub fn write_portable_node_config_with_ports(root: &Path, ports: [u16; 3]) -> PathBuf {
    let config = root.join("node.toml");
    let [gossip_port, raft_port, reporting_port] = ports;
    std::fs::write(
        &config,
        format!(
            r#"
[node]
name = "first-run-{gossip_port}"

[cluster]
gossip_port = {gossip_port}
raft_port = {raft_port}
reporting_port = {reporting_port}

[network]
advertise_address = "127.0.0.1"

[storage]
data = "{root}/data"
images = "{root}/images"
logs = "{root}/logs"
metrics = "{root}/metrics"
volumes = "{root}/volumes"

[images]
registry_bind = "127.0.0.1"
registry_port = 0

# Plaintext on purpose: a loopback fixture with no node identity, which
# callers also start with `--cluster`.
[security]
require_mtls = false
"#,
            root = root.display(),
        ),
    )
    .unwrap();
    config
}

/// Run the compiled `relish` with no endpoint, token, CA or context
/// inherited from the environment: an empty `RELIABURGER_HOME` keeps the
/// developer's cluster out of it (#2290).
pub fn run_relish(args: &[&str]) -> Output {
    let _phase = fixture_phase(safe_relish_phase(args));
    let home = tempfile::tempdir().unwrap();
    Command::new(env!("CARGO_BIN_EXE_relish"))
        .args(args)
        .env("RELIABURGER_HOME", home.path())
        .env_remove("RELIABURGER_ENDPOINT")
        .env_remove("RELIABURGER_TOKEN")
        .env_remove("RELIABURGER_CA_CERT")
        .output()
        .unwrap()
}

/// Run `relish init` into `cluster_dir`, writing the root CA backup beside
/// it (never inside it, as an operator keeps it off the node) under a
/// throwaway passphrase (#709).
pub fn run_relish_init(cluster_dir: &std::path::Path, cluster: &str, node: &str) -> Output {
    let parent = cluster_dir.parent().unwrap();
    let passphrase = parent.join("root-backup-passphrase");
    std::fs::write(&passphrase, "a throwaway test passphrase\n").unwrap();
    let backup = parent.join(format!("{cluster}-root-backup.age"));
    run_relish(&[
        "init",
        cluster_dir.to_str().unwrap(),
        "--cluster-name",
        cluster,
        "--node-id",
        node,
        "--root-backup",
        backup.to_str().unwrap(),
        "--passphrase-file",
        passphrase.to_str().unwrap(),
    ])
}

/// Panic with Relish's stdout and stderr unless it succeeded.
pub fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context} failed\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Retry a Relish command until it succeeds, failing if Bun exits first.
pub fn wait_for_relish(bun: &mut BunProcess, args: &[&str]) -> Output {
    first_launch_binaries();
    let _phase = fixture_phase("relish-endpoint-readiness");
    let deadline = Instant::now() + WAIT;
    loop {
        bun.assert_running();
        let output = run_relish(args);
        if output.status.success() {
            return output;
        }
        if Instant::now() >= deadline {
            let log = bun_log_diagnostic(&bun.log_path);
            panic!(
                "relish never reached bun\nstdout={}\nstderr={}\nbun log={log}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Retry a Relish command until it succeeds and its stdout contains
/// `expected`, failing if Bun exits first.
pub fn wait_for_relish_output(bun: &mut BunProcess, args: &[&str], expected: &str) -> Output {
    first_launch_binaries();
    let deadline = Instant::now() + WAIT;
    loop {
        bun.assert_running();
        let output = run_relish(args);
        if output.status.success() && String::from_utf8_lossy(&output.stdout).contains(expected) {
            return output;
        }
        if Instant::now() >= deadline {
            let log = bun_log_diagnostic(&bun.log_path);
            panic!(
                "relish output never contained {expected:?}\nstdout={}\nstderr={}\nbun log={log}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
