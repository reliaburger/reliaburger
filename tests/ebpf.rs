//! eBPF integration tests for Onion service discovery.
//!
//! These tests load real eBPF programs into the kernel, populate BPF
//! maps, and verify that connect() calls to VIPs are rewritten to
//! real backend addresses.
//!
//! Requirements: Linux 5.8+, root, cgroup v2, `--features ebpf`.
//! Gated behind `RELIABURGER_EBPF_TESTS=1`.
//!
//! Run via: `relish dev test ebpf`

#![cfg(target_os = "linux")]
#![cfg(feature = "ebpf")]

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

use reliaburger::onion::ebpf::loader::OnionEbpf;
use reliaburger::onion::ebpf::maps::BpfServiceMap;
use reliaburger::onion::kernel_owners;
use reliaburger::onion::service_id::ServiceId;
use reliaburger::onion::service_map::ServiceMap;
use reliaburger::onion::types::BackendInstance;
use reliaburger::onion::vip::VirtualIP;
use tokio_util::sync::CancellationToken;

#[path = "support/task_harness.rs"]
mod task_harness;
use task_harness::TestTasks;

fn ebpf_tests_enabled() -> bool {
    std::env::var("RELIABURGER_EBPF_TESTS").is_ok()
}

/// Load and attach the Onion programs, refusing to run without the eBPF gate.
///
/// This loads the object embedded in the library under test, as production
/// does. Searching the target directory instead could find another
/// worktree's object when several share one `CARGO_TARGET_DIR` (#878).
fn load_ebpf() -> OnionEbpf {
    assert!(
        ebpf_tests_enabled(),
        "set RELIABURGER_EBPF_TESTS=1 after provisioning eBPF prerequisites"
    );
    OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).expect("failed to load eBPF program")
}

/// Bind a TCP listener on `ip` whose port is not `avoid`.
///
/// Port 0 lets the kernel choose, and it chooses per address: a listener on
/// 127.0.0.6 (or `[::1]`) can be handed the very port another listener holds
/// on 127.0.0.5 (or 127.0.0.1), roughly once in every 14,000 binds. A policy
/// test whose "unlisted" destination differs only by port must rule that out,
/// or the allowed port's rule lets the connection through (#913).
fn listener_avoiding_port(ip: std::net::IpAddr, avoid: u16) -> (std::net::TcpListener, u16) {
    let bind = || {
        let listener = std::net::TcpListener::bind(SocketAddr::new(ip, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    };
    let first = bind();
    if first.1 != avoid {
        return first;
    }
    // `first` still holds `avoid` on this address, so the kernel can't hand
    // it out again.
    bind()
}

const CGROUP_PATH: &str = "/sys/fs/cgroup";

/// The object this build's `build.rs` wrote, read from this build's own
/// `OUT_DIR`. Cargo gives the library and its integration tests the same
/// build-script output directory, so no other tree's object can answer.
const THIS_BUILDS_OBJECT: &str = concat!(env!("OUT_DIR"), "/onion_connect.bpf.o");

/// Map names this tree's `ebpf/onion_connect.bpf.c` declares, read from
/// `} name SEC(".maps");` lines.
fn maps_declared_by_this_trees_source() -> Vec<String> {
    let source_path = concat!(env!("CARGO_MANIFEST_DIR"), "/ebpf/onion_connect.bpf.c");
    let source = std::fs::read_to_string(source_path).unwrap();
    source
        .lines()
        .filter_map(|line| line.trim().strip_suffix("SEC(\".maps\");"))
        .filter_map(|line| line.trim().strip_prefix('}'))
        .map(|name| name.trim().to_string())
        .collect()
}

/// Does the ELF object name this symbol? Symbol names sit NUL-terminated
/// in the object's string tables.
fn object_names_symbol(object: &[u8], name: &str) -> bool {
    let needle = format!("\0{name}\0");
    object
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

// ---------------------------------------------------------------------------
// Tier 0: Which object the tests load (no kernel needed)
// ---------------------------------------------------------------------------

#[test]
fn tests_load_the_object_this_build_compiled() {
    let loaded = OnionEbpf::embedded_object();
    let compiled = std::fs::read(THIS_BUILDS_OBJECT).unwrap();
    assert!(
        loaded == compiled.as_slice(),
        "the object the tests load differs from {THIS_BUILDS_OBJECT}"
    );

    let declared = maps_declared_by_this_trees_source();
    assert!(
        declared.len() >= reliaburger::onion::ebpf::loader::REQUIRED_MAPS.len(),
        "found only {declared:?} in ebpf/onion_connect.bpf.c"
    );
    for name in declared
        .iter()
        .map(String::as_str)
        .chain(reliaburger::onion::ebpf::loader::REQUIRED_PROGRAMS)
    {
        assert!(
            object_names_symbol(loaded, name),
            "the loaded object has no {name}, so it was not built from this tree"
        );
    }
}

// ---------------------------------------------------------------------------
// Tier 0: what the compiler produced
// ---------------------------------------------------------------------------

#[test]
#[ignore = "reads the build's eBPF objects; run with make test-linux"]
fn onion_objects_use_only_the_original_bpf_instruction_set() {
    use object::{Object, ObjectSection, SectionKind};
    // Instruction classes: the low three bits of each 8-byte instruction's
    // opcode. 32-bit ALU and 32-bit jumps came with BPF v3, which newer
    // clang emits by default. Kernel 7.0's verifier refused clang 21's v3
    // build of Onion's backend selection: after a 32-bit modulo it no
    // longer knew the index was in bounds.
    const BPF_ALU: u8 = 0x04;
    const BPF_JMP32: u8 = 0x06;
    // This build's own objects, embedded and aligned (ELF parsing needs
    // it) like the library's: never a search of a shared target directory,
    // which can find another worktree's (#878), and still there when the
    // test archive runs on another machine.
    for (name, bytes) in [
        (
            "onion_connect.bpf.o",
            aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/onion_connect.bpf.o")),
        ),
        (
            "onion_connect_owned.bpf.o",
            aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/onion_connect_owned.bpf.o")),
        ),
    ] {
        let file = object::File::parse(bytes).unwrap();
        for section in file.sections().filter(|s| s.kind() == SectionKind::Text) {
            let data = section.data().unwrap();
            for (index, instruction) in data.as_chunks::<8>().0.iter().enumerate() {
                let class = instruction[0] & 0x07;
                assert!(
                    class != BPF_ALU && class != BPF_JMP32,
                    "{name} {}: instruction {index} has 32-bit class {class:#x}",
                    section.name().unwrap_or("?"),
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tier 1: Load and map verification
// ---------------------------------------------------------------------------

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn embedded_program_loads_without_an_object_directory() {
    assert!(ebpf_tests_enabled(), "set RELIABURGER_EBPF_TESTS=1");
    let loader = OnionEbpf::load_embedded(std::path::Path::new(CGROUP_PATH)).unwrap();
    assert!(loader.is_attached());
    for name in reliaburger::onion::ebpf::loader::REQUIRED_MAPS {
        assert!(loader.bpf.map(name).is_some(), "missing map {name}");
    }
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn ebpf_load_and_attach() {
    let mut ebpf = load_ebpf();

    assert!(ebpf.is_attached());
    assert!(ebpf.connect6_attached());
    assert!(ebpf.sendmsg4_attached());
    assert!(ebpf.sendmsg6_attached());
    ebpf.detach().unwrap();

    // The `[ebpf] program_dir` override loads from a directory. Give it a
    // private copy of this build's object, never a search of the target tree.
    let program_dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        THIS_BUILDS_OBJECT,
        program_dir.path().join("onion_connect.bpf.o"),
    )
    .unwrap();
    let mut overridden = OnionEbpf::load(program_dir.path(), CGROUP_PATH.as_ref()).unwrap();
    assert!(overridden.is_attached());
    overridden.detach().unwrap();
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn ebpf_backend_map_write_and_read() {
    let mut ebpf = load_ebpf();

    let mut bpf_map = BpfServiceMap::new();

    // Create a service entry
    let mut svc_map = ServiceMap::new();
    svc_map
        .register_app("redis", "default", 6379, None)
        .unwrap();
    svc_map
        .add_backend(
            &ServiceId::new("default", "redis"),
            BackendInstance {
                instance_id: "redis-0".to_string(),
                node_ip: Ipv4Addr::new(10, 0, 2, 2),
                host_port: 30891,
                healthy: true,
                local: false,
            },
        )
        .unwrap();

    // Sync to BPF maps
    bpf_map
        .sync_from_service_map(&svc_map, &mut ebpf)
        .expect("sync to backend_map");

    // Read back
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", "redis"));
    let value = bpf_map
        .read_backends(&mut ebpf, vip, 6379)
        .expect("backend_map read failed")
        .expect("entry not found in backend_map");

    assert_eq!(value.count, 1);
    assert_eq!(value.backends[0].healthy, 1);
    assert_eq!(
        value.backends[0].host_ip,
        u32::from(Ipv4Addr::new(10, 0, 2, 2)).to_be()
    );
    assert_eq!(value.backends[0].host_port, 30891u16.to_be());

    ebpf.detach().unwrap();
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn ebpf_backend_map_remove() {
    let mut ebpf = load_ebpf();

    let mut bpf_map = BpfServiceMap::new();

    let mut svc_map = ServiceMap::new();
    svc_map
        .register_app("redis", "default", 6379, None)
        .unwrap();

    bpf_map
        .sync_from_service_map(&svc_map, &mut ebpf)
        .expect("sync to backend_map");

    let vip = VirtualIP::from_service_id(&ServiceId::new("default", "redis"));
    assert!(
        bpf_map
            .read_backends(&mut ebpf, vip, 6379)
            .unwrap()
            .is_some()
    );

    // Remove
    bpf_map
        .remove_backends_bpf(&mut ebpf, vip, 6379)
        .expect("remove backend entry");
    assert!(
        bpf_map
            .read_backends(&mut ebpf, vip, 6379)
            .unwrap()
            .is_none()
    );

    ebpf.detach().unwrap();
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn ebpf_service_map_sync_multiple() {
    let mut ebpf = load_ebpf();

    let mut bpf_map = BpfServiceMap::new();
    let mut svc_map = ServiceMap::new();

    svc_map
        .register_app("redis", "default", 6379, None)
        .unwrap();
    svc_map.register_app("web", "default", 8080, None).unwrap();
    svc_map.register_app("api", "prod", 3000, None).unwrap();

    bpf_map
        .sync_from_service_map(&svc_map, &mut ebpf)
        .expect("sync to backend_map");

    // All three should be in the map
    assert!(
        bpf_map
            .read_backends(
                &mut ebpf,
                VirtualIP::from_service_id(&ServiceId::new("default", "redis")),
                6379
            )
            .unwrap()
            .is_some()
    );
    assert!(
        bpf_map
            .read_backends(
                &mut ebpf,
                VirtualIP::from_service_id(&ServiceId::new("default", "web")),
                8080
            )
            .unwrap()
            .is_some()
    );
    assert!(
        bpf_map
            .read_backends(
                &mut ebpf,
                VirtualIP::from_service_id(&ServiceId::new("prod", "api")),
                3000
            )
            .unwrap()
            .is_some()
    );

    ebpf.detach().unwrap();
}

// ---------------------------------------------------------------------------
// Tier 2: Connect rewrite verification
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn ebpf_connect_to_vip_rewrites_destination() {
    let mut ebpf = load_ebpf();

    // Start a TCP listener on an ephemeral port
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let backend_port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(false).unwrap();

    // Populate backend_map: VIP → our listener
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", "test-service"));
    let service_port: u16 = 9999;

    let mut svc_map = ServiceMap::new();
    svc_map
        .register_app("test-service", "default", service_port, None)
        .unwrap();
    svc_map
        .add_backend(
            &ServiceId::new("default", "test-service"),
            BackendInstance {
                instance_id: "test-0".to_string(),
                node_ip: Ipv4Addr::LOCALHOST,
                host_port: backend_port,
                healthy: true,
                local: false,
            },
        )
        .unwrap();

    let mut bpf_map = BpfServiceMap::new();
    bpf_map
        .sync_from_service_map(&svc_map, &mut ebpf)
        .expect("sync to backend_map");

    // Connect to the VIP — the eBPF program should rewrite to our listener
    let vip_addr = SocketAddr::new(vip.0.into(), service_port);
    let connect_result = TcpStream::connect_timeout(&vip_addr, Duration::from_secs(2));

    match connect_result {
        Ok(_stream) => {
            // The connect succeeded, which means the kernel rewrote
            // the destination from the VIP to 127.0.0.1:{backend_port}
            // and the TCP handshake completed with our listener.
            eprintln!("connect rewrite verified: VIP {vip} → 127.0.0.1:{backend_port}");
        }
        Err(e) => {
            panic!(
                "connect to VIP {vip_addr} failed: {e}. The eBPF program may not have rewritten the address."
            );
        }
    }

    ebpf.detach().unwrap();
}

/// The address a dual-stack (`AF_INET6`) socket uses to reach an IPv4
/// destination: `::ffff:a.b.c.d`. The kernel runs `cgroup/connect6`, not
/// `connect4`, for it (#2460).
fn v4_mapped(address: SocketAddr) -> SocketAddr {
    match address {
        SocketAddr::V4(v4) => SocketAddr::V6(std::net::SocketAddrV6::new(
            v4.ip().to_ipv6_mapped(),
            v4.port(),
            0,
            0,
        )),
        SocketAddr::V6(_) => address,
    }
}

/// #2460: a JVM or .NET app opens `AF_INET6` sockets by default and connects
/// to `::ffff:<VIP>`. connect6 must rewrite that to a backend just as
/// connect4 rewrites the plain VIP.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_v4_mapped_connect_to_a_vip_reaches_a_backend() {
    let mut ebpf = load_ebpf();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let backend_port = listener.local_addr().unwrap().port();
    let service = ServiceId::new("default", "test-service-mapped");
    let empty = ServiceId::new("default", "test-service-mapped-empty");
    let vip = VirtualIP::from_service_id(&service);
    let service_port: u16 = 9999;
    let mut services = ServiceMap::new();
    services
        .register_app("test-service-mapped", "default", service_port, None)
        .unwrap();
    services
        .register_app("test-service-mapped-empty", "default", 7777, None)
        .unwrap();
    services
        .add_backend(
            &service,
            BackendInstance {
                instance_id: "mapped-0".to_string(),
                node_ip: Ipv4Addr::LOCALHOST,
                host_port: backend_port,
                healthy: true,
                local: false,
            },
        )
        .unwrap();
    let mut maps = BpfServiceMap::new();
    maps.sync_from_service_map(&services, &mut ebpf).unwrap();

    let mapped = v4_mapped(SocketAddr::new(vip.0.into(), service_port));
    let result = TcpStream::connect_timeout(&mapped, Duration::from_secs(2));
    let empty_address = v4_mapped(SocketAddr::new(
        VirtualIP::from_service_id(&empty).0.into(),
        7777,
    ));
    let no_backend = TcpStream::connect_timeout(&empty_address, Duration::from_secs(2));
    ebpf.detach().unwrap();

    let stream =
        result.unwrap_or_else(|e| panic!("v4-mapped connect to VIP {vip} was not rewritten: {e}"));
    assert_eq!(
        stream.peer_addr().unwrap().port(),
        backend_port,
        "the connection reached the backend"
    );
    assert_eq!(
        no_backend.unwrap_err().kind(),
        std::io::ErrorKind::ConnectionRefused,
        "a VIP with no backend is refused over IPv6 as over IPv4 (#2570)"
    );
}

/// #2460: the view-lease fence (and, through the same helper, a Smoker
/// partition or drop fault) applies to a v4-mapped connect too, so a
/// dual-stack socket can't reach a remote backend the leader may have
/// reused.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_lapsed_view_lease_refuses_a_v4_mapped_remote_vip() {
    use reliaburger::onion::lease::{ViewLease, boot_clock_ns};
    use reliaburger::onion::types::ViewLeaseValue;

    let mut ebpf = load_ebpf();
    let remote = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let service = ServiceId::new("default", "lease-mapped-remote");
    let mut services = ServiceMap::new();
    services
        .register_app("lease-mapped-remote", "default", 9996, None)
        .unwrap();
    services
        .add_backend(
            &service,
            BackendInstance {
                instance_id: "mapped-remote".to_string(),
                node_ip: Ipv4Addr::LOCALHOST,
                host_port: remote.local_addr().unwrap().port(),
                healthy: true,
                local: false,
            },
        )
        .unwrap();
    let mut maps = BpfServiceMap::new();
    maps.sync_from_service_map(&services, &mut ebpf).unwrap();
    let address = v4_mapped(SocketAddr::new(
        VirtualIP::from_service_id(&service).0.into(),
        9996,
    ));
    let connect = || TcpStream::connect_timeout(&address, Duration::from_secs(2));

    let lease = ViewLease::default();
    lease.enforce();
    lease.renew(boot_clock_ns());
    maps.write_view_lease(&mut ebpf, ViewLeaseValue::from_lease(&lease))
        .unwrap();
    let current = connect();
    lease.expire();
    maps.write_view_lease(&mut ebpf, ViewLeaseValue::from_lease(&lease))
        .unwrap();
    let lapsed = connect();
    ebpf.detach().unwrap();

    assert!(current.is_ok(), "a current lease routes: {current:?}");
    assert_eq!(
        lapsed.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied,
        "a lapsed lease refuses a remote backend over IPv6 as over IPv4"
    );
}

/// Z6.7: once a cluster node's view lease lapses, the leader may discharge it
/// and let other nodes reuse the remote addresses its maps still name. Only
/// this node can reuse the address of a backend running here, so from then
/// on the kernel keeps routing to local backends and refuses the rest, with
/// or without Bun running.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_lapsed_view_lease_routes_only_to_local_backends() {
    use reliaburger::onion::lease::{ViewLease, boot_clock_ns};
    use reliaburger::onion::types::ViewLeaseValue;

    let mut ebpf = load_ebpf();
    // Both listeners are on loopback; only the flag says which is remote.
    let local = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let remote = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    local.set_nonblocking(true).unwrap();
    remote.set_nonblocking(true).unwrap();
    let backend = |instance_id: &str, listener: &std::net::TcpListener, local| BackendInstance {
        instance_id: instance_id.to_string(),
        node_ip: Ipv4Addr::LOCALHOST,
        host_port: listener.local_addr().unwrap().port(),
        healthy: true,
        local,
    };
    let mixed = ServiceId::new("default", "lease-mixed");
    let far = ServiceId::new("default", "lease-remote");
    let mut services = ServiceMap::new();
    services
        .register_app("lease-mixed", "default", 9998, None)
        .unwrap();
    services
        .register_app("lease-remote", "default", 9997, None)
        .unwrap();
    services
        .add_backend(&mixed, backend("mixed-local", &local, true))
        .unwrap();
    services
        .add_backend(&mixed, backend("mixed-remote", &remote, false))
        .unwrap();
    services
        .add_backend(&far, backend("far-remote", &remote, false))
        .unwrap();
    let mut maps = BpfServiceMap::new();
    maps.sync_from_service_map(&services, &mut ebpf).unwrap();
    let address =
        |id: &ServiceId, port| SocketAddr::new(VirtualIP::from_service_id(id).0.into(), port);
    let (mixed_address, far_address) = (address(&mixed, 9998), address(&far, 9997));
    let connect =
        |address: &SocketAddr| TcpStream::connect_timeout(address, Duration::from_secs(2));
    // Accept (and drop) everything a listener has queued, counting it.
    let accepted =
        |listener: &std::net::TcpListener| std::iter::from_fn(|| listener.accept().ok()).count();

    assert!(
        connect(&far_address).is_ok(),
        "a node without a lease is standalone"
    );
    let lease = ViewLease::default();
    lease.enforce();
    lease.renew(boot_clock_ns());
    maps.write_view_lease(&mut ebpf, ViewLeaseValue::from_lease(&lease))
        .unwrap();
    assert!(
        connect(&far_address).is_ok(),
        "a current lease routes to other nodes"
    );

    lease.expire();
    maps.write_view_lease(&mut ebpf, ViewLeaseValue::from_lease(&lease))
        .unwrap();
    let refused = connect(&far_address).unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let _ = (accepted(&local), accepted(&remote));
    let held: Vec<_> = (0..4)
        .map(|_| connect(&mixed_address).expect("a lapsed lease still routes locally"))
        .collect();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(accepted(&local), held.len(), "every connection stays here");
    assert_eq!(accepted(&remote), 0, "no connection leaves this node");
    assert!(
        connect(&remote.local_addr().unwrap()).is_ok(),
        "addresses outside the VIP range are not the lease's business"
    );

    lease.renew(boot_clock_ns());
    maps.write_view_lease(&mut ebpf, ViewLeaseValue::from_lease(&lease))
        .unwrap();
    assert!(
        connect(&far_address).is_ok(),
        "a renewed lease routes to other nodes again"
    );
    ebpf.detach().unwrap();
}

/// #2454: every write of a service's `backend_map` entry used to reset
/// `rr_index` to 0, so a service whose entry was rewritten between its
/// connections sent every one of them to its first backend.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_rewritten_backend_entry_keeps_its_round_robin_position() {
    let mut ebpf = load_ebpf();
    let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let second = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    first.set_nonblocking(true).unwrap();
    second.set_nonblocking(true).unwrap();
    let backend = |instance_id: &str, listener: &std::net::TcpListener| BackendInstance {
        instance_id: instance_id.to_string(),
        node_ip: Ipv4Addr::LOCALHOST,
        host_port: listener.local_addr().unwrap().port(),
        healthy: true,
        local: true,
    };
    let id = ServiceId::new("default", "rr-keep");
    let mut services = ServiceMap::new();
    services
        .register_app("rr-keep", "default", 9996, None)
        .unwrap();
    services.add_backend(&id, backend("rr-0", &first)).unwrap();
    services.add_backend(&id, backend("rr-1", &second)).unwrap();
    let mut maps = BpfServiceMap::new();
    maps.sync_from_service_map(&services, &mut ebpf).unwrap();
    let vip = VirtualIP::from_service_id(&id);
    let address = SocketAddr::new(vip.0.into(), 9996);
    let entry = services.resolve(&id).unwrap().clone();

    let mut held = Vec::new();
    for round in 0..4 {
        held.push(
            TcpStream::connect_timeout(&address, Duration::from_secs(2))
                .expect("connect to the VIP"),
        );
        // Rewrite the entry both ways Bun does: a full sync and a
        // single-service update.
        if round % 2 == 0 {
            maps.sync_from_service_map(&services, &mut ebpf).unwrap();
        } else {
            maps.update_backends_bpf(&mut ebpf, vip, 9996, &entry)
                .unwrap();
        }
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let accepted =
        |listener: &std::net::TcpListener| std::iter::from_fn(|| listener.accept().ok()).count();
    let (on_first, on_second) = (accepted(&first), accepted(&second));
    assert_eq!(on_first + on_second, held.len());
    assert!(
        on_first > 0 && on_second > 0,
        "every rewrite restarted at one backend: {on_first} and {on_second}"
    );
    ebpf.detach().unwrap();
}

/// A service with no backend yet answers a connect as a port with nothing
/// listening does: `ECONNREFUSED`. A client retries that; the `EPERM` the
/// hook used to return reads as a policy refusal, and for a few seconds
/// after `relish apply --wait` every client of a new service logged
/// "Operation not permitted" (#2570).
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn ebpf_connect_to_vip_no_backends_refused() {
    let mut ebpf = load_ebpf();

    // Register a service with no backends
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", "empty-service"));
    let mut svc_map = ServiceMap::new();
    svc_map
        .register_app("empty-service", "default", 7777, None)
        .unwrap();

    let mut bpf_map = BpfServiceMap::new();
    bpf_map
        .sync_from_service_map(&svc_map, &mut ebpf)
        .expect("sync to backend_map");

    let vip_addr = SocketAddr::new(vip.0.into(), 7777);
    let result = TcpStream::connect_timeout(&vip_addr, Duration::from_secs(2));
    // A VIP no service holds is refused the same way.
    let unknown = VirtualIP::from_service_id(&ServiceId::new("default", "no-such-service"));
    let unknown_result = TcpStream::connect_timeout(
        &SocketAddr::new(unknown.0.into(), 7777),
        Duration::from_secs(2),
    );
    ebpf.detach().unwrap();

    let err = result.expect_err("connect to VIP with no backends should fail");
    assert_eq!(
        err.kind(),
        std::io::ErrorKind::ConnectionRefused,
        "a VIP with no backend is refused, not denied: {err}"
    );
    let err = unknown_result.expect_err("connect to an unused VIP should fail");
    assert_eq!(
        err.kind(),
        std::io::ErrorKind::ConnectionRefused,
        "an unused VIP is refused, not denied: {err}"
    );
}

/// #2570: a service whose backends are all unhealthy, as a new one's are
/// until their health checks pass, has nothing to route to either, so it
/// refuses the connect with `ECONNREFUSED` too.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_vip_whose_backends_are_all_unhealthy_refuses_the_connection() {
    let mut ebpf = load_ebpf();
    // A live listener, so a connect that reached it would succeed.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let service = ServiceId::new("default", "unhealthy-service");
    let mut services = ServiceMap::new();
    services
        .register_app("unhealthy-service", "default", 7778, None)
        .unwrap();
    services
        .add_backend(
            &service,
            BackendInstance {
                instance_id: "unhealthy-0".to_string(),
                node_ip: Ipv4Addr::LOCALHOST,
                host_port: listener.local_addr().unwrap().port(),
                healthy: false,
                local: true,
            },
        )
        .unwrap();
    BpfServiceMap::new()
        .sync_from_service_map(&services, &mut ebpf)
        .unwrap();
    let address = SocketAddr::new(VirtualIP::from_service_id(&service).0.into(), 7778);
    let plain = TcpStream::connect_timeout(&address, Duration::from_secs(2));
    let mapped = TcpStream::connect_timeout(&v4_mapped(address), Duration::from_secs(2));
    ebpf.detach().unwrap();

    for (family, result) in [("IPv4", plain), ("v4-mapped", mapped)] {
        let err = result.expect_err("no healthy backend, so no connection");
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::ConnectionRefused,
            "{family}: a VIP with only unhealthy backends is refused, not denied: {err}"
        );
    }
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn ebpf_connect_non_vip_passes_through() {
    let mut ebpf = load_ebpf();

    // Start a listener on localhost (not a VIP)
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    // Connect directly — should NOT be rewritten
    let addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port);
    let result = TcpStream::connect_timeout(&addr, Duration::from_secs(2));
    assert!(
        result.is_ok(),
        "non-VIP connect should pass through: {:?}",
        result.err()
    );

    ebpf.detach().unwrap();
}

// ---------------------------------------------------------------------------
// Tier 2a: Agent-driven backend_map sync (L8 completeness)
// ---------------------------------------------------------------------------

/// A real `BunAgent` with a loaded eBPF handle must mirror a deployed
/// app's backends into the kernel `backend_map` — the production path,
/// not a manual `BpfServiceMap` write. Deploy through the agent command
/// channel and read the map back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn agent_deploy_populates_backend_map() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::config::Config;
    use reliaburger::grill::port::PortAllocator;
    use reliaburger::grill::process::ProcessGrill;
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};
    use tokio_util::sync::CancellationToken;

    // Keep our own clone of the handle to read the map after the deploy.
    let ebpf = Arc::new(Mutex::new(load_ebpf()));

    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let volumes = TestVolumes::new();
    let mut agent = test_agent(
        ProcessGrill::new(),
        PortAllocator::new(41100, 41400),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    let name = root_app_name("web", volumes.path());
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let agent_task = tokio::spawn(async move { agent.run().await });
    let _tasks = TestTasks::new(shutdown.clone(), vec![agent_task]);

    let config = Config::parse(&format!(
        r#"
        [app.{name}]
        script = "exec sleep 600"
        port = 8080
    "#
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy {
            config,
            events: ev_tx,
        })
        .await
        .unwrap();
    while ev_rx.recv().await.is_some() {}

    // Let the instance reach Running and register its backend.
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", name.as_str()));
    let bpf = BpfServiceMap::new();
    // A hang guard, not a budget: deploy, health and publish take about a
    // second, but a busy host can stretch them many times over (#2955).
    let populated = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut ok = false;
        while tokio::time::Instant::now() < deadline {
            let has_backend = {
                let mut e = ebpf.lock().await;
                bpf.read_backends(&mut e, vip, 8080)
                    .unwrap()
                    .is_some_and(|v| v.count >= 1)
            };
            if has_backend {
                ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        ok
    };
    assert!(
        populated,
        "agent never mirrored the deployed app's backend into backend_map"
    );

    shutdown.cancel();
}

/// #2601: a connection to a host app's VIP lands on the app. A host app
/// (`exec` or `script`) runs on the node and listens on its own `port`, with
/// no port mapping in front of it, so the connect hook must rewrite the VIP
/// to that port, not to one from Bun's allocator (41900-42000 here).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_host_apps_vip_reaches_the_port_it_listens_on() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::config::Config;
    use reliaburger::grill::port::PortAllocator;
    use reliaburger::grill::process::ProcessGrill;
    use std::io::{Read, Write};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let volumes = TestVolumes::new();
    let mut agent = test_agent(
        ProcessGrill::new(),
        PortAllocator::new(41900, 42000),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    let name = root_app_name("host-vip", volumes.path());
    let _cgroups = AppCgroups::new("default", &name);
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let agent_task = tokio::spawn(async move { agent.run().await });
    let _tasks = TestTasks::new(shutdown.clone(), vec![agent_task]);

    // Leased, not from `bind(0)`: the app binds this port later, and a
    // released port can be another process's by then (#3030).
    let port = reliaburger::testkit::ports::reserve_port_block(1).unwrap();
    // `timeout` ends the app on its own: Bun's shutdown leaves host
    // workloads running for the next Bun to adopt.
    let config = Config::parse(&format!(
        r#"
        [app.{name}]
        script = "exec timeout 60 {testapp} --mode healthy --port {port}"
        port = {port}
        env = {{ GREETING = "served-by-the-host-app" }}
    "#,
        testapp = env!("CARGO_BIN_EXE_testapp"),
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy {
            config,
            events: ev_tx,
        })
        .await
        .unwrap();
    while ev_rx.recv().await.is_some() {}

    let vip = VirtualIP::from_service_id(&ServiceId::new("default", name.as_str()));
    let vip_addr = SocketAddr::new(vip.0.into(), port);
    let ask = move || -> std::io::Result<String> {
        let mut stream = TcpStream::connect_timeout(&vip_addr, Duration::from_secs(1))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.write_all(b"GET /env/GREETING HTTP/1.0\r\nHost: x\r\n\r\n")?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply)?;
        Ok(reply)
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let last = match tokio::task::spawn_blocking(ask).await.unwrap() {
            Ok(reply) if reply.ends_with("served-by-the-host-app") => break,
            Ok(reply) => reply,
            Err(error) => error.to_string(),
        };
        assert!(
            tokio::time::Instant::now() < deadline,
            "the VIP never reached the host app on port {port}; last: {last}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    shutdown.cancel();
}

/// A network namespace joined to the host by a veth pair, the way a
/// container's is: the host side at `10.254.N.1/30`, the namespace side at
/// `.2`, with its default route through the host. Deleted on drop.
struct VethNamespace {
    name: String,
}

impl VethNamespace {
    fn new() -> Self {
        let tag = std::process::id() % 10_000;
        let name = format!("rbvip{tag}");
        let (host_veth, peer) = (format!("rbh{tag}"), format!("rbn{tag}"));
        let subnet = (std::process::id() % 250) as u8;
        let host_address = Ipv4Addr::new(10, 254, subnet, 1);
        let inside = Ipv4Addr::new(10, 254, subnet, 2);
        // A namespace a killed run left behind; usually there's none.
        let _ = std::process::Command::new("ip")
            .args(["netns", "del", &name])
            .stderr(std::process::Stdio::null())
            .status();
        let host_cidr = format!("{host_address}/30");
        let inside_cidr = format!("{inside}/30");
        let gateway = host_address.to_string();
        let steps: [&[&str]; 9] = [
            &["netns", "add", &name],
            &[
                "link", "add", &host_veth, "type", "veth", "peer", "name", &peer,
            ],
            &["link", "set", &peer, "netns", &name],
            &["addr", "add", &host_cidr, "dev", &host_veth],
            &["link", "set", &host_veth, "up"],
            &["-n", &name, "addr", "add", &inside_cidr, "dev", &peer],
            &["-n", &name, "link", "set", &peer, "up"],
            &["-n", &name, "link", "set", "lo", "up"],
            &["-n", &name, "route", "add", "default", "via", &gateway],
        ];
        for args in steps {
            let status = std::process::Command::new("ip")
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "ip {args:?} failed");
        }
        Self { name }
    }
}

impl Drop for VethNamespace {
    fn drop(&mut self) {
        // Deleting the namespace deletes the peer, and the pair with it.
        let _ = std::process::Command::new("ip")
            .args(["netns", "del", &self.name])
            .status();
    }
}

/// A container dialling a same-node host app's VIP should reach the app.
/// It doesn't yet. The connect hook prefers a local backend, and a host
/// app's is 127.0.0.1, which from a container's own network namespace is
/// the container's own loopback: the connection is refused, or talks to the
/// container itself. This dials from a cgroup in a namespace of its own, as
/// a container does; the test above dials from the host's namespace. No
/// single published address serves both, so the fix is per-caller
/// translation in the hook (#2617).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "#2617: a same-node container can't reach a host app through its VIP yet"]
async fn a_container_reaches_a_same_node_host_app_through_its_vip() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::config::Config;
    use reliaburger::grill::port::PortAllocator;
    use reliaburger::grill::process::ProcessGrill;
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let namespace = VethNamespace::new();
    let probe = ProbeCgroup::new("container-to-host-app");
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let volumes = TestVolumes::new();
    let mut agent = test_agent(
        ProcessGrill::new(),
        PortAllocator::new(41900, 42000),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    let name = root_app_name("ns-vip", volumes.path());
    let _cgroups = AppCgroups::new("default", &name);
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let agent_task = tokio::spawn(async move { agent.run().await });
    let _tasks = TestTasks::new(shutdown.clone(), vec![agent_task]);

    // Leased, not from `bind(0)`: the app binds this port later, and a
    // released port can be another process's by then (#3030).
    let port = reliaburger::testkit::ports::reserve_port_block(1).unwrap();
    let config = Config::parse(&format!(
        r#"
        [app.{name}]
        script = "exec timeout 60 {testapp} --mode healthy --port {port}"
        port = {port}
        env = {{ GREETING = "served-by-the-host-app" }}
    "#,
        testapp = env!("CARGO_BIN_EXE_testapp"),
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy {
            config,
            events: ev_tx,
        })
        .await
        .unwrap();
    while ev_rx.recv().await.is_some() {}

    let vip = VirtualIP::from_service_id(&ServiceId::new("default", name.as_str()));
    // Join the probe cgroup first: `ip netns exec` mounts a fresh /sys.
    let dial = format!(
        "echo $$ > {cgroup}/cgroup.procs && exec ip netns exec {netns} bash -c \
         'exec 3<>/dev/tcp/{vip}/{port}; printf \"GET /env/GREETING HTTP/1.0\\r\\n\\r\\n\" >&3; \
         timeout 2 cat <&3'",
        cgroup = probe.path.display(),
        netns = namespace.name,
        vip = vip.0,
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&dial)
            .output()
            .unwrap();
        let reply = String::from_utf8_lossy(&output.stdout);
        if reply.ends_with("served-by-the-host-app") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "a container never reached the host app through its VIP on port {port}: \
             {reply:?} {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    shutdown.cancel();
}

/// A `Drop` fault injected through the agent must land in the kernel
/// `fault_connect_map` and refuse connections to the service VIP with
/// EPERM — the eBPF fault path, driven end to end (P2). Before the fault
/// the VIP has a backend, so a connect is *rewritten* (and refused by the
/// absent listener with ECONNREFUSED, not EPERM); after the fault it is
/// dropped (EPERM) regardless of backends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn agent_drop_fault_refuses_vip_with_eperm() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::config::Config;
    use reliaburger::grill::port::PortAllocator;
    use reliaburger::grill::process::ProcessGrill;
    use reliaburger::smoker::types::{FaultRequest, FaultType};
    use std::io::ErrorKind;
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc, oneshot};
    use tokio_util::sync::CancellationToken;

    let ebpf = Arc::new(Mutex::new(load_ebpf()));

    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let volumes = TestVolumes::new();
    let mut agent = test_agent(
        ProcessGrill::new(),
        PortAllocator::new(41500, 41800),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    let name = root_app_name("faulty", volumes.path());
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let agent_task = tokio::spawn(async move { agent.run().await });
    let _tasks = TestTasks::new(shutdown.clone(), vec![agent_task]);

    let service_port: u16 = 8090;
    let config = Config::parse(&format!(
        r#"
        [app.{name}]
        script = "exec sleep 600"
        port = {service_port}
    "#
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy {
            config,
            events: ev_tx,
        })
        .await
        .unwrap();
    while ev_rx.recv().await.is_some() {}

    let vip = VirtualIP::from_service_id(&ServiceId::new("default", name.as_str()));
    let bpf = BpfServiceMap::new();
    // Wait for the backend to register so the VIP resolves to a real entry.
    // Without one, the control below proves nothing, so a wait that runs out
    // fails here rather than carrying on with half a setup (#2955).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let has = {
            let mut e = ebpf.lock().await;
            bpf.read_backends(&mut e, vip, service_port)
                .unwrap()
                .is_some_and(|v| v.count >= 1)
        };
        if has {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the agent never mirrored the faulty app's backend into backend_map"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let vip_addr = SocketAddr::new(vip.0.into(), service_port);

    // Control: with a backend but no fault, the connect is rewritten to the
    // (non-listening) backend → ECONNREFUSED, never EPERM.
    let before = TcpStream::connect_timeout(&vip_addr, Duration::from_secs(1));
    assert_ne!(
        before.as_ref().err().map(|e| e.kind()),
        Some(ErrorKind::PermissionDenied),
        "VIP should not be dropped before the fault"
    );

    // Inject a 100% Drop fault on the service.
    let (resp_tx, resp_rx) = oneshot::channel();
    cmd_tx
        .send(AgentCommand::InjectFault {
            reservation: None,
            replica_evidence: None,
            injection: None,
            request: FaultRequest {
                author: None,
                workload: Default::default(),
                task_index: None,
                fault_type: FaultType::Drop { probability: 100 },
                target_service: name.clone(),
                namespace: Some("default".into()),
                target_instance: None,
                target_node: None,
                duration: Duration::from_secs(30),
                injected_by: "test".into(),
                reason: None,
                include_leader: false,
                override_safety: false,
                acknowledged: false,
            },
            response: resp_tx,
        })
        .await
        .unwrap();
    resp_rx
        .await
        .unwrap()
        .expect("drop fault should be accepted");

    // Now the VIP is dropped before any rewrite → EPERM.
    let dropped = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut ok = false;
        while tokio::time::Instant::now() < deadline {
            let r = TcpStream::connect_timeout(&vip_addr, Duration::from_secs(1));
            if r.as_ref().err().map(|e| e.kind()) == Some(ErrorKind::PermissionDenied) {
                ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        ok
    };
    assert!(
        dropped,
        "Drop fault did not refuse the VIP with EPERM (fault_connect_map not applied)"
    );

    shutdown.cancel();
}

/// A service partition is keyed by the source cgroup, not merely by the
/// destination VIP. Program the current test cgroup as the source and prove
/// the connect hook refuses the VIP, then delete the exact key and prove the
/// refusal disappears.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn partition_fault_blocks_its_source_cgroup_and_clears() {
    use reliaburger::sesame::egress::cgroup_id_of_pid;
    use reliaburger::smoker::bpf_maps;
    use reliaburger::smoker::bpf_types::{
        BpfConnectFaultValue, FAULT_ACTION_PARTITION, partition_fault_key,
    };
    use std::io::ErrorKind;

    let mut ebpf = load_ebpf();
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", "partition-target"));
    let port = 18_080u16;
    let address = SocketAddr::new(vip.0.into(), port);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test backend");
    let mut service_map = ServiceMap::new();
    service_map
        .register_app("partition-target", "default", port, None)
        .expect("register partition target");
    service_map
        .add_backend(
            &ServiceId::new("default", "partition-target"),
            BackendInstance {
                instance_id: "partition-target-0".to_string(),
                node_ip: Ipv4Addr::LOCALHOST,
                host_port: listener.local_addr().expect("backend address").port(),
                healthy: true,
                local: false,
            },
        )
        .expect("register test backend");
    BpfServiceMap::new()
        .sync_from_service_map(&service_map, &mut ebpf)
        .expect("publish partition target");
    let source_cgroup_id =
        cgroup_id_of_pid(std::process::id()).expect("resolve the test source cgroup");
    let key = partition_fault_key(vip.to_network_byte_order(), port.to_be(), source_cgroup_id);
    let value = BpfConnectFaultValue {
        action: FAULT_ACTION_PARTITION,
        probability: 100,
        _pad: [0; 6],
        delay_ns: 0,
        jitter_ns: 0,
        expires_ns: 0,
    };

    assert_ne!(
        TcpStream::connect_timeout(&address, Duration::from_secs(1))
            .as_ref()
            .err()
            .map(std::io::Error::kind),
        Some(ErrorKind::PermissionDenied),
        "VIP must not be denied before the partition key exists"
    );
    let other_source_key = partition_fault_key(
        vip.to_network_byte_order(),
        port.to_be(),
        source_cgroup_id.wrapping_add(1),
    );
    bpf_maps::write_connect_fault(&mut ebpf.bpf, other_source_key, value)
        .expect("install a key for a different source cgroup");
    assert_ne!(
        TcpStream::connect_timeout(&address, Duration::from_secs(1))
            .as_ref()
            .err()
            .map(std::io::Error::kind),
        Some(ErrorKind::PermissionDenied),
        "a partition for another source cgroup blocked this caller"
    );
    bpf_maps::delete_connect_fault(&mut ebpf.bpf, &other_source_key)
        .expect("delete the different-source control key");

    bpf_maps::write_connect_fault(&mut ebpf.bpf, key, value)
        .expect("install source-scoped partition key");
    assert_eq!(
        TcpStream::connect_timeout(&address, Duration::from_secs(1))
            .as_ref()
            .err()
            .map(std::io::Error::kind),
        Some(ErrorKind::PermissionDenied),
        "partition key did not block its source cgroup"
    );

    bpf_maps::delete_connect_fault(&mut ebpf.bpf, &key).expect("delete partition key");
    assert_ne!(
        TcpStream::connect_timeout(&address, Duration::from_secs(1))
            .as_ref()
            .err()
            .map(std::io::Error::kind),
        Some(ErrorKind::PermissionDenied),
        "source remained partitioned after deleting the owned key"
    );
    ebpf.detach().unwrap();
}

/// A partition from an app must cover every one of its instances before the
/// agent says it's in place (#625). The runtime names each caller's cgroup
/// slowly here, as runc's owner does on a loaded host: three reads of 300 ms
/// don't fit the turn's 500 ms budget. A caller left without a cgroup gets
/// no `fault_connect_map` key and no connection cut, so its pooled
/// connections to the target kept working after the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn partition_answers_only_once_every_source_instance_is_covered() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::config::Config;
    use reliaburger::grill::mock::MockGrill;
    use reliaburger::grill::port::PortAllocator;
    use reliaburger::grill::{Grill, InstanceId};
    use reliaburger::smoker::bpf_maps;
    use reliaburger::smoker::bpf_types::partition_fault_key;
    use reliaburger::smoker::types::{FaultRequest, FaultType};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc, oneshot};

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let volumes = TestVolumes::new();
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(42500, 42800),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    let source = root_app_name("caller", volumes.path());
    let target = root_app_name("cache", volumes.path());
    let _source_cgroups = AppCgroups::new("default", &source);
    let _target_cgroups = AppCgroups::new("default", &target);
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let agent_task = tokio::spawn(async move { agent.run().await });
    let _tasks = TestTasks::new(shutdown.clone(), vec![agent_task]);

    let target_port: u16 = 6379;
    let config = Config::parse(&format!(
        r#"
        [app.{source}]
        image = "mock:image"
        replicas = 3

        [app.{target}]
        image = "mock:image"
        port = {target_port}
    "#
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy {
            config,
            events: ev_tx,
        })
        .await
        .unwrap();
    while let Some(event) = ev_rx.recv().await {
        assert!(
            !matches!(event, reliaburger::bun::agent::ApplyEvent::Error { .. }),
            "deployment failed: {event:?}"
        );
    }

    grill.set_workload_cgroup_delay(Some(Duration::from_millis(300)));
    let (response, answer) = oneshot::channel();
    cmd_tx
        .send(AgentCommand::InjectFault {
            reservation: None,
            replica_evidence: None,
            injection: None,
            request: FaultRequest {
                author: None,
                workload: Default::default(),
                task_index: None,
                fault_type: FaultType::Partition {
                    source_app: Some(source.clone()),
                },
                target_service: target.clone(),
                namespace: Some("default".into()),
                target_instance: None,
                target_node: None,
                duration: Duration::from_secs(60),
                injected_by: "test".into(),
                reason: None,
                include_leader: false,
                override_safety: false,
                acknowledged: true,
            },
            response,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), answer)
        .await
        .expect("the partition was never answered")
        .unwrap()
        .expect("the partition should be accepted");

    // Read what the kernel holds the moment the answer arrives.
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", target.as_str()));
    let mut missing = Vec::new();
    {
        let mut e = ebpf.lock().await;
        for replica in 0..3 {
            let instance = InstanceId(format!("default__{source}-{replica}"));
            let cgroup = Grill::workload_cgroup(&grill, &instance)
                .await
                .unwrap()
                .expect("the mock names each caller's cgroup");
            let key = partition_fault_key(vip.to_network_byte_order(), target_port.to_be(), cgroup);
            if bpf_maps::read_connect_fault(&mut e.bpf, &key)
                .unwrap()
                .is_none()
            {
                missing.push(instance.0);
            }
        }
    }
    assert!(
        missing.is_empty(),
        "the partition was reported in place before it covered {missing:?}"
    );
    shutdown.cancel();
}

/// #704: a job's attempt is a caller like an app's instance. A partition
/// `--from` the job keys the attempt's own cgroup in `fault_connect_map`, so
/// the kernel refuses its connections to the target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn partition_from_an_array_attempt_blocks_its_cgroup() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::bun::live_attempts::{AttemptHandle, LiveAttempt};
    use reliaburger::config::Config;
    use reliaburger::grill::mock::MockGrill;
    use reliaburger::grill::port::PortAllocator;
    use reliaburger::grill::{Grill, InstanceId};
    use reliaburger::smoker::bpf_maps;
    use reliaburger::smoker::bpf_types::partition_fault_key;
    use reliaburger::smoker::types::{FaultRequest, FaultType};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc, oneshot};

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let volumes = TestVolumes::new();
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(42800, 43000),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    let target = root_app_name("store", volumes.path());
    let _target_cgroups = AppCgroups::new("default", &target);

    // The attempt: a runtime instance with a cgroup of its own, as a fresh
    // task container has.
    let relative = format!("/rbtest-704-attempt-{}", std::process::id());
    let cgroup = std::path::PathBuf::from(format!("/sys/fs/cgroup{relative}"));
    std::fs::create_dir_all(&cgroup).unwrap();
    let job: reliaburger::config::job::JobSpec =
        toml::from_str("runtime='process'\nexec='/bin/sh'").unwrap();
    let spec =
        reliaburger::grill::oci::generate_job_oci_spec("task", "default", &job, &relative, None);
    let attempt_id = InstanceId("default__executor-704-0".into());
    grill.create(&attempt_id, &spec).await.unwrap();
    let _listing = agent.live_attempts().register(LiveAttempt {
        namespace: "default".into(),
        job: "render".into(),
        batch_id: 704,
        task_count: 8,
        index: 5,
        attempt: 1,
        handle: AttemptHandle::Instance(attempt_id.clone()),
        cgroup: Some(cgroup.clone()),
        shared_executor: None,
    });

    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let agent_task = tokio::spawn(async move { agent.run().await });
    let _tasks = TestTasks::new(shutdown.clone(), vec![agent_task]);

    let target_port: u16 = 6380;
    let config = Config::parse(&format!(
        "[app.{target}]\nimage = \"mock:image\"\nport = {target_port}\n"
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy {
            config,
            events: ev_tx,
        })
        .await
        .unwrap();
    while let Some(event) = ev_rx.recv().await {
        assert!(
            !matches!(event, reliaburger::bun::agent::ApplyEvent::Error { .. }),
            "deployment failed: {event:?}"
        );
    }

    let (response, answer) = oneshot::channel();
    cmd_tx
        .send(AgentCommand::InjectFault {
            reservation: None,
            replica_evidence: None,
            injection: None,
            request: FaultRequest {
                author: None,
                workload: Default::default(),
                task_index: None,
                fault_type: FaultType::Partition {
                    source_app: Some("render".into()),
                },
                target_service: target.clone(),
                namespace: Some("default".into()),
                target_instance: None,
                target_node: None,
                duration: Duration::from_secs(60),
                injected_by: "test".into(),
                reason: None,
                include_leader: false,
                override_safety: false,
                acknowledged: true,
            },
            response,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), answer)
        .await
        .expect("the partition was never answered")
        .unwrap()
        .expect("a job's attempt is a partition source");

    let vip = VirtualIP::from_service_id(&ServiceId::new("default", target.as_str()));
    let cgroup_id = Grill::workload_cgroup(&grill, &attempt_id)
        .await
        .unwrap()
        .expect("the attempt has a cgroup");
    let key = partition_fault_key(vip.to_network_byte_order(), target_port.to_be(), cgroup_id);
    let keyed = bpf_maps::read_connect_fault(&mut ebpf.lock().await.bpf, &key)
        .unwrap()
        .is_some();
    shutdown.cancel();
    let _ = std::fs::remove_dir(&cgroup);
    assert!(keyed, "the partition didn't key the attempt's cgroup");
}

// ---------------------------------------------------------------------------
// Tier 2b: Egress allowlist (L16)
// ---------------------------------------------------------------------------

/// With egress enforcement on for a cgroup, a listed destination is
/// reachable and every other destination is denied (EPERM). We enforce on a
/// fresh cgroup that only this test's probes join, as the product does per
/// workload. The runner's cgroup holds every other test process, so
/// enforcing there would deny their connects too (#919).
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn egress_denied_by_default_allowed_when_listed() {
    use reliaburger::sesame::egress::{self, EGRESS_ALLOW, EgressKey, EgressValue};

    let mut ebpf = load_ebpf();

    // Two real listeners: one we'll allow, one we won't.
    let allowed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let allowed_port = allowed.local_addr().unwrap().port();
    let unlisted = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let denied_port = unlisted.local_addr().unwrap().port();

    let probe = ProbeCgroup::new("egress-default-deny");
    let cgroup_id = probe.id;

    // Allow only 127.0.0.1:allowed_port for the probe's cgroup, then enforce.
    let key = EgressKey {
        src_cgroup_id: cgroup_id,
        dst_ip: u32::from(Ipv4Addr::LOCALHOST).to_be(),
        dst_port: allowed_port.to_be(),
        _pad: 0,
    };
    egress::write_egress_entry(
        &mut ebpf.bpf,
        key,
        EgressValue {
            action: EGRESS_ALLOW,
        },
    )
    .expect("write egress entry");
    egress::set_egress_enforced(&mut ebpf.bpf, cgroup_id).expect("enable egress enforcement");
    assert_runner_cgroup_unrestricted(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), denied_port));

    // The allowed destination connects.
    let ok = probe.attempt(
        Transport::Tcp,
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), allowed_port),
    );
    assert!(
        ok.is_ok(),
        "listed egress destination should connect: {ok:?}"
    );

    // The unlisted destination is denied with EPERM (BPF returns 0).
    let blocked = probe.attempt(
        Transport::Tcp,
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), denied_port),
    );
    assert!(
        denied(&blocked),
        "unlisted egress destination should be denied with EPERM, got {blocked:?}"
    );

    // Unconnected UDP uses sendmsg()/sendto(), not connect(). The matching
    // cgroup hooks must enforce the same policy or UDP walks around it.
    let udp_allowed = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp_allowed_port = udp_allowed.local_addr().unwrap().port();
    let udp_denied = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp_denied_port = udp_denied.local_addr().unwrap().port();
    let udp_key = EgressKey {
        src_cgroup_id: cgroup_id,
        dst_ip: u32::from(Ipv4Addr::LOCALHOST).to_be(),
        dst_port: udp_allowed_port.to_be(),
        _pad: 0,
    };
    egress::write_egress_entry(
        &mut ebpf.bpf,
        udp_key,
        EgressValue {
            action: EGRESS_ALLOW,
        },
    )
    .unwrap();
    let udp_ok = probe.attempt(
        Transport::Udp,
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), udp_allowed_port),
    );
    assert!(
        udp_ok.is_ok(),
        "listed UDP destination should send: {udp_ok:?}"
    );
    let udp_blocked = probe.attempt(
        Transport::Udp,
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), udp_denied_port),
    );
    assert!(
        denied(&udp_blocked),
        "unlisted UDP destination should be denied with EPERM, got {udp_blocked:?}"
    );

    egress::delete_cgroup_egress_state(&mut ebpf.bpf, cgroup_id).expect("scrub");
    ebpf.detach().unwrap();
}

/// #2685: an egress allowlist covers real addresses, not service VIPs. A
/// caller whose allowlist names nothing still reaches a service in its own
/// namespace through the VIP (isolation decides that path), but not the same
/// backend at its real address. The manual and Chapter 10 promise both.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn egress_allowlist_exempts_vips_but_not_the_backends_real_address() {
    use reliaburger::sesame::{egress, firewall};

    let mut ebpf = load_ebpf();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let backend_port = listener.local_addr().unwrap().port();
    let mut map = ServiceMap::new();
    map.register_app("vip-exempt", "shop", 7791, None).unwrap();
    let service = ServiceId::new("shop", "vip-exempt");
    map.add_backend(
        &service,
        BackendInstance {
            instance_id: "vip-exempt-0".to_string(),
            node_ip: Ipv4Addr::LOCALHOST,
            host_port: backend_port,
            healthy: true,
            local: true,
        },
    )
    .unwrap();
    let entry = map.resolve(&service).unwrap().clone();
    BpfServiceMap::new()
        .update_backends_bpf(&mut ebpf, entry.vip, entry.port, &entry)
        .expect("write backend entry");
    let vip = SocketAddr::new(entry.vip.0.into(), entry.port);
    let real = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), backend_port);

    // A caller in the service's namespace whose allowlist is empty: the
    // enforcement flag with no allow entries denies every real address.
    let probe = ProbeCgroup::new("egress-vip-exempt");
    firewall::write_cgroup_namespace_entry(&mut ebpf.bpf, probe.id, entry.namespace_identity())
        .unwrap();
    egress::set_egress_enforced(&mut ebpf.bpf, probe.id).expect("enable egress enforcement");
    assert_runner_cgroup_unrestricted(real);

    let through_vip = probe.connect(vip);
    let to_real_address = probe.connect(real);

    egress::delete_cgroup_egress_state(&mut ebpf.bpf, probe.id).expect("scrub egress");
    firewall::delete_cgroup_firewall_state(&mut ebpf.bpf, probe.id).unwrap();
    ebpf.detach().unwrap();

    assert!(
        through_vip.is_ok(),
        "the VIP should bypass the egress allowlist: {through_vip:?}"
    );
    assert!(
        denied(&to_real_address),
        "the backend's real address should meet the allowlist and be denied, got {to_real_address:?}"
    );
}

/// NET6: clearing a cgroup's egress must delete its allow entries, not just
/// flip the enable flag — otherwise a recycled cgroup id inherits a departed
/// instance's destinations. This drives the exact map operations `clear_egress`
/// performs (a `delete_egress_entry` per destination, then
/// `clear_egress_enforced`) and asserts nothing survives.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn egress_cleanup_deletes_destinations_not_just_the_flag() {
    use reliaburger::sesame::egress::{self, EGRESS_ALLOW, EgressKey, EgressValue};

    let mut ebpf = load_ebpf();

    // A synthetic cgroup id (well outside the real range) with two allowed
    // destinations and enforcement enabled.
    let cgroup_id: u64 = 0xDEAD_BEEF_CAFE_6006;
    let dests = [
        (Ipv4Addr::new(10, 0, 0, 1), 443u16),
        (Ipv4Addr::new(10, 0, 0, 2), 80u16),
    ];
    let keys: Vec<EgressKey> = dests
        .iter()
        .map(|(ip, port)| EgressKey {
            src_cgroup_id: cgroup_id,
            dst_ip: u32::from(*ip).to_be(),
            dst_port: port.to_be(),
            _pad: 0,
        })
        .collect();
    for key in &keys {
        egress::write_egress_entry(
            &mut ebpf.bpf,
            *key,
            EgressValue {
                action: EGRESS_ALLOW,
            },
        )
        .expect("write egress entry");
    }
    egress::set_egress_enforced(&mut ebpf.bpf, cgroup_id).expect("enable enforcement");

    // Programmed: both destinations allowed, enforcement on.
    assert!(egress::egress_enforced(&mut ebpf.bpf, cgroup_id).unwrap());
    for key in &keys {
        assert!(
            egress::egress_allowed(&mut ebpf.bpf, *key).unwrap(),
            "destination should be allowed after write"
        );
    }

    // The cleanup clear_egress now performs: delete each destination, then the
    // enable flag.
    for key in &keys {
        egress::delete_egress_entry(&mut ebpf.bpf, *key).expect("delete egress entry");
    }
    egress::clear_egress_enforced(&mut ebpf.bpf, cgroup_id).expect("clear enforcement");

    // Nothing lingers for a future cgroup that reuses this id.
    assert!(
        !egress::egress_enforced(&mut ebpf.bpf, cgroup_id).unwrap(),
        "enforcement flag should be cleared"
    );
    for key in &keys {
        assert!(
            !egress::egress_allowed(&mut ebpf.bpf, *key).unwrap(),
            "destination should be gone after delete (NET6)"
        );
    }

    ebpf.detach().unwrap();
}

// ---------------------------------------------------------------------------
// Tier 2c: Namespace isolation (NET5)
// ---------------------------------------------------------------------------

/// NET5: the connect hook only enforces namespace isolation once the source
/// cgroup's namespace is recorded in `cgroup_namespace_map`. With that written,
/// a connect to a service in a *different* namespace is denied (EPERM) unless
/// `firewall_map` carries an explicit `(src_cgroup, dst_app)` allow. This is
/// the userspace half NET5 was missing — the C hook already implemented the
/// check. We enforce against the *test's own* cgroup so
/// `bpf_get_current_cgroup_id()` matches what we program.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn namespace_isolation_denies_cross_namespace_by_default() {
    use reliaburger::onion::ebpf::maps::BpfServiceMap;
    use reliaburger::sesame::firewall::{
        self, FIREWALL_ALLOW, ResolvedFirewallRule, rules_to_bpf_entries,
    };

    let mut ebpf = load_ebpf();

    // A destination service in "backend-ns" with one real backend, mirrored
    // into backend_map so the VIP resolves (count >= 1) and the hook reaches
    // the firewall check rather than the no-backend early-out.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let backend_port = listener.local_addr().unwrap().port();
    let mut map = ServiceMap::new();
    map.register_app("dest", "backend-ns", backend_port, None)
        .unwrap();
    map.add_backend(
        &ServiceId::new("backend-ns", "dest"),
        BackendInstance {
            instance_id: "dest-0".to_string(),
            node_ip: Ipv4Addr::LOCALHOST,
            host_port: backend_port,
            healthy: true,
            local: false,
        },
    )
    .unwrap();
    let entry = map
        .resolve(&ServiceId::new("backend-ns", "dest"))
        .unwrap()
        .clone();
    BpfServiceMap::new()
        .update_backends_bpf(&mut ebpf, entry.vip, entry.port, &entry)
        .expect("write backend entry");

    // Put a probe cgroup in a *different* namespace than the destination
    // service. Any id that differs from the service's forces the hook's
    // cross-namespace branch. The probe, not the test process, is bound, so
    // concurrent tests sharing the runner's cgroup are untouched.
    let probe = ProbeCgroup::new("isolation-default");
    let src_cgroup = probe.id;
    let src_ns = reliaburger::onion::identity::KernelIdentity::of_namespace("another");
    firewall::write_cgroup_namespace_entry(&mut ebpf.bpf, src_cgroup, src_ns)
        .expect("write cgroup-namespace entry");

    let vip_dst = SocketAddr::new(entry.vip.0.into(), entry.port);

    // Cross-namespace, no allow entry → denied with EPERM.
    let blocked = probe.connect(vip_dst);
    assert!(
        denied(&blocked),
        "cross-namespace connect should be denied with EPERM, got {blocked:?}"
    );

    // Add the explicit allow → the same connect is now rewritten to the live
    // backend and succeeds. Only the firewall entry changed between the two.
    for (key, value) in rules_to_bpf_entries(&[ResolvedFirewallRule {
        key: reliaburger::onion::types::FirewallKey::from_cgroup(src_cgroup, entry.app_identity()),
        action: FIREWALL_ALLOW,
    }]) {
        firewall::write_firewall_entry(&mut ebpf.bpf, key, value).expect("write firewall entry");
    }
    let allowed = probe.connect(vip_dst);
    assert!(
        allowed.is_ok(),
        "allowed cross-namespace connect should reach the backend: {allowed:?}"
    );

    // Forget the probe's identity so a reused cgroup id inherits nothing.
    firewall::delete_cgroup_firewall_state(&mut ebpf.bpf, src_cgroup).ok();
    ebpf.detach().unwrap();
}

/// `team-44124` and `team-87375` have one 32-bit number, which was all that
/// the kernel had up to 0.4.3, so each could reach the other.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_namespace_cant_reach_one_that_shared_its_32_bit_number() {
    use reliaburger::onion::ebpf::maps::BpfServiceMap;
    use reliaburger::onion::identity::KernelIdentity;
    use reliaburger::sesame::firewall;

    let mut ebpf = load_ebpf();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let id = ServiceId::new("team-44124", "db");
    let mut map = ServiceMap::new();
    map.register(&id, port, None).unwrap();
    map.add_backend(
        &id,
        BackendInstance {
            instance_id: "db-0".to_string(),
            node_ip: Ipv4Addr::LOCALHOST,
            host_port: port,
            healthy: true,
            local: false,
        },
    )
    .unwrap();
    let entry = map.resolve(&id).unwrap().clone();
    BpfServiceMap::new()
        .update_backends_bpf(&mut ebpf, entry.vip, entry.port, &entry)
        .expect("write backend entry");

    let probe = ProbeCgroup::new("isolation-clash");
    let vip = SocketAddr::new(entry.vip.0.into(), entry.port);
    let mut from = |namespace: &str| {
        firewall::write_cgroup_namespace_entry(
            &mut ebpf.bpf,
            probe.id,
            KernelIdentity::of_namespace(namespace),
        )
        .expect("write cgroup-namespace entry");
        probe.connect(vip)
    };
    let stranger = from("team-1");
    let clashing = from("team-87375");
    let own = from("team-44124");
    firewall::delete_cgroup_firewall_state(&mut ebpf.bpf, probe.id).ok();
    ebpf.detach().unwrap();

    assert!(denied(&stranger), "another namespace: {stranger:?}");
    assert!(denied(&clashing), "the same old number: {clashing:?}");
    assert!(own.is_ok(), "the service's own namespace: {own:?}");
}

/// #2570: a service with no backend refuses its own namespace's callers
/// with `ECONNREFUSED`, but another namespace's caller is still denied with
/// `EPERM`, before the backend count is looked at, so the refusal can't tell
/// it whether the service has any backends.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn an_empty_service_in_another_namespace_is_still_denied() {
    use reliaburger::sesame::firewall;

    let mut ebpf = load_ebpf();
    let mut map = ServiceMap::new();
    map.register_app("empty-dest", "backend-ns", 7779, None)
        .unwrap();
    let entry = map
        .resolve(&ServiceId::new("backend-ns", "empty-dest"))
        .unwrap()
        .clone();
    BpfServiceMap::new()
        .update_backends_bpf(&mut ebpf, entry.vip, entry.port, &entry)
        .expect("write backend entry");
    let address = SocketAddr::new(entry.vip.0.into(), entry.port);

    let outsider = ProbeCgroup::new("empty-outsider");
    firewall::write_cgroup_namespace_entry(
        &mut ebpf.bpf,
        outsider.id,
        reliaburger::onion::identity::KernelIdentity::of_namespace("another"),
    )
    .unwrap();
    let insider = ProbeCgroup::new("empty-insider");
    firewall::write_cgroup_namespace_entry(&mut ebpf.bpf, insider.id, entry.namespace_identity())
        .unwrap();
    let from_outside = outsider.connect(address);
    let from_inside = insider.connect(address);
    firewall::delete_cgroup_firewall_state(&mut ebpf.bpf, outsider.id).ok();
    firewall::delete_cgroup_firewall_state(&mut ebpf.bpf, insider.id).ok();
    ebpf.detach().unwrap();

    assert!(
        denied(&from_outside),
        "another namespace is denied with EPERM: {from_outside:?}"
    );
    assert!(
        from_inside
            .as_ref()
            .is_err_and(|error| error.contains("refused")),
        "the service's own namespace is refused with ECONNREFUSED: {from_inside:?}"
    );
}

/// A caller from another namespace learns nothing from the port it tries.
/// `route_vip` used to refuse a VIP and port no service holds before it
/// looked at isolation, so another namespace's caller got `EPERM` on the
/// port the service declares and `ECONNREFUSED` on every other one, and
/// could find the declared port by trying. With no service at that port
/// there's no owner to check against, so a caller bound to any namespace
/// is denied; only a caller outside every namespace, which isolation never
/// limits, is refused (see `ebpf_connect_to_vip_no_backends_refused`).
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn another_namespaces_vip_is_denied_on_every_port() {
    use reliaburger::sesame::firewall;

    let mut ebpf = load_ebpf();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let backend_port = listener.local_addr().unwrap().port();
    let mut map = ServiceMap::new();
    map.register_app("ported-dest", "backend-ns", 7781, None)
        .unwrap();
    let service = ServiceId::new("backend-ns", "ported-dest");
    map.add_backend(
        &service,
        BackendInstance {
            instance_id: "ported-dest-0".to_string(),
            node_ip: Ipv4Addr::LOCALHOST,
            host_port: backend_port,
            healthy: true,
            local: true,
        },
    )
    .unwrap();
    let entry = map.resolve(&service).unwrap().clone();
    BpfServiceMap::new()
        .update_backends_bpf(&mut ebpf, entry.vip, entry.port, &entry)
        .expect("write backend entry");
    let declared = SocketAddr::new(entry.vip.0.into(), entry.port);
    let undeclared = SocketAddr::new(entry.vip.0.into(), entry.port + 1);

    let outsider = ProbeCgroup::new("ported-outsider");
    firewall::write_cgroup_namespace_entry(
        &mut ebpf.bpf,
        outsider.id,
        reliaburger::onion::identity::KernelIdentity::of_namespace("another"),
    )
    .unwrap();
    let insider = ProbeCgroup::new("ported-insider");
    firewall::write_cgroup_namespace_entry(&mut ebpf.bpf, insider.id, entry.namespace_identity())
        .unwrap();
    let outside_declared = outsider.connect(declared);
    let outside_undeclared = outsider.connect(undeclared);
    let inside_declared = insider.connect(declared);
    let inside_undeclared = insider.connect(undeclared);
    firewall::delete_cgroup_firewall_state(&mut ebpf.bpf, outsider.id).ok();
    firewall::delete_cgroup_firewall_state(&mut ebpf.bpf, insider.id).ok();
    ebpf.detach().unwrap();

    assert!(
        denied(&outside_declared),
        "the declared port: {outside_declared:?}"
    );
    assert!(
        denied(&outside_undeclared),
        "another port is denied the same way, not refused: {outside_undeclared:?}"
    );
    assert!(
        inside_declared.is_ok(),
        "its own namespace reaches it: {inside_declared:?}"
    );
    assert!(
        denied(&inside_undeclared),
        "a port no service holds has no owner to vouch for it: {inside_undeclared:?}"
    );
}

/// A UDP `connect()` runs the connect hooks too, and the refusal's
/// loopback port 0 would accept it: the socket connects, every `send`
/// succeeds, and the datagrams go nowhere, because only a later `recv`
/// sees the port-unreachable. A fire-and-forget client, statsd to a
/// service VIP, would lose them without an error. So a UDP connect to a
/// VIP with nothing to route to is still denied with `EPERM`, which fails
/// at `connect()`.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_udp_connect_to_a_vip_with_no_backend_fails_at_connect() {
    let mut ebpf = load_ebpf();
    let service = ServiceId::new("default", "empty-udp");
    let mut services = ServiceMap::new();
    services
        .register_app("empty-udp", "default", 7790, None)
        .unwrap();
    BpfServiceMap::new()
        .sync_from_service_map(&services, &mut ebpf)
        .unwrap();
    let address = SocketAddr::new(VirtualIP::from_service_id(&service).0.into(), 7790);
    let unknown = SocketAddr::new(
        VirtualIP::from_service_id(&ServiceId::new("default", "no-such-udp"))
            .0
            .into(),
        7790,
    );
    let plain = std::net::UdpSocket::bind("0.0.0.0:0")
        .unwrap()
        .connect(address);
    let unused = std::net::UdpSocket::bind("0.0.0.0:0")
        .unwrap()
        .connect(unknown);
    let mapped = std::net::UdpSocket::bind("[::]:0")
        .unwrap()
        .connect(v4_mapped(address));
    let tcp = TcpStream::connect_timeout(&address, Duration::from_secs(2));
    ebpf.detach().unwrap();

    for (what, result) in [
        ("IPv4", plain),
        ("an unused VIP", unused),
        ("v4-mapped", mapped),
    ] {
        let err = result.expect_err("a UDP connect with no backend fails");
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::PermissionDenied,
            "{what}: denied at connect(), not connected to nothing: {err}"
        );
    }
    assert_eq!(
        tcp.expect_err("no backend").kind(),
        std::io::ErrorKind::ConnectionRefused,
        "TCP is still refused"
    );
}

/// An explicit grant must identify the destination service, not its bare name.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn namespace_grant_cannot_authorise_a_same_named_destination() {
    use reliaburger::sesame::firewall;
    use std::collections::HashMap;
    assert!(ebpf_tests_enabled());
    let mut ebpf = OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut services = ServiceMap::new();
    for namespace in ["permitted", "private"] {
        let id = ServiceId::new(namespace, "database");
        let allowed = if namespace == "permitted" {
            vec!["frontend/client".into()]
        } else {
            vec![]
        };
        services.register(&id, port, Some(allowed)).unwrap();
        services
            .add_backend(
                &id,
                BackendInstance {
                    instance_id: format!("{namespace}__database-0"),
                    node_ip: Ipv4Addr::LOCALHOST,
                    host_port: port,
                    healthy: true,
                    local: false,
                },
            )
            .unwrap();
        let entry = services.resolve(&id).unwrap();
        BpfServiceMap::new()
            .update_backends_bpf(&mut ebpf, entry.vip, entry.port, entry)
            .unwrap();
    }
    let probe = ProbeCgroup::new("grant-identity");
    let cgroup = probe.id;
    firewall::write_cgroup_namespace_entry(
        &mut ebpf.bpf,
        cgroup,
        reliaburger::onion::identity::KernelIdentity::of_namespace("frontend"),
    )
    .unwrap();
    let sources = HashMap::from([(("frontend".into(), "client".into()), vec![cgroup])]);
    let entries = services
        .resolve_all()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    for (key, value) in
        firewall::rules_to_bpf_entries(&firewall::resolve_firewall_rules(&entries, &sources))
    {
        firewall::write_firewall_entry(&mut ebpf.bpf, key, value).unwrap();
    }
    let permitted = services
        .resolve(&ServiceId::new("permitted", "database"))
        .unwrap();
    let private = services
        .resolve(&ServiceId::new("private", "database"))
        .unwrap();
    let allowed = probe.connect(SocketAddr::new(permitted.vip.0.into(), port));
    let refused = probe.connect(SocketAddr::new(private.vip.0.into(), port));
    firewall::delete_cgroup_firewall_state(&mut ebpf.bpf, cgroup).unwrap();
    ebpf.detach().unwrap();
    assert!(
        allowed.is_ok(),
        "explicitly allowed destination failed: {allowed:?}"
    );
    assert!(
        denied(&refused),
        "grant to permitted/database also authorised private/database: {refused:?}"
    );
}

// ---------------------------------------------------------------------------
// Tier 2d: Isolation on real addresses (#677)
// ---------------------------------------------------------------------------

/// Bind a TCP listener on a loopback address of its own, so the test's
/// `destination_map` entries can't touch any other test's traffic.
fn private_listener(last_octet: u8) -> (std::net::TcpListener, SocketAddr) {
    let listener = std::net::TcpListener::bind(SocketAddr::new(
        Ipv4Addr::new(127, 0, 0, last_octet).into(),
        0,
    ))
    .unwrap();
    let address = listener.local_addr().unwrap();
    (listener, address)
}

/// A cgroup of the test's own that its probes connect from. Concurrent tests
/// share the runner's cgroup, so binding that one to a namespace would hold
/// their traffic to it too.
struct ProbeCgroup {
    path: PathBuf,
    id: u64,
}

impl ProbeCgroup {
    fn new(label: &str) -> Self {
        let path = PathBuf::from(format!(
            "/sys/fs/cgroup/rb-ebpf-probe-{label}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        let id = reliaburger::sesame::egress::cgroup_id_of_path(&path).unwrap();
        Self { path, id }
    }

    /// Probe from an existing cgroup, such as a delegated task's.
    fn at(path: PathBuf) -> Self {
        let id = reliaburger::sesame::egress::cgroup_id_of_path(&path).unwrap();
        Self { path, id }
    }

    /// Open `kind` (`tcp` or `udp`) to `address` from a fresh process in
    /// this cgroup. `Err` carries what the shell said when it was refused.
    fn open(&self, kind: &str, address: SocketAddr) -> Result<(), String> {
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "echo $$ > {}/cgroup.procs && exec bash -c 'exec 3<>/dev/{kind}/{}/{}'",
                self.path.display(),
                address.ip(),
                address.port()
            ))
            .output()
            .unwrap();
        if output.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    }

    fn connect(&self, address: SocketAddr) -> Result<(), String> {
        self.open("tcp", address)
    }

    /// Send over `transport` to `address` from a child of this test binary
    /// that joins this cgroup before it opens a socket, as a workload sits in
    /// a cgroup of its own. `Err` carries the error kind and message.
    fn attempt(&self, transport: Transport, address: SocketAddr) -> Result<(), String> {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "egress_probe_process_fixture",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(EGRESS_PROBE_CGROUP, &self.path)
            .env(EGRESS_PROBE_TRANSPORT, transport.as_str())
            .env(EGRESS_PROBE_ADDRESS, address.to_string())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let Some(verdict) = stdout
            .lines()
            .find_map(|line| line.strip_prefix(EGRESS_PROBE_VERDICT))
        else {
            panic!("the egress probe reported no verdict: {output:?}");
        };
        match verdict {
            "ok" => Ok(()),
            refusal => Err(refusal.to_string()),
        }
    }
}

/// What an egress probe sends: a TCP connect, or an unconnected UDP datagram,
/// which the `sendmsg` hooks police rather than the `connect` ones.
#[derive(Debug, Clone, Copy)]
enum Transport {
    Tcp,
    Udp,
}

impl Transport {
    fn as_str(self) -> &'static str {
        match self {
            Transport::Tcp => "tcp",
            Transport::Udp => "udp",
        }
    }
}

const EGRESS_PROBE_CGROUP: &str = "RELIABURGER_EGRESS_PROBE_CGROUP";
const EGRESS_PROBE_TRANSPORT: &str = "RELIABURGER_EGRESS_PROBE_TRANSPORT";
const EGRESS_PROBE_ADDRESS: &str = "RELIABURGER_EGRESS_PROBE_ADDRESS";
const EGRESS_PROBE_VERDICT: &str = "egress-probe-verdict: ";

/// The child [`ProbeCgroup::attempt`] starts. It moves itself into the
/// probe's cgroup, sends once and prints what the kernel said.
#[test]
#[ignore = "subprocess fixture for egress probes from a cgroup of their own"]
fn egress_probe_process_fixture() {
    let Some(cgroup) = std::env::var_os(EGRESS_PROBE_CGROUP) else {
        return;
    };
    std::fs::write(
        PathBuf::from(cgroup).join("cgroup.procs"),
        std::process::id().to_string(),
    )
    .unwrap();
    let address: SocketAddr = std::env::var(EGRESS_PROBE_ADDRESS)
        .unwrap()
        .parse()
        .unwrap();
    let result = match std::env::var(EGRESS_PROBE_TRANSPORT).unwrap().as_str() {
        "tcp" => TcpStream::connect_timeout(&address, Duration::from_secs(2)).map(drop),
        "udp" => {
            let local = if address.is_ipv4() {
                "127.0.0.1:0"
            } else {
                "[::1]:0"
            };
            std::net::UdpSocket::bind(local)
                .and_then(|socket| socket.send_to(&[1], address))
                .map(drop)
        }
        other => panic!("unknown egress probe transport {other:?}"),
    };
    let verdict = match result {
        Ok(()) => "ok".to_string(),
        Err(error) => format!("{:?}: {error}", error.kind()),
    };
    // A leading newline keeps the verdict off libtest's `test ... ` line.
    println!("\n{EGRESS_PROBE_VERDICT}{verdict}");
}

impl Drop for ProbeCgroup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.path);
    }
}

/// Connect to `address` from the runner's cgroup, where this process and every
/// other test process started. An egress test's deny policy must never reach
/// it, or a test that happens to overlap one fails with a spurious EPERM
/// (#919).
fn assert_runner_cgroup_unrestricted(address: SocketAddr) {
    let result = TcpStream::connect_timeout(&address, Duration::from_secs(2));
    assert!(
        result.is_ok(),
        "a process in the runner's cgroup was held to this test's egress policy: {result:?}"
    );
}

/// A probe the connect hooks refused: `EPERM`, not a missing listener.
fn denied(result: &Result<(), String>) -> bool {
    result
        .as_ref()
        .is_err_and(|error| error.contains("not permitted"))
}

/// Put `probe` in `namespace` and write `entries` the way the agent's
/// reconcile does. Returns the written keys.
fn isolate_probe(
    ebpf: &mut OnionEbpf,
    probe: &ProbeCgroup,
    namespace: &str,
    entries: &std::collections::BTreeMap<
        reliaburger::onion::types::DestinationKey,
        reliaburger::onion::types::DestinationValue,
    >,
) -> std::collections::HashSet<reliaburger::onion::types::DestinationKey> {
    use reliaburger::sesame::firewall;
    firewall::write_cgroup_namespace_entry(
        &mut ebpf.bpf,
        probe.id,
        reliaburger::onion::identity::KernelIdentity::of_namespace(namespace),
    )
    .unwrap();
    let mut keys = std::collections::HashSet::new();
    firewall::reconcile_destination_map(&mut ebpf.bpf, entries, &mut keys, &mut Default::default())
        .unwrap();
    keys
}

/// Undo [`isolate_probe`], so a reused cgroup id inherits nothing.
fn release_probe(
    ebpf: &mut OnionEbpf,
    probe: &ProbeCgroup,
    mut keys: std::collections::HashSet<reliaburger::onion::types::DestinationKey>,
) {
    use reliaburger::sesame::firewall;
    firewall::reconcile_destination_map(
        &mut ebpf.bpf,
        &Default::default(),
        &mut keys,
        &mut Default::default(),
    )
    .unwrap();
    firewall::delete_cgroup_firewall_state(&mut ebpf.bpf, probe.id).unwrap();
}

/// D3-B: a backend's real container address and port belongs to its
/// namespace exactly as its VIP does. Before #677, dialling the address
/// `relish resolve` prints walked straight past the namespace check; so did
/// any other port of a container address.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn cross_namespace_connect_to_container_ip_is_denied() {
    use reliaburger::sesame::firewall::{LocalWorkload, destination_entries};
    let mut ebpf = load_ebpf();
    let probe = ProbeCgroup::new("container-ip");
    let (_backend, backend) = private_listener(71);
    let (_other_port, other_port) = private_listener(71);
    let SocketAddr::V4(backend_v4) = backend else {
        unreachable!()
    };
    let mut services = ServiceMap::new();
    let id = ServiceId::new("backend-ns", "db");
    services.register(&id, backend.port(), None).unwrap();
    services
        .add_backend(
            &id,
            BackendInstance {
                instance_id: "backend-ns__db-0".into(),
                node_ip: *backend_v4.ip(),
                host_port: backend.port(),
                healthy: true,
                local: true,
            },
        )
        .unwrap();
    let entry = services.resolve(&id).unwrap().clone();
    let entries = destination_entries(
        std::slice::from_ref(&entry),
        &Default::default(),
        &[LocalWorkload {
            address: *backend_v4.ip(),
            namespace: "backend-ns".into(),
            name: "db".into(),
            identity: entry.app_identity(),
        }],
    );

    let keys = isolate_probe(&mut ebpf, &probe, "frontend-ns", &entries);
    let to_backend = probe.connect(backend);
    let to_other_port = probe.connect(other_port);
    // The same namespace reaches both.
    reliaburger::sesame::firewall::write_cgroup_namespace_entry(
        &mut ebpf.bpf,
        probe.id,
        reliaburger::onion::identity::KernelIdentity::of_namespace("backend-ns"),
    )
    .unwrap();
    let same_namespace = probe.connect(backend);
    release_probe(&mut ebpf, &probe, keys);
    ebpf.detach().unwrap();

    assert!(denied(&to_backend), "real backend address: {to_backend:?}");
    assert!(
        denied(&to_other_port),
        "another port of the container address: {to_other_port:?}"
    );
    assert!(same_namespace.is_ok(), "same namespace: {same_namespace:?}");
    assert_ne!(
        reliaburger::onion::identity::KernelIdentity::of_destination("backend-ns", "db"),
        entry.app_identity()
    );
}

/// D3-B: a published host port on any node is the DNAT target another
/// node's workload dials, so the cluster catalogue's node address and host
/// port belong to the service's namespace too. One kernel can't host two
/// Buns, so this test is the cross-node case: the catalogue names a remote
/// node at a loopback address of its own.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn cross_namespace_connect_to_node_host_port_is_denied() {
    use reliaburger::onion::catalog::{CatalogBackend, CatalogService, EndpointCatalog};
    let mut ebpf = load_ebpf();
    let probe = ProbeCgroup::new("host-port");
    let (_published, published) = private_listener(72);
    let SocketAddr::V4(published_v4) = published else {
        unreachable!()
    };
    let mut catalog = EndpointCatalog::new();
    catalog.services.insert(
        ServiceId::new("payments", "ledger").qualified(),
        CatalogService {
            vip: VirtualIP::from_service_id(&ServiceId::new("payments", "ledger")),
            port: 8080,
            backends: vec![CatalogBackend {
                execution: None,
                node_id: "node-b".into(),
                node_ip: *published_v4.ip(),
                host_port: published.port(),
                healthy: true,
            }],
            allow_from: None,
        },
    );
    let entries = reliaburger::sesame::firewall::destination_entries(&[], &catalog, &[]);

    let keys = isolate_probe(&mut ebpf, &probe, "tenant-b", &entries);
    let cross = probe.connect(published);
    reliaburger::sesame::firewall::write_cgroup_namespace_entry(
        &mut ebpf.bpf,
        probe.id,
        reliaburger::onion::identity::KernelIdentity::of_namespace("payments"),
    )
    .unwrap();
    let same = probe.connect(published);
    release_probe(&mut ebpf, &probe, keys);
    ebpf.detach().unwrap();

    assert!(
        denied(&cross),
        "published host port across namespaces: {cross:?}"
    );
    assert!(same.is_ok(), "published host port in-namespace: {same:?}");
}

/// D4: `allow_from` opens a cross-namespace path, and the grant for a
/// service covers its real address as well as its VIP.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn allow_from_opens_the_real_address_path_too() {
    use reliaburger::sesame::firewall;
    use std::collections::HashMap;
    let mut ebpf = load_ebpf();
    let probe = ProbeCgroup::new("allow-from");
    let (_granted, granted) = private_listener(73);
    let (_private, private) = private_listener(74);
    let mut services = ServiceMap::new();
    for (namespace, address, allow) in [
        ("permitted", granted, vec!["frontend/client".to_string()]),
        ("private", private, Vec::new()),
    ] {
        let SocketAddr::V4(v4) = address else {
            unreachable!()
        };
        let id = ServiceId::new(namespace, "database");
        services.register(&id, address.port(), Some(allow)).unwrap();
        services
            .add_backend(
                &id,
                BackendInstance {
                    instance_id: format!("{namespace}__database-0"),
                    node_ip: *v4.ip(),
                    host_port: address.port(),
                    healthy: true,
                    local: true,
                },
            )
            .unwrap();
        let entry = services.resolve(&id).unwrap();
        BpfServiceMap::new()
            .update_backends_bpf(&mut ebpf, entry.vip, entry.port, entry)
            .unwrap();
    }
    let entries: Vec<_> = services.resolve_all().into_iter().cloned().collect();
    let destinations = firewall::destination_entries(&entries, &Default::default(), &[]);
    let keys = isolate_probe(&mut ebpf, &probe, "frontend", &destinations);
    let sources = HashMap::from([(("frontend".into(), "client".into()), vec![probe.id])]);
    for (key, value) in
        firewall::rules_to_bpf_entries(&firewall::resolve_firewall_rules(&entries, &sources))
    {
        firewall::write_firewall_entry(&mut ebpf.bpf, key, value).unwrap();
    }
    let permitted = services
        .resolve(&ServiceId::new("permitted", "database"))
        .unwrap()
        .clone();
    let real = probe.connect(granted);
    let vip = probe.connect(SocketAddr::new(permitted.vip.0.into(), permitted.port));
    let refused = probe.connect(private);
    release_probe(&mut ebpf, &probe, keys);
    for entry in &entries {
        BpfServiceMap::new()
            .remove_backends_bpf(&mut ebpf, entry.vip, entry.port)
            .unwrap();
    }
    ebpf.detach().unwrap();

    assert!(real.is_ok(), "granted real address: {real:?}");
    assert!(vip.is_ok(), "granted VIP: {vip:?}");
    assert!(denied(&refused), "ungranted real address: {refused:?}");
}

/// An `exec`/`script` workload starts inside its own workload cgroup, which
/// the agent binds to the workload's namespace before start, so a host
/// command is held to namespace isolation like a container.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn exec_workload_is_held_to_its_namespace() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::config::Config;
    use reliaburger::grill::port::PortAllocator;
    use reliaburger::grill::process::ProcessGrill;
    use reliaburger::onion::types::{DestinationKey, DestinationValue};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let (_foreign, foreign) = private_listener(75);
    let (_own, own) = private_listener(76);
    let SocketAddr::V4(foreign_v4) = foreign else {
        unreachable!()
    };
    let SocketAddr::V4(own_v4) = own else {
        unreachable!()
    };
    let foreign_key = DestinationKey::new(*foreign_v4.ip(), foreign.port());
    let own_key = DestinationKey::new(*own_v4.ip(), own.port());
    {
        let mut e = ebpf.lock().await;
        for (key, namespace) in [(foreign_key, "vault"), (own_key, "tenant")] {
            reliaburger::sesame::firewall::write_destination_entry(
                &mut e.bpf,
                key,
                DestinationValue::owned(
                    reliaburger::onion::identity::KernelIdentity::of_destination(namespace, "x"),
                    reliaburger::onion::identity::KernelIdentity::of_namespace(namespace),
                ),
            )
            .unwrap();
        }
    }

    let root = tempfile::tempdir().unwrap();
    let results = root.path().join("results");
    let volumes = TestVolumes::new();
    let name = root_app_name("hostcmd", volumes.path());
    let _cgroups = AppCgroups::new("tenant", &name);
    let grill =
        ProcessGrill::with_owner(root.path().join("owners"), env!("CARGO_BIN_EXE_bun").into());
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let mut agent = test_agent(
        grill,
        PortAllocator::new(42600, 42700),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    agent.set_process_config(
        reliaburger::config::process_workloads::ProcessWorkloadsConfig {
            allowed_binaries: vec!["/bin/bash".into()],
            mount_isolation: false,
        },
    );
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let agent_task = tokio::spawn(async move { agent.run().await });
    let _tasks = TestTasks::new(shutdown.clone(), vec![agent_task]);

    let probe = |address: SocketAddr, label: &str| {
        format!(
            "(exec 3<>/dev/tcp/{}/{}) 2>/dev/null && echo {label}=reached >> {path} || echo {label}=refused >> {path}",
            address.ip(),
            address.port(),
            path = results.display()
        )
    };
    // A host app the agent deploys itself (jobs run as task arrays). It
    // probes, then idles until the test stops it.
    let script = format!(
        "{}; {}; exec sleep 300",
        probe(foreign, "foreign"),
        probe(own, "own")
    );
    let config = Config::parse(&format!(
        r#"
        [app.{name}]
        namespace = "tenant"
        exec = "/bin/bash"
        command = ["-c", {script:?}]
    "#
    ))
    .unwrap();
    let (events, mut event_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    while let Some(event) = event_rx.recv().await {
        assert!(
            !matches!(event, reliaburger::bun::agent::ApplyEvent::Error { .. }),
            "host workload deploy failed: {event:?}"
        );
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let outcome = loop {
        let text = std::fs::read_to_string(&results).unwrap_or_default();
        if text.lines().count() >= 2 || tokio::time::Instant::now() > deadline {
            break text;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    // Stop the app before the agent, so no owned process outlives the test.
    let (reply, stopped) = tokio::sync::oneshot::channel();
    cmd_tx
        .send(AgentCommand::Stop {
            app_name: name.clone(),
            namespace: "tenant".into(),
            response: reply,
        })
        .await
        .unwrap();
    stopped.await.unwrap().unwrap();
    shutdown.cancel();
    {
        let mut e = ebpf.lock().await;
        for key in [foreign_key, own_key] {
            reliaburger::sesame::firewall::delete_destination_entry(&mut e.bpf, key).unwrap();
        }
    }
    assert!(
        outcome.contains("foreign=refused"),
        "a host command reached another namespace: {outcome:?}"
    );
    assert!(
        outcome.contains("own=reached"),
        "a host command lost its own namespace: {outcome:?}"
    );
}

/// Kills whatever still runs in an app's first instance cgroup when the
/// test ends, pass or fail, before [`AppCgroups`] removes the directories.
struct KillInstanceCgroup(std::path::PathBuf);

impl Drop for KillInstanceCgroup {
    fn drop(&mut self) {
        let _ = std::fs::write(self.0.join("cgroup.kill"), "1");
        for _ in 0..200 {
            let populated = std::fs::read_to_string(self.0.join("cgroup.procs"))
                .is_ok_and(|members| !members.trim().is_empty());
            if !populated {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// #3202: a host app on a rootful cgroup v2 node with eBPF runs in its own
/// cgroup, which the agent binds to its namespace before start. A Bun
/// restart then refused that binding, because the process runtime reported
/// no workload cgroup to match it ("original runtime cgroup identity is
/// unavailable"): adoption killed the app and Bun exited. The V02 soak hit
/// it on every Bun restart of the node running its controller lane. This
/// runs the runtime pair production runs, with a real owned host process:
/// the restarted agent adopts the app and its process lives on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_restarted_agent_adopts_a_live_host_app_bound_to_its_namespace() {
    use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
    use reliaburger::config::Config;
    use reliaburger::grill::mixed::MixedGrill;
    use reliaburger::grill::mock::MockGrill;
    use reliaburger::grill::port::PortAllocator;
    use reliaburger::grill::process::ProcessGrill;
    use reliaburger::grill::records::RuntimeKind;
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let root = tempfile::tempdir().unwrap();
    let instances = root.path().join("instances");
    std::fs::create_dir(&instances).unwrap();
    let volumes = TestVolumes::new();
    let name = root_app_name("hostrestart", volumes.path());
    let _cgroups = AppCgroups::new("default", &name);
    let _workload =
        KillInstanceCgroup(reliaburger::grill::cgroup::cgroup_path("default", &name, 0));
    // The pair `bun` builds on a rootful node: runc for images, the owned
    // process runtime for host apps, and the routes between them.
    let runtime = || async {
        let image = MockGrill::new();
        image.set_runtime_kind(RuntimeKind::Runc);
        image.set_launch_inventory(vec![]).await;
        MixedGrill::new(
            image,
            ProcessGrill::with_owner(instances.clone(), env!("CARGO_BIN_EXE_bun").into()),
            instances.join("runtime-routes"),
        )
    };
    let (commands, receiver) = mpsc::channel(64);
    let mut agent = test_agent(
        runtime().await,
        PortAllocator::new(43600, 43700),
        receiver,
        CancellationToken::new(),
        volumes.path(),
    );
    agent.set_records_dir(instances.clone());
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let task = tokio::spawn(async move { agent.run().await });

    let pid_file = root.path().join("pid");
    let config = Config::parse(&format!(
        "[app.{name}]\nscript = \"echo $$ > {}; exec sleep 600\"\n",
        pid_file.display()
    ))
    .unwrap();
    let (events, mut results) = mpsc::channel(64);
    commands
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    while let Some(event) = results.recv().await {
        assert!(!matches!(event, ApplyEvent::Error { .. }), "{event:?}");
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let pid: i32 = loop {
        let text = std::fs::read_to_string(&pid_file).unwrap_or_default();
        if text.ends_with('\n') {
            break text.trim().parse().unwrap();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the host app never started"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let alive = |pid: i32| nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
    // The binding adoption has to match was recorded.
    let bound = instances.join("egress-owners.checkpoint").exists();

    // Bun goes away without stopping its workloads, as a crash, a SIGKILL
    // or an in-place upgrade leaves them.
    task.abort();
    let _ = task.await;
    let shutdown = CancellationToken::new();
    let (commands, receiver) = mpsc::channel(64);
    let mut restored = test_agent(
        runtime().await,
        PortAllocator::new(43600, 43700),
        receiver,
        shutdown.clone(),
        volumes.path(),
    );
    restored.set_records_dir(instances.clone());
    restored.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let adopted = restored.adopt_recorded_instances().await;
    let survived = alive(pid);

    // Stop the app through the restored agent, so no owned process
    // outlives the test.
    let task = tokio::spawn(async move { restored.run().await });
    let _tasks = TestTasks::new(shutdown.clone(), vec![task]);
    let (response, stopped) = tokio::sync::oneshot::channel();
    commands
        .send(AgentCommand::Stop {
            app_name: name.clone(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(30), stopped).await;
    shutdown.cancel();

    assert!(bound, "the host app's namespace binding was never recorded");
    assert_eq!(
        adopted.map_err(|error| error.to_string()),
        Ok(1),
        "the restarted agent refused the live host app"
    );
    assert!(survived, "adoption killed the host app");
}

/// #1426: a sidecar runs in a cgroup of its own, beside its app's. The agent
/// binds it to the app's namespace and grants it the app's `allow_from`, so
/// a sidecar is refused another namespace, and reaches what its app may.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_sidecar_is_held_to_its_apps_namespace() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::config::Config;
    use reliaburger::grill::mock::MockGrill;
    use reliaburger::grill::port::PortAllocator;
    use reliaburger::onion::types::{DestinationKey, DestinationValue};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let volumes = TestVolumes::new();
    let web = root_app_name("sidecarweb", volumes.path());
    let db = root_app_name("sidecardb", volumes.path());
    let _web_cgroups = AppCgroups::new("tenant-a", &web);
    let _db_cgroups = AppCgroups::new("tenant-b", &db);

    // `db` in tenant-b grants tenant-a's `web`; `vault` grants nobody. Their
    // real addresses are written as tenant-b and vault destinations.
    let mut services = ServiceMap::new();
    let db_id = ServiceId::new("tenant-b", &db);
    services
        .register(&db_id, 8080, Some(vec![format!("tenant-a/{web}")]))
        .unwrap();
    let db_identity = services.resolve(&db_id).unwrap().app_identity();
    let (_granted, granted) = private_listener(78);
    let (_foreign, foreign) = private_listener(79);
    let key_of = |address: SocketAddr| {
        let SocketAddr::V4(v4) = address else {
            unreachable!()
        };
        DestinationKey::new(*v4.ip(), address.port())
    };
    let destinations = [
        (key_of(granted), db_identity, "tenant-b"),
        (
            key_of(foreign),
            reliaburger::onion::identity::KernelIdentity::of_destination("vault", "x"),
            "vault",
        ),
    ];
    {
        let mut e = ebpf.lock().await;
        for (key, app, namespace) in destinations {
            reliaburger::sesame::firewall::write_destination_entry(
                &mut e.bpf,
                key,
                DestinationValue::owned(
                    app,
                    reliaburger::onion::identity::KernelIdentity::of_namespace(namespace),
                ),
            )
            .unwrap();
        }
    }

    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(42700, 42800),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let agent_task = tokio::spawn(async move { agent.run().await });
    let _tasks = TestTasks::new(shutdown.clone(), vec![agent_task]);

    let config = Config::parse(&format!(
        r#"
        [app.{web}]
        namespace = "tenant-a"
        image = "mock:image"
        command = ["sleep", "600"]

        [[app.{web}.sidecar]]
        name = "proxy"

        [app.{db}]
        namespace = "tenant-b"
        image = "mock:image"
        port = 8080

        [app.{db}.firewall]
        allow_from = ["tenant-a/{web}"]
    "#
    ))
    .unwrap();
    let (events, mut event_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    while let Some(event) = event_rx.recv().await {
        assert!(
            !matches!(event, reliaburger::bun::agent::ApplyEvent::Error { .. }),
            "sidecar deploy failed: {event:?}"
        );
    }

    // The mock runtime runs nothing, so the sidecar's cgroup is made here,
    // where the runtime would put it; a probe then connects from inside it.
    let sidecar = grill
        .calls()
        .into_iter()
        .find(|(op, id)| op == "create" && id.0.ends_with("__sidecar-proxy"))
        .map(|(_, id)| id)
        .expect("the agent never created the sidecar");
    let path = grill
        .created_spec(&sidecar)
        .and_then(|spec| spec.linux.host_cgroup_path())
        .expect("the sidecar has no cgroup path");
    std::fs::create_dir_all(&path).unwrap();
    let probe = ProbeCgroup::at(path);

    // The agent binds it on a later tick.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let bound = loop {
        let keys = {
            let mut e = ebpf.lock().await;
            reliaburger::sesame::firewall::list_cgroup_namespace_keys(&mut e.bpf).unwrap()
        };
        if keys.contains(&probe.id) || tokio::time::Instant::now() > deadline {
            break keys.contains(&probe.id);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let refused = probe.connect(foreign);
    let reached = probe.connect(granted);

    let (reply, stopped) = tokio::sync::oneshot::channel();
    cmd_tx
        .send(AgentCommand::Stop {
            app_name: web.clone(),
            namespace: "tenant-a".into(),
            response: reply,
        })
        .await
        .unwrap();
    stopped.await.unwrap().unwrap();
    shutdown.cancel();
    {
        let mut e = ebpf.lock().await;
        for (key, _, _) in destinations {
            reliaburger::sesame::firewall::delete_destination_entry(&mut e.bpf, key).unwrap();
        }
        reliaburger::sesame::firewall::delete_cgroup_firewall_state(&mut e.bpf, probe.id).ok();
    }

    assert!(
        denied(&refused),
        "a sidecar reached another namespace: {refused:?}"
    );
    assert!(
        bound,
        "the sidecar's cgroup was never bound to its namespace"
    );
    assert!(
        reached.is_ok(),
        "a sidecar lost its app's allow_from grant: {reached:?}"
    );
}

/// #1315: a sidecar runs in a cgroup of its own, so its app's egress
/// allowlist must bind that cgroup too. The agent makes the sidecar's
/// cgroup and programs the allowlist on it before the sidecar is created,
/// and lifts it when the app stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_sidecar_is_held_to_its_apps_egress_allowlist() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::config::Config;
    use reliaburger::grill::mock::MockGrill;
    use reliaburger::grill::port::PortAllocator;
    use reliaburger::grill::{ContainerState, InstanceId};
    use reliaburger::sesame::egress;
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let volumes = TestVolumes::new();
    let web = root_app_name("sidecaregress", volumes.path());
    let _web_cgroups = AppCgroups::new("default", &web);
    let (_listed, listed) = private_listener(82);
    let (_unlisted, unlisted) = private_listener(83);

    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(42700, 42800),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let agent_task = tokio::spawn(async move { agent.run().await });
    let _tasks = TestTasks::new(shutdown.clone(), vec![agent_task]);

    let config = Config::parse(&format!(
        r#"
        [app.{web}]
        image = "mock:image"
        command = ["sleep", "600"]

        stop_grace = "4s"

        [app.{web}.egress]
        allow = ["{listed}"]

        [[app.{web}.sidecar]]
        name = "proxy"
        stop_grace = "4s"
    "#
    ))
    .unwrap();
    let (events, mut event_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    while let Some(event) = event_rx.recv().await {
        assert!(
            !matches!(event, reliaburger::bun::agent::ApplyEvent::Error { .. }),
            "sidecar deploy failed: {event:?}"
        );
    }

    // The mock runtime runs nothing, but the agent made the sidecar's
    // cgroup itself, where runc would start it; a probe connects from it.
    let sidecar = grill
        .calls()
        .into_iter()
        .find(|(op, id)| op == "create" && id.0.ends_with("__sidecar-proxy"))
        .map(|(_, id)| id)
        .expect("the agent never created the sidecar");
    let path = grill
        .created_spec(&sidecar)
        .and_then(|spec| spec.linux.host_cgroup_path())
        .expect("the sidecar has no cgroup path");
    assert!(
        path.exists(),
        "the agent didn't make the sidecar's cgroup before creating it"
    );
    let probe = ProbeCgroup::at(path);
    let enforced_at_start = {
        let mut e = ebpf.lock().await;
        egress::list_enforced_cgroups(&mut e.bpf)
            .unwrap()
            .contains(&probe.id)
    };
    let reached = probe.connect(listed);
    let refused = probe.connect(unlisted);

    // #1315 (review): both ignore their signals, so the app stops over its
    // 4 s grace, then the sidecar over its own 4 s. Throughout, the sidecar
    // still runs, and its allowlist must hold.
    let parent = InstanceId(sidecar.0.split("__sidecar-").next().unwrap().to_string());
    grill.set_ignore_stop(true);
    grill.set_state(&parent, ContainerState::Running);
    grill.set_state(&sidecar, ContainerState::Running);
    let (reply, stopped) = tokio::sync::oneshot::channel();
    cmd_tx
        .send(AgentCommand::Stop {
            app_name: web.clone(),
            namespace: "default".into(),
            response: reply,
        })
        .await
        .unwrap();
    let mut while_stopping = Vec::new();
    for wait in [3, 3] {
        tokio::time::sleep(Duration::from_secs(wait)).await;
        let enforced = {
            let mut e = ebpf.lock().await;
            egress::list_enforced_cgroups(&mut e.bpf)
                .unwrap()
                .contains(&probe.id)
        };
        while_stopping.push((enforced, probe.connect(unlisted)));
    }
    stopped.await.unwrap().unwrap();
    let enforced_after_stop = {
        let mut e = ebpf.lock().await;
        egress::list_enforced_cgroups(&mut e.bpf)
            .unwrap()
            .contains(&probe.id)
    };
    shutdown.cancel();
    {
        let mut e = ebpf.lock().await;
        egress::delete_cgroup_egress_state(&mut e.bpf, probe.id).ok();
        reliaburger::sesame::firewall::delete_cgroup_firewall_state(&mut e.bpf, probe.id).ok();
    }

    assert!(
        enforced_at_start,
        "the sidecar's cgroup wasn't held to the allowlist when it was created"
    );
    assert!(
        reached.is_ok(),
        "a sidecar couldn't reach what its app's allowlist lists: {reached:?}"
    );
    assert!(
        denied(&refused),
        "a sidecar reached what its app's allowlist doesn't list: {refused:?}"
    );
    assert!(
        !enforced_after_stop,
        "the sidecar's allowlist outlived its app"
    );
    for (moment, (enforced, attempt)) in ["app stopping", "sidecar stopping"]
        .iter()
        .zip(&while_stopping)
    {
        assert!(
            *enforced && denied(attempt),
            "the sidecar ran without its allowlist while {moment}: {attempt:?}"
        );
    }
}

/// An agent on the mock runtime with the real eBPF programs loaded, and
/// `config` deployed: its command sender, its shutdown and the runtime.
async fn sidecar_agent(
    ebpf: &std::sync::Arc<tokio::sync::Mutex<OnionEbpf>>,
    volumes: &std::path::Path,
    honours_cgroup_path: bool,
    config: reliaburger::config::Config,
) -> (
    tokio::sync::mpsc::Sender<reliaburger::bun::agent::AgentCommand>,
    CancellationToken,
    reliaburger::grill::mock::MockGrill,
    TestTasks,
) {
    use reliaburger::bun::agent::AgentCommand;
    let grill = reliaburger::grill::mock::MockGrill::new();
    grill.set_honours_cgroup_path(honours_cgroup_path);
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let mut agent = test_agent(
        grill.clone(),
        reliaburger::grill::port::PortAllocator::new(42700, 42800),
        cmd_rx,
        shutdown.clone(),
        volumes,
    );
    agent.set_onion_ebpf(std::sync::Arc::clone(ebpf)).await;
    let agent_task = tokio::spawn(async move { agent.run().await });
    let tasks = TestTasks::new(shutdown.clone(), vec![agent_task]);
    let (events, mut event_rx) = tokio::sync::mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    while let Some(event) = event_rx.recv().await {
        assert!(
            !matches!(event, reliaburger::bun::agent::ApplyEvent::Error { .. }),
            "sidecar deploy failed: {event:?}"
        );
    }
    (cmd_tx, shutdown, grill, tasks)
}

/// The id and cgroup path of the sidecar named `name` the agent created.
fn created_sidecar(
    grill: &reliaburger::grill::mock::MockGrill,
    name: &str,
) -> (reliaburger::grill::InstanceId, PathBuf) {
    let sidecar = grill
        .calls()
        .into_iter()
        .rev()
        .find(|(op, id)| op == "create" && id.0.ends_with(&format!("__sidecar-{name}")))
        .map(|(_, id)| id)
        .expect("the agent never created the sidecar");
    let path = grill
        .created_spec(&sidecar)
        .and_then(|spec| spec.linux.host_cgroup_path())
        .expect("the sidecar has no cgroup path");
    (sidecar, path)
}

/// #1315 (review): a sidecar restarted alone gets a new cgroup, as runc
/// gives a new container one, and its app's allowlist binds the new cgroup
/// before the restart creates the sidecar in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_sidecar_restarted_alone_is_held_to_the_allowlist_in_its_new_cgroup() {
    use reliaburger::grill::ContainerState;
    use reliaburger::sesame::egress;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let volumes = TestVolumes::new();
    let web = root_app_name("sidecarrestart", volumes.path());
    let _cgroups = AppCgroups::new("default", &web);
    let config = reliaburger::config::Config::parse(&format!(
        r#"
        [app.{web}]
        image = "mock:image"
        command = ["sleep", "600"]
        [app.{web}.egress]
        allow = ["203.0.113.9:443"]
        [[app.{web}.sidecar]]
        name = "proxy"
    "#
    ))
    .unwrap();
    let (_commands, shutdown, grill, _tasks) =
        sidecar_agent(&ebpf, volumes.path(), true, config).await;
    let (sidecar, path) = created_sidecar(&grill, "proxy");
    let first = egress::cgroup_id_of_path(&path).unwrap();

    // It crashes: runc deletes its cgroup with it.
    std::fs::remove_dir(&path).unwrap();
    grill.set_state(&sidecar, ContainerState::Stopped);
    // The restart makes the new cgroup, checkpoints it as the app's and
    // binds the allowlist to it, and only then creates the sidecar. The new
    // cgroup alone is no sign the restart got that far: on a loaded host
    // the checkpoint and the bind can outlast many polls (#3135). So wait
    // for the restart's create, which comes last.
    let creates = || {
        grill
            .calls()
            .iter()
            .filter(|(op, id)| op == "create" && *id == sidecar)
            .count()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while creates() < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    grill.set_state(&sidecar, ContainerState::Running);
    let created_after = creates();
    let second = egress::cgroup_id_of_path(&path).filter(|id| *id != first);
    let enforced = {
        let mut e = ebpf.lock().await;
        egress::list_enforced_cgroups(&mut e.bpf).unwrap()
    };
    shutdown.cancel();
    {
        let mut e = ebpf.lock().await;
        for cgroup in std::iter::once(first).chain(second) {
            egress::delete_cgroup_egress_state(&mut e.bpf, cgroup).ok();
            reliaburger::sesame::firewall::delete_cgroup_firewall_state(&mut e.bpf, cgroup).ok();
        }
    }
    assert!(created_after >= 2, "the sidecar was never restarted");
    let second = second.expect("the restart never made the sidecar a new cgroup");
    assert!(
        enforced.contains(&second),
        "the restarted sidecar's new cgroup isn't held to the allowlist"
    );
}

/// #1315 (review): where the runtime doesn't start a sidecar in the cgroup
/// its spec names (rootless runc), Bun makes and binds no cgroup for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn no_cgroup_is_made_for_a_sidecar_the_runtime_starts_elsewhere() {
    use std::sync::Arc;
    use tokio::sync::Mutex;

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let volumes = TestVolumes::new();
    let web = root_app_name("sidecarelsewhere", volumes.path());
    let _cgroups = AppCgroups::new("default", &web);
    let config = reliaburger::config::Config::parse(&format!(
        r#"
        [app.{web}]
        image = "mock:image"
        command = ["sleep", "600"]
        [[app.{web}.sidecar]]
        name = "proxy"
    "#
    ))
    .unwrap();
    let (_commands, shutdown, grill, _tasks) =
        sidecar_agent(&ebpf, volumes.path(), false, config).await;
    let (_, path) = created_sidecar(&grill, "proxy");
    let made = path.exists();
    shutdown.cancel();
    assert!(!made, "Bun made a cgroup the runtime would never use");
}

/// Whitepaper §10: an allowlist implicitly permits DNS. Every allowlist the
/// agent programs carries the node's resolver on port 53, and the kernel
/// then lets UDP and TCP through to it, and nothing else unlisted.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn egress_allowlist_still_resolves_dns() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::config::Config;
    use reliaburger::grill::mock::MockGrill;
    use reliaburger::grill::port::PortAllocator;
    use reliaburger::sesame::egress::{
        self, exact_v4_key, implicit_destinations, merge_cidr_ports,
    };
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};

    let resolver = Ipv4Addr::new(127, 0, 0, 77);
    let ebpf = Arc::new(Mutex::new(load_ebpf()));

    // The agent programs the resolver into an app's allowlist.
    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let volumes = TestVolumes::new();
    let name = root_app_name("resolving", volumes.path());
    let _cgroups = AppCgroups::new("default", &name);
    let mut agent = test_agent(
        grill,
        PortAllocator::new(42700, 42800),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    agent.set_workload_dns(resolver);
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    tokio::spawn(async move { agent.run().await });
    let config = Config::parse(&format!(
        r#"
        [app.{name}]
        image = "mock:image"
        command = ["sleep", "600"]

        [app.{name}.egress]
        allow = ["203.0.113.9:443"]
    "#
    ))
    .unwrap();
    let (events, mut event_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    while event_rx.recv().await.is_some() {}
    let app_cgroup = egress::cgroup_id_of_path(&reliaburger::grill::cgroup::cgroup_path(
        "default", &name, 0,
    ))
    .unwrap();
    let programmed = {
        let mut e = ebpf.lock().await;
        let allowed = egress::egress_allowed(&mut e.bpf, exact_v4_key(app_cgroup, resolver, 53));
        egress::delete_cgroup_egress_state(&mut e.bpf, app_cgroup).unwrap();
        allowed
    };
    shutdown.cancel();
    assert!(
        programmed.unwrap(),
        "the app's allowlist does not permit its resolver"
    );

    // And the kernel lets both DNS transports through while it denies the
    // rest, for a cgroup holding exactly what the agent programs.
    let _udp_server = std::net::UdpSocket::bind((resolver, 53)).unwrap();
    let _tcp_server = std::net::TcpListener::bind((resolver, 53)).unwrap();
    let (_other, other) = private_listener(77);
    let probe = ProbeCgroup::new("dns");
    let destinations = implicit_destinations(Some(resolver));
    {
        let mut e = ebpf.lock().await;
        egress::set_egress_enforced(&mut e.bpf, probe.id).unwrap();
        egress::write_egress_destinations(
            &mut e.bpf,
            probe.id,
            &destinations,
            &merge_cidr_ports(&destinations).unwrap(),
        )
        .unwrap();
    }
    let udp = probe.open("udp", SocketAddr::from((resolver, 53)));
    let tcp = probe.connect(SocketAddr::from((resolver, 53)));
    let elsewhere = probe.connect(other);
    egress::delete_cgroup_egress_state(&mut ebpf.lock().await.bpf, probe.id).unwrap();
    assert!(udp.is_ok(), "DNS over UDP: {udp:?}");
    assert!(tcp.is_ok(), "DNS over TCP: {tcp:?}");
    assert!(denied(&elsewhere), "unlisted destination: {elsewhere:?}");
}

/// D26: a job's allowlist is programmed on its delegated task's lease before
/// the task starts, and retiring the task lifts it. Every job runs as a task
/// array, so there is no separate agent job path to check.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn job_egress_allowlist_is_enforced() {
    use reliaburger::bun::task_namespace::{DelegatedNetwork, TaskNamespacePolicy};
    use reliaburger::sesame::egress::{self, exact_v4_key};
    use std::sync::Arc;
    use tokio::sync::Mutex;

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let allowed = Ipv4Addr::new(203, 0, 113, 9);

    // A delegated task: its lease programs the task cgroup and lifts it.
    let data = tempfile::tempdir().unwrap();
    let network = Arc::new(DelegatedNetwork::default());
    let policy = TaskNamespacePolicy::recover(ebpf.clone(), data.path(), network.clone(), None)
        .await
        .unwrap();
    let task_name = root_app_name("task", data.path());
    let _task_cgroups = AppCgroups::new("default", &task_name);
    let task_cgroup = reliaburger::grill::cgroup::cgroup_path("default", &task_name, 0);
    let mut lease = policy.acquire("default", &task_cgroup).await.unwrap();
    std::fs::create_dir_all(&task_cgroup).unwrap();
    lease
        .enforce_egress(&task_cgroup, &[format!("{allowed}:443")])
        .await
        .unwrap();
    let task_id = egress::cgroup_id_of_path(&task_cgroup).unwrap();
    let claimed = network.snapshot().await.egress_cgroups.contains(&task_id);
    let (enforced, listed) = {
        let mut e = ebpf.lock().await;
        (
            egress::egress_enforced(&mut e.bpf, task_id).unwrap(),
            egress::egress_allowed(&mut e.bpf, exact_v4_key(task_id, allowed, 443)).unwrap(),
        )
    };
    lease.retired().await;
    let lifted = !egress::egress_enforced(&mut ebpf.lock().await.bpf, task_id).unwrap();
    let released = !network.snapshot().await.egress_cgroups.contains(&task_id);
    drop(policy);
    TaskNamespacePolicy::recover(ebpf.clone(), data.path(), network, None)
        .await
        .unwrap();
    assert!(claimed, "the sweep would scrub an unclaimed task allowlist");
    assert!(enforced && listed, "the task cgroup was not programmed");
    assert!(lifted && released, "retirement left the task's allowlist");
}

/// #737: another namespace's `allow_from` can name a job as its source. A
/// task's cgroup is bound to its run's identity (namespace plus job) before
/// the task starts, and the grant names that identity, so it holds before
/// any task of the job exists. Another job in the same namespace, and an
/// app cgroup that merely shares the job's namespace, stay refused.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn allow_from_can_name_a_delegated_job_as_its_source() {
    use reliaburger::bun::task_namespace::{DelegatedNetwork, TaskNamespacePolicy};
    use reliaburger::sesame::firewall;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let (_listener, vault) = private_listener(77);
    let SocketAddr::V4(vault_v4) = vault else {
        unreachable!()
    };
    let mut services = ServiceMap::new();
    let id = ServiceId::new("vault", "secrets");
    services
        .register(&id, vault.port(), Some(vec!["default/report".to_string()]))
        .unwrap();
    services
        .add_backend(
            &id,
            BackendInstance {
                instance_id: "vault__secrets-0".into(),
                node_ip: *vault_v4.ip(),
                host_port: vault.port(),
                healthy: true,
                local: true,
            },
        )
        .unwrap();
    let entries: Vec<_> = services.resolve_all().into_iter().cloned().collect();
    let destinations: Vec<_> = entries
        .iter()
        .map(firewall::IsolatedDestination::from)
        .collect();
    let grants = firewall::rules_to_bpf_entries(&firewall::resolve_job_source_rules(&destinations));
    let mut destination_keys = std::collections::HashSet::new();
    {
        let mut e = ebpf.lock().await;
        firewall::reconcile_destination_map(
            &mut e.bpf,
            &firewall::destination_entries(&entries, &Default::default(), &[]),
            &mut destination_keys,
            &mut Default::default(),
        )
        .unwrap();
        for (key, value) in &grants {
            firewall::write_firewall_entry(&mut e.bpf, *key, *value).unwrap();
        }
    }

    // Two delegated tasks in "default": one of the named job, one not.
    let data = tempfile::tempdir().unwrap();
    let network = Arc::new(DelegatedNetwork::default());
    let policy = TaskNamespacePolicy::recover(ebpf.clone(), data.path(), network.clone(), None)
        .await
        .unwrap();
    let task_name = root_app_name("source", data.path());
    let _task_cgroups = AppCgroups::new("default", &task_name);
    let mut leases = Vec::new();
    let mut probes = Vec::new();
    for (ordinal, job) in [(0, "report"), (1, "render")] {
        let cgroup = reliaburger::grill::cgroup::cgroup_path("default", &task_name, ordinal);
        let mut lease = policy.acquire("default", &cgroup).await.unwrap();
        std::fs::create_dir_all(&cgroup).unwrap();
        lease.bind_source(&cgroup, job).await.unwrap();
        leases.push(lease);
        probes.push(ProbeCgroup::at(cgroup));
    }
    let bound = {
        let mut e = ebpf.lock().await;
        firewall::read_cgroup_source_entry(&mut e.bpf, probes[0].id).unwrap()
    };
    let named = probes[0].connect(vault);
    let other_job = probes[1].connect(vault);

    // An app cgroup in the same namespace has no run identity to match.
    let app = ProbeCgroup::new("job-source-app");
    let app_keys = isolate_probe(
        &mut *ebpf.lock().await,
        &app,
        "default",
        &Default::default(),
    );
    let app_refused = app.connect(vault);
    release_probe(&mut *ebpf.lock().await, &app, app_keys);

    let mut unbound = Vec::new();
    for (lease, probe) in leases.into_iter().zip(&probes) {
        lease.retired().await;
        let mut e = ebpf.lock().await;
        unbound.push(firewall::read_cgroup_source_entry(&mut e.bpf, probe.id).unwrap());
    }
    {
        let mut e = ebpf.lock().await;
        for (key, _) in &grants {
            firewall::delete_firewall_entry(&mut e.bpf, *key).unwrap();
        }
        firewall::reconcile_destination_map(
            &mut e.bpf,
            &Default::default(),
            &mut destination_keys,
            &mut Default::default(),
        )
        .unwrap();
    }
    drop(probes);
    drop(policy);
    TaskNamespacePolicy::recover(ebpf.clone(), data.path(), network, None)
        .await
        .unwrap();

    assert_eq!(
        bound,
        Some(reliaburger::onion::identity::KernelIdentity::of_source(
            "default", "report"
        )),
        "the task cgroup was not bound to its run's identity"
    );
    assert!(named.is_ok(), "the job allow_from names: {named:?}");
    assert!(
        denied(&other_job),
        "another job in its namespace: {other_job:?}"
    );
    assert!(
        denied(&app_refused),
        "an app in its namespace: {app_refused:?}"
    );
    assert_eq!(unbound, vec![None, None], "retirement left a run identity");
}

/// `guest/ja05bd40a` and `reports/nightly` have one 32-bit number, which was all
/// that a grant held from 0.2.1 to 0.4.3. So a job could be named to fit
/// somebody else's grant.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_job_cant_use_a_grant_that_names_another_job_with_the_same_32_bit_number() {
    use reliaburger::bun::task_namespace::{DelegatedNetwork, TaskNamespacePolicy};
    use reliaburger::sesame::firewall;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let (_listener, vault) = private_listener(78);
    let SocketAddr::V4(vault_v4) = vault else {
        unreachable!()
    };
    let mut services = ServiceMap::new();
    let id = ServiceId::new("vault", "secrets");
    services
        .register(&id, vault.port(), Some(vec!["reports/nightly".to_string()]))
        .unwrap();
    services
        .add_backend(
            &id,
            BackendInstance {
                instance_id: "vault__secrets-0".into(),
                node_ip: *vault_v4.ip(),
                host_port: vault.port(),
                healthy: true,
                local: true,
            },
        )
        .unwrap();
    let entries: Vec<_> = services.resolve_all().into_iter().cloned().collect();
    let destinations: Vec<_> = entries
        .iter()
        .map(firewall::IsolatedDestination::from)
        .collect();
    let grants = firewall::rules_to_bpf_entries(&firewall::resolve_job_source_rules(&destinations));
    let mut destination_keys = std::collections::HashSet::new();
    {
        let mut e = ebpf.lock().await;
        firewall::reconcile_destination_map(
            &mut e.bpf,
            &firewall::destination_entries(&entries, &Default::default(), &[]),
            &mut destination_keys,
            &mut Default::default(),
        )
        .unwrap();
        for (key, value) in &grants {
            firewall::write_firewall_entry(&mut e.bpf, *key, *value).unwrap();
        }
    }

    // Two delegated tasks in "guest", which no `allow_from` names.
    let data = tempfile::tempdir().unwrap();
    let network = Arc::new(DelegatedNetwork::default());
    let policy = TaskNamespacePolicy::recover(ebpf.clone(), data.path(), network.clone(), None)
        .await
        .unwrap();
    let task_name = root_app_name("clash", data.path());
    let _task_cgroups = AppCgroups::new("guest", &task_name);
    let mut leases = Vec::new();
    let mut probes = Vec::new();
    for (ordinal, job) in [(0, "ja05bd40a"), (1, "render")] {
        let cgroup = reliaburger::grill::cgroup::cgroup_path("guest", &task_name, ordinal);
        let mut lease = policy.acquire("guest", &cgroup).await.unwrap();
        std::fs::create_dir_all(&cgroup).unwrap();
        lease.bind_source(&cgroup, job).await.unwrap();
        leases.push(lease);
        probes.push(ProbeCgroup::at(cgroup));
    }
    let clashing = probes[0].connect(vault);
    let other_job = probes[1].connect(vault);

    for lease in leases {
        lease.retired().await;
    }
    {
        let mut e = ebpf.lock().await;
        for (key, _) in &grants {
            firewall::delete_firewall_entry(&mut e.bpf, *key).unwrap();
        }
        firewall::reconcile_destination_map(
            &mut e.bpf,
            &Default::default(),
            &mut destination_keys,
            &mut Default::default(),
        )
        .unwrap();
    }
    drop(probes);
    drop(policy);
    TaskNamespacePolicy::recover(ebpf.clone(), data.path(), network, None)
        .await
        .unwrap();

    assert!(denied(&other_job), "a job with another hash: {other_job:?}");
    assert!(denied(&clashing), "the same old number: {clashing:?}");
}

// ---------------------------------------------------------------------------
// Tier 3: DNS responder
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn dns_responder_resolves_internal_name() {
    assert!(
        ebpf_tests_enabled(),
        "set RELIABURGER_EBPF_TESTS=1 after provisioning eBPF prerequisites"
    );

    let mut map = ServiceMap::new();
    map.register_app("redis", "default", 6379, None).unwrap();
    let (_map_tx, map_rx) = tokio::sync::watch::channel(map);

    let shutdown = CancellationToken::new();

    // Use a high port to avoid needing root for port 53
    let config = reliaburger::onion::dns::DnsConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        upstreams: vec!["192.0.2.1:53".parse().unwrap()],
        upstream_timeout: Duration::from_secs(2),
        source_namespaces: tokio::sync::watch::channel(
            reliaburger::onion::dns::DnsSourceNamespaces::from_bindings([(
                "127.0.0.1".parse().unwrap(),
                "default".into(),
            )]),
        )
        .1,
        ..reliaburger::onion::dns::DnsConfig::default()
    };

    let (_fault_tx, fault_rx) =
        tokio::sync::watch::channel(reliaburger::onion::dns::DnsFaultState::default());
    // Bind before spawning, so the socket is listening before the query goes
    // out, however long the spawned task takes to be scheduled (#2955).
    let responder = reliaburger::onion::dns::BoundDnsResponder::bind(config)
        .await
        .unwrap();
    let address = responder.local_addr().unwrap();
    let shutdown_clone = shutdown.clone();
    tokio::spawn(async move {
        responder.run(map_rx, fault_rx, shutdown_clone).await;
    });

    // Send a DNS query for redis.internal
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let query = build_dns_query("redis.internal");
    socket.send_to(&query, address).await.unwrap();

    // A hang guard: the answer comes from the service map, with no upstream.
    let mut buf = [0u8; 512];
    let (len, _) = tokio::time::timeout(Duration::from_secs(30), socket.recv_from(&mut buf))
        .await
        .expect("DNS response timed out")
        .expect("recv failed");

    let response = &buf[..len];

    // Response should have ANCOUNT=1
    assert_eq!(response[6], 0x00);
    assert_eq!(response[7], 0x01);

    // Last 4 bytes should be the VIP
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", "redis"));
    assert_eq!(&response[len - 4..], &vip.0.octets());

    shutdown.cancel();
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn dns_responder_non_internal_times_out() {
    assert!(
        ebpf_tests_enabled(),
        "set RELIABURGER_EBPF_TESTS=1 after provisioning eBPF prerequisites"
    );

    let (_map_tx, map_rx) = tokio::sync::watch::channel(ServiceMap::new());
    let shutdown = CancellationToken::new();

    // Keep an owned upstream silent. A VM may transparently proxy port 53
    // even for TEST-NET addresses, so an external address cannot prove timeout.
    let upstream = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let config = reliaburger::onion::dns::DnsConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        upstreams: vec![upstream.local_addr().unwrap()],
        upstream_timeout: Duration::from_millis(500),
        source_namespaces: tokio::sync::watch::channel(
            reliaburger::onion::dns::DnsSourceNamespaces::from_bindings([(
                "127.0.0.1".parse().unwrap(),
                "default".into(),
            )]),
        )
        .1,
        ..reliaburger::onion::dns::DnsConfig::default()
    };

    let (_fault_tx, fault_rx) =
        tokio::sync::watch::channel(reliaburger::onion::dns::DnsFaultState::default());
    // Bind before spawning, so the socket is listening before the query goes
    // out, however long the spawned task takes to be scheduled (#2955).
    let responder = reliaburger::onion::dns::BoundDnsResponder::bind(config)
        .await
        .unwrap();
    let address = responder.local_addr().unwrap();
    let shutdown_clone = shutdown.clone();
    tokio::spawn(async move {
        responder.run(map_rx, fault_rx, shutdown_clone).await;
    });

    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let query = build_dns_query("example.com");
    socket.send_to(&query, address).await.unwrap();

    // The SERVFAIL comes once the 500 ms upstream timeout runs out. Silence
    // lasts for ever, so a hang guard far past that still tells them apart.
    let mut buf = [0u8; 512];
    let (len, _) = tokio::time::timeout(Duration::from_secs(30), socket.recv_from(&mut buf))
        .await
        .expect("expected a SERVFAIL response, not silence")
        .expect("recv failed");

    // M8 hardening: an unreachable upstream now yields SERVFAIL
    // (RCODE 2) instead of leaving the client to time out.
    assert_eq!(buf[3] & 0x0F, 2, "expected SERVFAIL for dead upstream");
    assert!(len >= 12);

    shutdown.cancel();
}

// ---------------------------------------------------------------------------
// Tier 2d: IPv6 + CIDR egress (NET7) and kernel-truth sweep (NET8)
// ---------------------------------------------------------------------------

/// NET7: with egress enforcement on, a listed IPv6 destination connects
/// and an unlisted one is denied with EPERM — the connect6 hook, driven
/// from a fresh cgroup of the test's own.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn connect6_denies_unlisted_and_allows_listed_ipv6() {
    use reliaburger::sesame::egress::{self, EGRESS_ALLOW, EgressValue, exact_v6_key};
    use std::net::Ipv6Addr;

    let mut ebpf = load_ebpf();
    assert!(
        ebpf.connect6_attached(),
        "connect6 must attach on the test kernel"
    );

    let allowed = std::net::TcpListener::bind("[::1]:0").unwrap();
    let allowed_port = allowed.local_addr().unwrap().port();
    let unlisted = std::net::TcpListener::bind("[::1]:0").unwrap();
    let denied_port = unlisted.local_addr().unwrap().port();

    let probe = ProbeCgroup::new("egress-connect6");
    let cgroup_id = probe.id;

    egress::write_egress6_entry(
        &mut ebpf.bpf,
        exact_v6_key(cgroup_id, Ipv6Addr::LOCALHOST, allowed_port),
        EgressValue {
            action: EGRESS_ALLOW,
        },
    )
    .expect("write egress6 entry");
    egress::set_egress_enforced(&mut ebpf.bpf, cgroup_id).expect("enable enforcement");
    assert_runner_cgroup_unrestricted(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), denied_port));

    let ok = probe.attempt(
        Transport::Tcp,
        SocketAddr::new(Ipv6Addr::LOCALHOST.into(), allowed_port),
    );
    let blocked = probe.attempt(
        Transport::Tcp,
        SocketAddr::new(Ipv6Addr::LOCALHOST.into(), denied_port),
    );
    let udp_allowed = std::net::UdpSocket::bind("[::1]:0").unwrap();
    let udp_allowed_port = udp_allowed.local_addr().unwrap().port();
    let udp_denied = std::net::UdpSocket::bind("[::1]:0").unwrap();
    let udp_denied_port = udp_denied.local_addr().unwrap().port();
    egress::write_egress6_entry(
        &mut ebpf.bpf,
        exact_v6_key(cgroup_id, Ipv6Addr::LOCALHOST, udp_allowed_port),
        EgressValue {
            action: EGRESS_ALLOW,
        },
    )
    .unwrap();
    let udp_ok = probe.attempt(
        Transport::Udp,
        SocketAddr::new(Ipv6Addr::LOCALHOST.into(), udp_allowed_port),
    );
    let udp_blocked = probe.attempt(
        Transport::Udp,
        SocketAddr::new(Ipv6Addr::LOCALHOST.into(), udp_denied_port),
    );

    egress::delete_cgroup_egress_state(&mut ebpf.bpf, cgroup_id).expect("scrub");
    ebpf.detach().unwrap();

    assert!(ok.is_ok(), "listed IPv6 destination should connect: {ok:?}");
    assert!(
        udp_ok.is_ok(),
        "listed IPv6 UDP destination should send: {udp_ok:?}"
    );
    assert!(
        denied(&blocked),
        "unlisted IPv6 destination should be denied with EPERM, got {blocked:?}"
    );
    assert!(
        denied(&udp_blocked),
        "unlisted IPv6 UDP destination should be denied, got {udp_blocked:?}"
    );
}

/// NET7 regression: a v4-only allowlist used to be a suggestion — any
/// dual-stack workload could bypass it entirely over IPv6. The old
/// behaviour (v6 connect succeeds) must now deny, while the same v4
/// destination stays reachable both natively and as a v4-mapped
/// (::ffff:a.b.c.d) connect through the connect6 hook.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn v4_only_allowlist_no_longer_bypassed_over_ipv6() {
    use reliaburger::sesame::egress::{self, EGRESS_ALLOW, EgressValue, exact_v4_key};
    use std::net::{Ipv6Addr, SocketAddrV6};

    let mut ebpf = load_ebpf();

    // A v4 listener we allow, and a v6 listener we do not.
    let v4_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let v4_port = v4_listener.local_addr().unwrap().port();
    // The v6 port doubles as the unlisted v4-mapped port below, so it must
    // not be the allowed v4 port: [::1] and 127.0.0.1 can share one (#913).
    let (_v6_listener, v6_port) = listener_avoiding_port(Ipv6Addr::LOCALHOST.into(), v4_port);

    let probe = ProbeCgroup::new("egress-v4-only");
    let cgroup_id = probe.id;

    egress::write_egress_entry(
        &mut ebpf.bpf,
        exact_v4_key(cgroup_id, Ipv4Addr::LOCALHOST, v4_port),
        EgressValue {
            action: EGRESS_ALLOW,
        },
    )
    .expect("write egress entry");
    egress::set_egress_enforced(&mut ebpf.bpf, cgroup_id).expect("enable enforcement");
    assert_runner_cgroup_unrestricted(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), v6_port));

    // Native v4: allowed.
    let v4_ok = probe.attempt(
        Transport::Tcp,
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), v4_port),
    );
    // v4-mapped through connect6: same policy, still allowed.
    let mapped = Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x7f00, 0x0001);
    let mapped_ok = probe.attempt(
        Transport::Tcp,
        SocketAddr::V6(SocketAddrV6::new(mapped, v4_port, 0, 0)),
    );
    // Plain IPv6 to an unlisted destination: the old bypass, now denied.
    let v6_blocked = probe.attempt(
        Transport::Tcp,
        SocketAddr::new(Ipv6Addr::LOCALHOST.into(), v6_port),
    );
    // v4-mapped to an unlisted v4 port: denied through connect6 too.
    let mapped_blocked = probe.attempt(
        Transport::Tcp,
        SocketAddr::V6(SocketAddrV6::new(mapped, v6_port, 0, 0)),
    );

    egress::delete_cgroup_egress_state(&mut ebpf.bpf, cgroup_id).expect("scrub");
    ebpf.detach().unwrap();

    assert!(
        v4_ok.is_ok(),
        "listed v4 destination should connect: {v4_ok:?}"
    );
    assert!(
        mapped_ok.is_ok(),
        "listed v4 destination should connect as v4-mapped IPv6: {mapped_ok:?}"
    );
    assert!(
        denied(&v6_blocked),
        "IPv6 must no longer bypass a v4 allowlist, got {v6_blocked:?}"
    );
    assert!(
        denied(&mapped_blocked),
        "unlisted v4-mapped destination should be denied, got {mapped_blocked:?}"
    );
}

/// NET7: CIDR entries are enforced via the LPM trie — an address inside
/// an allowed prefix connects on the listed port and is denied on any
/// other port.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn cidr_egress_allowed_via_lpm_trie() {
    use reliaburger::sesame::egress::{self, EgressDestination, merge_cidr_ports};
    use std::net::IpAddr;

    let mut ebpf = load_ebpf();

    // Two loopback listeners; 127.0.0.0/8 covers both addresses, but only
    // one port is allowed. The kernel picks port 0 per address, so the
    // second listener must be kept off the allowed port explicitly (#913).
    let allowed = std::net::TcpListener::bind("127.0.0.5:0").unwrap();
    let allowed_port = allowed.local_addr().unwrap().port();
    let (_unlisted, denied_port) =
        listener_avoiding_port(Ipv4Addr::new(127, 0, 0, 6).into(), allowed_port);

    let probe = ProbeCgroup::new("egress-cidr");
    let cgroup_id = probe.id;

    let dests = vec![EgressDestination::Cidr {
        network: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 0)),
        prefix_len: 8,
        port: allowed_port,
    }];
    let merged = merge_cidr_ports(&dests).expect("merge");
    egress::write_egress_destinations(&mut ebpf.bpf, cgroup_id, &dests, &merged)
        .expect("program CIDR destinations");
    egress::set_egress_enforced(&mut ebpf.bpf, cgroup_id).expect("enable enforcement");
    assert_runner_cgroup_unrestricted(SocketAddr::new(
        Ipv4Addr::new(127, 0, 0, 6).into(),
        denied_port,
    ));

    let inside_cidr = probe.attempt(
        Transport::Tcp,
        SocketAddr::new(Ipv4Addr::new(127, 0, 0, 5).into(), allowed_port),
    );
    let wrong_port = probe.attempt(
        Transport::Tcp,
        SocketAddr::new(Ipv4Addr::new(127, 0, 0, 6).into(), denied_port),
    );

    egress::delete_cgroup_egress_state(&mut ebpf.bpf, cgroup_id).expect("scrub");
    ebpf.detach().unwrap();

    assert!(
        inside_cidr.is_ok(),
        "address inside the allowed CIDR should connect on the listed port: {inside_cidr:?}"
    );
    assert!(
        denied(&wrong_port),
        "same CIDR on an unlisted port {denied_port} (allowed {allowed_port}) should be denied, \
         got {wrong_port:?}"
    );
}

/// NET8 sweep: kernel egress state for a cgroup with no live instance is
/// planned stale and scrubbed across all four allow maps plus the flag.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn sweep_scrubs_orphaned_cgroup_state() {
    use reliaburger::sesame::egress::{
        self, EgressDestination, merge_cidr_ports, plan_egress_sweep,
    };
    use std::collections::HashSet;
    use std::net::IpAddr;

    let mut ebpf = load_ebpf();

    // A synthetic cgroup id (well outside the real range) with exact v4,
    // exact v6 and CIDR entries, plus the enforcement flag.
    let orphan: u64 = 0xDEAD_BEEF_5EEE_0001;
    let dests = vec![
        EgressDestination::Ip {
            ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            port: 443,
        },
        EgressDestination::Ip {
            ip: "2001:db8::7".parse().unwrap(),
            port: 443,
        },
        EgressDestination::Cidr {
            network: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 0)),
            prefix_len: 8,
            port: 80,
        },
    ];
    let merged = merge_cidr_ports(&dests).unwrap();
    egress::write_egress_destinations(&mut ebpf.bpf, orphan, &dests, &merged)
        .expect("program orphan destinations");
    egress::set_egress_enforced(&mut ebpf.bpf, orphan).expect("enable enforcement");

    let enforced = egress::list_enforced_cgroups(&mut ebpf.bpf).unwrap();
    let entries = egress::list_egress_entry_cgroups(&mut ebpf.bpf).unwrap();
    assert!(enforced.contains(&orphan));
    assert!(entries.contains(&orphan));

    // No live instance expects this cgroup: the plan marks it stale.
    let expected: HashSet<u64> = HashSet::new();
    let plan = plan_egress_sweep(&expected, &enforced, &entries);
    assert!(plan.stale.contains(&orphan), "orphan not planned stale");

    // Scrub, then nothing lingers for a recycled cgroup id.
    egress::delete_cgroup_egress_state(&mut ebpf.bpf, orphan).expect("scrub");
    assert!(
        !egress::list_enforced_cgroups(&mut ebpf.bpf)
            .unwrap()
            .contains(&orphan)
    );
    assert!(
        !egress::list_egress_entry_cgroups(&mut ebpf.bpf)
            .unwrap()
            .contains(&orphan)
    );

    ebpf.detach().unwrap();
}

// ---------------------------------------------------------------------------
// Tier 2e: pre-start programming (create → program → start)
// ---------------------------------------------------------------------------

/// The agent programs egress against the cgroup directory's inode
/// *before* `start`. The mock grill never runs a process (`pid()` is
/// `None`), so the post-start pid path cannot have programmed anything:
/// enforcement being active for the cgroup path proves the pre-start
/// ordering — there is no window in which the workload runs unpoliced.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn egress_programmed_before_start_via_cgroup_path() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::config::Config;
    use reliaburger::grill::mock::MockGrill;
    use reliaburger::grill::port::PortAllocator;
    use reliaburger::sesame::egress::{self, exact_v4_key};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};
    use tokio_util::sync::CancellationToken;

    let ebpf = Arc::new(Mutex::new(load_ebpf()));

    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let volumes = TestVolumes::new();
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(42100, 42400),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    let name = root_app_name("prestart", volumes.path());
    let _cgroups = AppCgroups::new("default", &name);
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let agent_task = tokio::spawn(async move { agent.run().await });

    let config = Config::parse(&format!(
        r#"
        [app.{name}]
        image = "mock:image"
        command = ["sleep", "600"]

        [app.{name}.egress]
        allow = ["203.0.113.9:443"]
    "#
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy {
            config,
            events: ev_tx,
        })
        .await
        .unwrap();
    while let Some(event) = ev_rx.recv().await {
        assert!(
            !matches!(event, reliaburger::bun::agent::ApplyEvent::Error { .. }),
            "pre-start deployment failed: {event:?}"
        );
    }

    // The agent created the cgroup directory and programmed enforcement
    // against its inode before ever calling start.
    let cgroup_dir = reliaburger::grill::cgroup::cgroup_path("default", &name, 0);
    let cgroup_id =
        egress::cgroup_id_of_path(&cgroup_dir).expect("agent should have created the cgroup dir");
    {
        let mut e = ebpf.lock().await;
        assert!(
            egress::egress_enforced(&mut e.bpf, cgroup_id).unwrap(),
            "enforcement flag missing: egress was not programmed pre-start"
        );
        assert!(
            egress::egress_allowed(
                &mut e.bpf,
                exact_v4_key(cgroup_id, Ipv4Addr::new(203, 0, 113, 9), 443)
            )
            .unwrap(),
            "allow entry missing: egress was not programmed pre-start"
        );
    }

    // create must precede start, and both must have happened.
    let calls = grill.calls();
    let create_pos = calls.iter().position(|(op, _)| op == "create");
    let start_pos = calls.iter().position(|(op, _)| op == "start");
    assert!(create_pos.is_some() && start_pos.is_some());
    assert!(create_pos < start_pos);

    // Clean up the kernel state for the synthetic cgroup.
    {
        let mut e = ebpf.lock().await;
        let _ = egress::delete_cgroup_egress_state(&mut e.bpf, cgroup_id);
    }
    shutdown.cancel();
    agent_task.await.unwrap();
}

/// A newly prepared cgroup may reuse an inode whose old map entries survived
/// an unclean exit. Pre-start programming must scrub that whole cgroup policy
/// before opening the destinations requested by the new workload.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn pre_start_programming_scrubs_recycled_cgroup_allows() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::config::Config;
    use reliaburger::grill::mock::MockGrill;
    use reliaburger::grill::port::PortAllocator;
    use reliaburger::sesame::egress::{self, EGRESS_ALLOW, EgressValue, exact_v4_key};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};
    use tokio_util::sync::CancellationToken;

    let ebpf = Arc::new(Mutex::new(load_ebpf()));

    let volumes = TestVolumes::new();
    let name = root_app_name("recycled", volumes.path());
    let _cgroups = AppCgroups::new("default", &name);
    let cgroup_dir = reliaburger::grill::cgroup::cgroup_path("default", &name, 0);
    std::fs::create_dir_all(&cgroup_dir).unwrap();
    let cgroup_id = egress::cgroup_id_of_path(&cgroup_dir).unwrap();
    let stale_key = exact_v4_key(cgroup_id, Ipv4Addr::new(198, 51, 100, 77), 8443);
    {
        let mut e = ebpf.lock().await;
        egress::delete_cgroup_egress_state(&mut e.bpf, cgroup_id).unwrap();
        egress::write_egress_entry(
            &mut e.bpf,
            stale_key,
            EgressValue {
                action: EGRESS_ALLOW,
            },
        )
        .unwrap();
    }

    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let mut agent = test_agent(
        grill,
        PortAllocator::new(42400, 42500),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    tokio::spawn(async move { agent.run().await });

    let config = Config::parse(&format!(
        r#"
        [app.{name}]
        image = "mock:image"
        command = ["sleep", "600"]

        [app.{name}.egress]
        allow = ["203.0.113.9:443"]
    "#
    ))
    .unwrap();
    let (events, mut event_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    while event_rx.recv().await.is_some() {}

    {
        let mut e = ebpf.lock().await;
        assert!(
            !egress::egress_allowed(&mut e.bpf, stale_key).unwrap(),
            "a recycled cgroup retained an allow from its previous owner"
        );
        assert!(
            egress::egress_allowed(
                &mut e.bpf,
                exact_v4_key(cgroup_id, Ipv4Addr::new(203, 0, 113, 9), 443)
            )
            .unwrap()
        );
        egress::delete_cgroup_egress_state(&mut e.bpf, cgroup_id).unwrap();
    }
    shutdown.cancel();
}

/// A live hook is part of the security boundary. If it disappears after
/// deploy, the agent must stop the protected workload rather than leave it
/// running with a decorative allowlist.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn live_egress_hook_loss_stops_protected_workload() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::config::Config;
    use reliaburger::grill::mock::MockGrill;
    use reliaburger::grill::port::PortAllocator;
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};
    use tokio_util::sync::CancellationToken;

    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let volumes = TestVolumes::new();
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(42800, 43100),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    let name = root_app_name("guarded", volumes.path());
    let _cgroups = AppCgroups::new("default", &name);
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let readiness = reliaburger::bun::readiness::ReadinessTracker::new();
    agent.set_readiness_tracker(readiness.clone());
    let owner = tokio::spawn(async move { agent.run().await });

    let config = Config::parse(&format!(
        r#"
        [app.{name}]
        image = "mock:image"
        command = ["sleep", "600"]

        [app.{name}.egress]
        allow = ["203.0.113.9:443"]
    "#
    ))
    .unwrap();
    let (events, mut event_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    while event_rx.recv().await.is_some() {}

    assert!(
        readiness
            .capability_snapshot()
            .await
            .egress
            .can_enforce_allowlist()
    );
    ebpf.lock().await.detach().unwrap();
    // A hang guard: the agent notices on its next sync tick, which a busy
    // host can delay well past a few ticks' worth of seconds (#2955).
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if grill
                .calls()
                .iter()
                .any(|(operation, _)| operation == "stop")
                && !readiness
                    .capability_snapshot()
                    .await
                    .egress
                    .can_enforce_allowlist()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("agent did not stop the workload after hook loss");

    shutdown.cancel();
    owner.await.unwrap();
}

/// Fail closed: a pre-start programming error (here: an allowlist that
/// cannot be represented in the kernel CIDR value) fails the deploy and
/// leaves no running process — the mock grill records a create and a
/// stop, but never a start.
#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn pre_start_programming_error_fails_deploy_with_no_running_process() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::config::Config;
    use reliaburger::grill::mock::MockGrill;
    use reliaburger::grill::port::PortAllocator;
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};
    use tokio_util::sync::CancellationToken;

    let ebpf = Arc::new(Mutex::new(load_ebpf()));

    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let volumes = TestVolumes::new();
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(42500, 42800),
        cmd_rx,
        shutdown.clone(),
        volumes.path(),
    );
    let name = root_app_name("badcidr", volumes.path());
    let _cgroups = AppCgroups::new("default", &name);
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    tokio::spawn(async move { agent.run().await });

    // Nine ports on one CIDR overflows the kernel value (MAX_CIDR_PORTS
    // is 8): a permanent representation error, so the deploy must fail.
    let allow: Vec<String> = (1..=9).map(|p| format!("\"10.0.0.0/8:{p}\"")).collect();
    let config = Config::parse(&format!(
        r#"
        [app.{name}]
        image = "mock:image"
        command = ["sleep", "600"]

        [app.{name}.egress]
        allow = [{allow}]
    "#,
        allow = allow.join(", ")
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    cmd_tx
        .send(AgentCommand::Deploy {
            config,
            events: ev_tx,
        })
        .await
        .unwrap();
    let mut saw_error = false;
    while let Some(event) = ev_rx.recv().await {
        if matches!(event, reliaburger::bun::agent::ApplyEvent::Error { .. }) {
            saw_error = true;
        }
    }
    assert!(saw_error, "deploy should report the pre-start failure");

    let calls = grill.calls();
    assert!(
        calls.iter().any(|(op, _)| op == "create"),
        "container should have been created"
    );
    assert!(
        !calls.iter().any(|(op, _)| op == "start"),
        "fail-closed: the workload must never start, got {calls:?}"
    );
    assert!(
        calls.iter().any(|(op, _)| op == "stop"),
        "the created container should be removed, got {calls:?}"
    );

    shutdown.cancel();
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn build_dns_query(name: &str) -> Vec<u8> {
    let mut packet = Vec::new();

    // Header
    packet.extend_from_slice(&[0x12, 0x34]); // ID
    packet.extend_from_slice(&[0x01, 0x00]); // flags: RD=1
    packet.extend_from_slice(&[0x00, 0x01]); // QDCOUNT=1
    packet.extend_from_slice(&[0x00, 0x00]); // ANCOUNT=0
    packet.extend_from_slice(&[0x00, 0x00]); // NSCOUNT=0
    packet.extend_from_slice(&[0x00, 0x00]); // ARCOUNT=0

    // Question: DNS wire format labels
    for label in name.split('.') {
        packet.push(label.len() as u8);
        packet.extend_from_slice(label.as_bytes());
    }
    packet.push(0x00); // end of name

    // QTYPE=A, QCLASS=IN
    packet.extend_from_slice(&[0x00, 0x01]);
    packet.extend_from_slice(&[0x00, 0x01]);

    packet
}

/// An app name unique to this test root.
///
/// Instance cgroups live at a host-wide path built from the namespace, app
/// and ordinal (`/sys/fs/cgroup/reliaburger/<namespace>/<app>/<ordinal>`). A
/// fixed name shares that path with every earlier run, so a run killed before
/// its cleanup leaves a cgroup (and possibly a workload) for the next run to
/// trip over. Deriving the name from the test's temporary root keeps every
/// run's cgroups, instance ids and records to itself.
fn root_app_name(prefix: &str, root: &std::path::Path) -> String {
    let suffix = root
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    format!("{prefix}-{suffix}")
}

/// Remove the (empty) instance cgroups the agent created for an app.
///
/// Cgroup directories outlive the test's temporary root, so a unique name per
/// run would otherwise leave one set of empty directories behind every run.
/// Best effort: a cgroup that still holds a process refuses removal and stays
/// for the leak to be seen.
fn remove_app_cgroups(namespace: &str, name: &str) {
    fn remove_tree(path: &std::path::Path) {
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    remove_tree(&entry.path());
                }
            }
        }
        match std::fs::remove_dir(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                eprintln!("test cgroup cleanup of {} failed: {error}", path.display());
            }
            _ => {}
        }
    }
    let leaf = reliaburger::grill::cgroup::cgroup_path(namespace, name, 0);
    if let Some(app) = leaf.parent() {
        remove_tree(app);
    }
}

/// Removes an app's instance cgroups when dropped, even if the test panics.
struct AppCgroups {
    namespace: &'static str,
    name: String,
}

impl AppCgroups {
    fn new(namespace: &'static str, name: &str) -> Self {
        Self {
            namespace,
            name: name.to_string(),
        }
    }
}

impl Drop for AppCgroups {
    fn drop(&mut self) {
        remove_app_cgroups(self.namespace, &self.name);
    }
}

/// Unmount and remove every instance identity tmpfs under a volumes directory.
///
/// Only retirement removes an instance's identity mount; shutdown keeps it
/// for the next Bun to adopt, and a refused retirement keeps it with the rest
/// of the owner's state. Tests that kill such runtimes behind the agent's back
/// call this, or the mounts outlive their temporary root.
fn retire_identity_mounts(volumes: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(volumes.join(".identity")) else {
        return;
    };
    for entry in entries {
        reliaburger::sesame::identity::cleanup_identity_dir(&entry.unwrap().path()).unwrap();
    }
}

/// A Bun agent whose volumes live under `volumes`.
///
/// `BunAgent::new` defaults to the host's `/var/lib/reliaburger/volumes`, and
/// every deploy mounts an identity tmpfs there. Tests build agents only
/// through this helper, so none of them can forget to confine it.
fn test_agent<G: reliaburger::grill::Grill + Clone + 'static>(
    grill: G,
    ports: reliaburger::grill::port::PortAllocator,
    commands: tokio::sync::mpsc::Receiver<reliaburger::bun::agent::AgentCommand>,
    shutdown: CancellationToken,
    volumes: &std::path::Path,
) -> reliaburger::bun::agent::BunAgent<G> {
    let mut agent = reliaburger::bun::agent::BunAgent::new(grill, ports, commands, shutdown);
    agent.set_volumes_dir(volumes.to_path_buf());
    // The process runtime runs host workloads only (#914), so ProcessGrill
    // fixtures are `script` apps through `/bin/sh`. A test that needs other
    // binaries replaces this policy.
    agent.set_process_config(
        reliaburger::config::process_workloads::ProcessWorkloadsConfig {
            allowed_binaries: vec!["/bin/sh".into()],
            mount_isolation: false,
        },
    );
    agent
}

/// A temporary volumes directory for a test that has no root of its own.
///
/// Dropping it unmounts the identity tmpfs mounts the agent left behind
/// (shutdown keeps them for adoption) before the directory is removed, even
/// when the test panics.
struct TestVolumes(tempfile::TempDir);

impl TestVolumes {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self) -> &std::path::Path {
        self.0.path()
    }
}

impl Drop for TestVolumes {
    fn drop(&mut self) {
        let Ok(entries) = std::fs::read_dir(self.path().join(".identity")) else {
            return;
        };
        for entry in entries.flatten() {
            if let Err(error) = reliaburger::sesame::identity::cleanup_identity_dir(&entry.path()) {
                eprintln!("test identity cleanup failed: {error}");
            }
        }
    }
}

#[test]
fn every_agent_is_built_with_a_test_volumes_directory() {
    let source = include_str!("ebpf.rs");
    let direct = source.matches(concat!("BunAgent::", "new(")).count();
    assert_eq!(
        direct, 1,
        "construct agents through test_agent, which confines their volumes"
    );
}

// BPF_MAP_FREEZE makes userspace deletion fail while preserving readable
// evidence. Each test owns a fresh, unpinned map destroyed with its loader.
fn freeze_egress_map(ebpf: &OnionEbpf, name: &str) {
    use std::os::fd::{AsFd, AsRawFd};
    let aya::maps::Map::HashMap(map) = ebpf.bpf.map(name).unwrap() else {
        panic!("expected a hash map");
    };
    #[repr(C)]
    struct FreezeAttributes {
        map_fd: u32,
    }
    let attributes = FreezeAttributes {
        map_fd: map.fd().as_fd().as_raw_fd() as u32,
    };
    // Linux uapi bpf_cmd::BPF_MAP_FREEZE = 22; its only input is map_fd.
    // SAFETY: the kernel reads the initialised repr(C) input for the stated
    // length; the borrowed map descriptor remains open throughout the call.
    let result = unsafe {
        nix::libc::syscall(
            nix::libc::SYS_bpf,
            22,
            &attributes,
            std::mem::size_of::<FreezeAttributes>(),
        )
    };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn egress_cleanup_refuses_a_frozen_destination_map_and_keeps_enforcement() {
    use reliaburger::sesame::egress::{self, EGRESS_ALLOW, EgressKey, EgressValue};
    let mut ebpf = load_ebpf();
    let cgroup = 0xDEAD_BEEF_CAFE_6101;
    let key = EgressKey {
        src_cgroup_id: cgroup,
        dst_ip: u32::from(Ipv4Addr::new(203, 0, 113, 1)).to_be(),
        dst_port: 443u16.to_be(),
        _pad: 0,
    };
    egress::write_egress_entry(
        &mut ebpf.bpf,
        key,
        EgressValue {
            action: EGRESS_ALLOW,
        },
    )
    .unwrap();
    egress::set_egress_enforced(&mut ebpf.bpf, cgroup).unwrap();
    freeze_egress_map(&ebpf, "egress_map");
    let result = egress::delete_cgroup_egress_state(&mut ebpf.bpf, cgroup);
    let still_allowed = egress::egress_allowed(&mut ebpf.bpf, key).unwrap();
    let still_enforced = egress::egress_enforced(&mut ebpf.bpf, cgroup).unwrap();
    ebpf.detach().unwrap();
    assert!(result.is_err(), "cleanup ignored a kernel deletion refusal");
    assert!(
        still_allowed && still_enforced,
        "failed cleanup must retain enforcement and the undeleted entry"
    );
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn egress_cleanup_refuses_a_frozen_enforcement_flag() {
    use reliaburger::sesame::egress;
    let mut ebpf = load_ebpf();
    let cgroup = 0xDEAD_BEEF_CAFE_6102;
    egress::set_egress_enforced(&mut ebpf.bpf, cgroup).unwrap();
    freeze_egress_map(&ebpf, "egress_enabled_map");
    let result = egress::delete_cgroup_egress_state(&mut ebpf.bpf, cgroup);
    let still_enforced = egress::egress_enforced(&mut ebpf.bpf, cgroup).unwrap();
    ebpf.detach().unwrap();
    assert!(
        result.is_err(),
        "cleanup ignored a kernel enforcement deletion refusal"
    );
    assert!(still_enforced);
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn agent_retirement_keeps_its_record_when_kernel_egress_cleanup_fails() {
    use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
    use reliaburger::config::Config;
    use reliaburger::grill::mock::MockGrill;
    use reliaburger::grill::port::PortAllocator;
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc, oneshot};
    assert!(ebpf_tests_enabled());
    let root = tempfile::tempdir().unwrap();
    let records = root.path().join("records");
    std::fs::create_dir(&records).unwrap();
    let ebpf = Arc::new(Mutex::new(load_ebpf()));
    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    grill.set_pid(std::process::id());
    let name = root_app_name("egress-retirement", root.path());
    let _cgroups = AppCgroups::new("default", &name);
    let (commands, receiver) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let mut agent = test_agent(
        grill,
        PortAllocator::new(43400, 43500),
        receiver,
        shutdown.clone(),
        &root.path().join("volumes"),
    );
    agent.set_records_dir(records.clone());
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let task = tokio::spawn(async move { agent.run().await });
    let config = Config::parse(&format!(
        r#"
        [app.{name}]
        image = "mock:image"
        command = ["sleep", "600"]
        [app.{name}.egress]
        allow = ["203.0.113.9:443"]
    "#
    ))
    .unwrap();
    let (events, mut results) = mpsc::channel(64);
    commands
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    while let Some(event) = results.recv().await {
        assert!(!matches!(event, ApplyEvent::Error { .. }), "{event:?}");
    }
    let record = reliaburger::grill::records::record_path(&records, &format!("default__{name}-0"));
    assert!(
        record.exists(),
        "deployment did not persist its adoption record"
    );
    freeze_egress_map(&*ebpf.lock().await, "egress_map");
    let (response, result) = oneshot::channel();
    commands
        .send(AgentCommand::Retire {
            app_name: name.clone(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), result)
        .await
        .unwrap()
        .unwrap();
    let retained_record = record.exists();
    let (response, retry) = oneshot::channel();
    commands
        .send(AgentCommand::Retire {
            app_name: name.clone(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    let retry = tokio::time::timeout(Duration::from_secs(10), retry)
        .await
        .unwrap()
        .unwrap();
    let retained_after_retry = record.exists();
    let (response, status) = oneshot::channel();
    commands
        .send(AgentCommand::Status { response })
        .await
        .unwrap();
    let retained_instances = status.await.unwrap();
    shutdown.cancel();
    task.await.unwrap();
    retire_identity_mounts(&root.path().join("volumes"));
    ebpf.lock().await.detach().unwrap();
    assert!(result.is_err(), "retirement accepted failed kernel cleanup");
    assert!(
        retained_record,
        "retirement discarded the durable cleanup owner"
    );
    assert!(retry.is_err(), "retry forgot the failed kernel binding");
    assert!(
        retained_after_retry,
        "retry discarded the durable cleanup owner"
    );
    assert_eq!(
        retained_instances.len(),
        1,
        "retirement forgot its stopped cleanup owner"
    );
}

struct OwnedPolicyFixture {
    root: tempfile::TempDir,
    cgroup: PathBuf,
    pin: PathBuf,
    child: Option<std::process::Child>,
}

impl OwnedPolicyFixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let suffix = root
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .trim_start_matches('.');
        let cgroup = PathBuf::from(format!("/sys/fs/cgroup/rbtest-egress-owner-{suffix}"));
        let pin = PathBuf::from(format!("/sys/fs/bpf/rbtest-egress-owner-{suffix}"));
        std::fs::create_dir(&cgroup).unwrap();
        std::fs::create_dir(cgroup.join("probe")).unwrap();
        Self {
            root,
            cgroup,
            pin,
            child: None,
        }
    }

    fn load(&self) -> Result<OnionEbpf, reliaburger::onion::types::OnionError> {
        OnionEbpf::load_owned(
            None,
            &self.cgroup,
            &self.root.path().join("ownership"),
            &self.pin,
        )
    }

    fn stop_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            child.wait().unwrap();
        }
    }
}

impl Drop for OwnedPolicyFixture {
    fn drop(&mut self) {
        self.stop_child();
        // Private test infrastructure only. Release the loader before the fixture
        // so no live process retains its exclusive claim during cleanup.
        if self.root.path().join("ownership/owner.json").exists()
            && let Err(error) = OnionEbpf::retire_owned_state(
                &self.cgroup,
                &self.root.path().join("ownership"),
                &self.pin,
            )
        {
            eprintln!("test kernel ownership cleanup failed: {error}");
        }
        let _ = std::fs::remove_dir(&self.pin);
        // A test that left its owner record behind (a refused load, a deleted
        // ownership directory) mustn't leave it in the shared host's /run.
        let _ = std::fs::remove_file(
            std::path::Path::new(kernel_owners::RECORD_DIRECTORY)
                .join(self.pin.file_name().unwrap()),
        );
        let _ = std::fs::remove_dir(self.cgroup.join("probe"));
        let _ = std::fs::remove_dir(&self.cgroup);
    }
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn egress_policy_survives_actual_loader_process_death() {
    use std::process::Command;
    assert!(ebpf_tests_enabled());
    let mut owned = OwnedPolicyFixture::new();
    let root = owned.root.path().to_owned();
    let cgroup = owned.cgroup.clone();
    let leaf = cgroup.join("probe");
    let pin = owned.pin.clone();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let fixture = |mode: &str| {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "egress_owner_process_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env("RELIABURGER_EGRESS_OWNER_FIXTURE", root.as_path())
            .env("RELIABURGER_EGRESS_OWNER_CGROUP", &cgroup)
            .env("RELIABURGER_EGRESS_OWNER_MODE", mode)
            .env("RELIABURGER_EGRESS_OWNER_PORT", port.to_string());
        command
    };
    owned.child = Some(
        fixture("owner")
            .env("RELIABURGER_EGRESS_OWNER_PINS", &pin)
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !root.as_path().join("ready").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "loader never became ready"
        );
        assert!(
            owned.child.as_mut().unwrap().try_wait().unwrap().is_none(),
            "loader exited before readiness"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(fixture("probe").status().unwrap().success());
    let before = std::fs::read_to_string(root.as_path().join("result")).unwrap();
    owned.stop_child();
    assert!(fixture("probe").status().unwrap().success());
    let after = std::fs::read_to_string(root.as_path().join("result")).unwrap();
    let mut recovered =
        OnionEbpf::load_owned(None, &cgroup, &root.as_path().join("ownership"), &pin).unwrap();
    assert!(fixture("probe").status().unwrap().success());
    let restored = std::fs::read_to_string(root.as_path().join("result")).unwrap();
    let id = reliaburger::sesame::egress::cgroup_id_of_path(&leaf).unwrap();
    reliaburger::sesame::egress::delete_cgroup_egress_state(&mut recovered.bpf, id).unwrap();
    assert!(fixture("probe").status().unwrap().success());
    let removed = std::fs::read_to_string(root.as_path().join("result")).unwrap();
    recovered.retire_owned().unwrap();
    drop(recovered);
    assert_eq!(std::fs::read_dir(&pin).unwrap().count(), 0);
    assert_eq!(
        restored, "PermissionDenied",
        "recovery discarded the retained policy"
    );
    assert_eq!(
        removed, "connected",
        "recovered maps did not control the live policy"
    );
    assert_eq!(
        before, "PermissionDenied",
        "the live loader did not enforce the policy"
    );
    assert_eq!(
        after, "PermissionDenied",
        "the policy disappeared when its loader died"
    );
}

#[test]
#[ignore = "subprocess fixture for actual egress owner death"]
fn egress_owner_process_fixture() {
    let Some(root) = std::env::var_os("RELIABURGER_EGRESS_OWNER_FIXTURE") else {
        return;
    };
    let root = PathBuf::from(root);
    let cgroup = PathBuf::from(std::env::var_os("RELIABURGER_EGRESS_OWNER_CGROUP").unwrap());
    let leaf = cgroup.join("probe");
    if std::env::var("RELIABURGER_EGRESS_OWNER_MODE").unwrap() == "probe" {
        std::fs::write(leaf.join("cgroup.procs"), std::process::id().to_string()).unwrap();
        let port: u16 = std::env::var("RELIABURGER_EGRESS_OWNER_PORT")
            .unwrap()
            .parse()
            .unwrap();
        let result = match TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_secs(2),
        ) {
            Ok(_) => "connected".to_string(),
            Err(error) => format!("{:?}", error.kind()),
        };
        std::fs::write(root.join("result"), result).unwrap();
        return;
    }
    let pin = PathBuf::from(std::env::var_os("RELIABURGER_EGRESS_OWNER_PINS").unwrap());
    let mut ebpf = OnionEbpf::load_owned(None, &cgroup, &root.join("ownership"), &pin).unwrap();
    let id = reliaburger::sesame::egress::cgroup_id_of_path(&leaf).unwrap();
    reliaburger::sesame::egress::set_egress_enforced(&mut ebpf.bpf, id).unwrap();
    std::fs::write(root.join("ready"), "ready").unwrap();
    loop {
        std::thread::park();
    }
}

/// The pinned maps outlive a crashed Bun, and its faults must not: the next
/// Bun's registry is empty, so a drop or partition entry left in
/// `fault_connect_map` would keep firing with nothing in `fault list` to
/// clear it (#699). The egress policy in the same pins stays.
#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn owned_loader_clears_stale_fault_connect_entries() {
    use reliaburger::smoker::bpf_maps::{read_connect_fault, write_connect_fault};
    use reliaburger::smoker::bpf_types::{
        BpfConnectFaultValue, FAULT_ACTION_PARTITION, partition_fault_key,
    };
    assert!(ebpf_tests_enabled());
    let owned = OwnedPolicyFixture::new();
    let leaf = reliaburger::sesame::egress::cgroup_id_of_path(&owned.cgroup.join("probe")).unwrap();
    let key = partition_fault_key(
        u32::from(Ipv4Addr::new(127, 128, 0, 9)).to_be(),
        6379u16.to_be(),
        leaf,
    );
    let mut crashed = owned.load().unwrap();
    write_connect_fault(
        &mut crashed.bpf,
        key,
        BpfConnectFaultValue {
            action: FAULT_ACTION_PARTITION,
            probability: 100,
            _pad: [0; 6],
            delay_ns: 0,
            jitter_ns: 0,
            expires_ns: u64::MAX,
        },
    )
    .unwrap();
    reliaburger::sesame::egress::set_egress_enforced(&mut crashed.bpf, leaf).unwrap();
    // Dropping the handle is what a SIGKILL leaves: pins and links stay.
    drop(crashed);

    let mut recovered = owned.load().unwrap();

    assert!(
        read_connect_fault(&mut recovered.bpf, &key)
            .unwrap()
            .is_none(),
        "a fault from the previous Bun survived its recovery"
    );
    assert!(
        reliaburger::sesame::egress::egress_enforced(&mut recovered.bpf, leaf).unwrap(),
        "recovery cleared egress policy along with the faults"
    );
    recovered.retire_owned().unwrap();
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn persistent_policy_refuses_conflicting_owners_and_retired_state() {
    assert!(ebpf_tests_enabled());
    let owned = OwnedPolicyFixture::new();
    let mut loader = owned.load().unwrap();
    assert!(
        loader.detach().is_err(),
        "ephemeral detach accepted a persistent owner"
    );
    assert!(loader.is_attached());
    assert!(
        owned.load().is_err(),
        "two loaders acquired one ownership claim"
    );
    assert!(
        OnionEbpf::load_owned(
            None,
            &owned.cgroup,
            &owned.root.path().join("foreign"),
            &owned.pin
        )
        .is_err()
    );
    drop(loader);
    assert!(
        OnionEbpf::load_owned(
            None,
            &owned.cgroup.join("probe"),
            &owned.root.path().join("ownership"),
            &owned.pin
        )
        .is_err()
    );
    loader = owned.load().unwrap();
    assert!(
        loader.is_attached()
            && loader.connect6_attached()
            && loader.sendmsg4_attached()
            && loader.sendmsg6_attached()
    );
    loader.retire_owned().unwrap();
    assert!(!loader.is_attached());
    drop(loader);
    assert!(owned.load().is_err(), "retired ownership was reused");
    OnionEbpf::retire_owned_state(
        &owned.cgroup,
        &owned.root.path().join("ownership"),
        &owned.pin,
    )
    .unwrap();
    assert_eq!(std::fs::read_dir(&owned.pin).unwrap().count(), 0);
}

/// Unpins whatever a test leaves in a pin directory, and removes the
/// directory and its owner record, so the shared host's /run stays clean.
/// Removing a link's last pin detaches it.
struct RemovePins(PathBuf);

impl Drop for RemovePins {
    fn drop(&mut self) {
        if let Ok(entries) = std::fs::read_dir(&self.0) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let _ = std::fs::remove_dir(&self.0);
        if let Some(name) = self.0.file_name() {
            let _ = std::fs::remove_file(
                std::path::Path::new(kernel_owners::RECORD_DIRECTORY).join(name),
            );
        }
    }
}

/// The link pins left in a pin directory, sorted.
fn link_pins(pin: &std::path::Path) -> Vec<String> {
    let mut left: Vec<String> = std::fs::read_dir(pin)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with("_link"))
                .collect()
        })
        .unwrap_or_default();
    left.sort();
    left
}

fn owner_records() -> &'static std::path::Path {
    std::path::Path::new(kernel_owners::RECORD_DIRECTORY)
}

/// A Bun that stops cleanly drops its loader and keeps its pins, so the next
/// Bun adopts them with no gap in enforcement. If the data directory, which
/// holds the ownership manifest, is then deleted, no Bun can ever adopt them
/// again. The owner record in /run says whose they were, so orphan cleanup
/// (`bun cleanup --orphans`) can tell them from a live or stopped Bun's and
/// unhook them (#3033).
#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn deleting_a_stopped_owners_data_leaves_no_hook_attached() {
    assert!(ebpf_tests_enabled());
    let owned = OwnedPolicyFixture::new();
    // Declared after the fixture, so it unpins before the fixture's own
    // cleanup removes the then-empty pin directory and the cgroup.
    let _orphans = RemovePins(owned.pin.clone());
    let loader = owned.load().unwrap();
    assert!(loader.is_attached() && loader.sendmsg6_attached());
    assert_eq!(
        kernel_owners::classify(owner_records(), &owned.pin).unwrap(),
        kernel_owners::PinOwner::Live
    );
    // A clean stop: Bun exits and its handle goes, the pins stay.
    drop(loader);
    assert!(matches!(
        kernel_owners::classify(owner_records(), &owned.pin).unwrap(),
        kernel_owners::PinOwner::Stopped { .. }
    ));
    assert_eq!(link_pins(&owned.pin).len(), 4, "a stop keeps every hook");
    std::fs::remove_dir_all(owned.root.path().join("ownership")).unwrap();
    let found = kernel_owners::remove_orphan(owner_records(), &owned.pin).unwrap();
    assert!(
        matches!(
            found,
            kernel_owners::PinOwner::Orphaned {
                reason: kernel_owners::OrphanReason::DataDirectoryGone,
                ..
            }
        ),
        "{found:?}"
    );
    let left = link_pins(&owned.pin);
    assert!(
        left.is_empty(),
        "hooks still attached after the data directory was deleted: {left:?}"
    );
    assert!(!owned.pin.exists());
    assert!(
        !owner_records()
            .join(owned.pin.file_name().unwrap())
            .exists()
    );
}

/// Orphan cleanup never touches a live or stopped owner's hooks: they're
/// what keeps surviving workloads isolated (#3033).
#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn orphan_cleanup_keeps_a_live_or_stopped_owners_hooks() {
    assert!(ebpf_tests_enabled());
    let owned = OwnedPolicyFixture::new();
    let loader = owned.load().unwrap();
    // A running Bun whose data directory was deleted under it still holds
    // its record, so it is live, not orphaned.
    std::fs::rename(
        owned.root.path().join("ownership"),
        owned.root.path().join("moved"),
    )
    .unwrap();
    assert_eq!(
        kernel_owners::remove_orphan(owner_records(), &owned.pin).unwrap(),
        kernel_owners::PinOwner::Live
    );
    assert_eq!(link_pins(&owned.pin).len(), 4);
    std::fs::rename(
        owned.root.path().join("moved"),
        owned.root.path().join("ownership"),
    )
    .unwrap();
    drop(loader);
    assert!(matches!(
        kernel_owners::remove_orphan(owner_records(), &owned.pin).unwrap(),
        kernel_owners::PinOwner::Stopped { .. }
    ));
    assert_eq!(link_pins(&owned.pin).len(), 4);
    // The next Bun adopts what was kept.
    let loader = owned.load().unwrap();
    assert!(loader.is_attached() && loader.sendmsg6_attached());
}

/// Retiring a stopped owner, as `bun retire` does, unhooks it and removes
/// its owner record, so deleting the data directory afterwards leaves
/// nothing behind (#3033).
/// A data directory bind-mounted from the same filesystem has its source's
/// device, so once it's unmounted only the recorded mount ID shows that its
/// pins may still have an owner (#3055). Real mounts, real `statx`; the
/// classification needs no kernel pins, so private directories stand in
/// for bpffs and /run.
#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn an_unmounted_same_filesystem_bind_mount_keeps_its_pins() {
    use nix::mount::{MsFlags, mount, umount};
    use std::os::unix::fs::MetadataExt;
    assert!(ebpf_tests_enabled());
    let root = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root.path()).unwrap();
    let source = root.join("source");
    let data = root.join("data");
    std::fs::create_dir_all(source.join("kernel-policy")).unwrap();
    std::fs::create_dir(&data).unwrap();
    mount(
        Some(&source),
        &data,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .unwrap();
    struct Unmount(PathBuf);
    impl Drop for Unmount {
        fn drop(&mut self) {
            let _ = umount(&self.0);
        }
    }
    let mounted = Unmount(data.clone());
    let pins = root.join("bpf/reliaburger-bind");
    std::fs::create_dir_all(&pins).unwrap();
    std::fs::write(pins.join("onion_connect_link"), "pin").unwrap();
    let state = data.join("kernel-policy");
    std::fs::write(
        state.join("owner.json"),
        serde_json::json!({ "pin_directory": pins }).to_string(),
    )
    .unwrap();
    let records = root.join("records");
    drop(kernel_owners::claim_record(&records, &pins, &state).unwrap());
    assert_eq!(
        std::fs::metadata(&data).unwrap().dev(),
        std::fs::metadata(&root).unwrap().dev(),
        "the bind mount shares its source's device"
    );
    assert_ne!(
        kernel_owners::mount_id(&data),
        kernel_owners::mount_id(&root)
    );
    assert!(matches!(
        kernel_owners::classify(&records, &pins).unwrap(),
        kernel_owners::PinOwner::Stopped { .. }
    ));
    drop(mounted);
    // An empty mount point on the parent's own device is left.
    assert!(data.is_dir() && !state.exists());
    assert!(matches!(
        kernel_owners::remove_orphan(&records, &pins).unwrap(),
        kernel_owners::PinOwner::Unverifiable { .. }
    ));
    assert!(pins.join("onion_connect_link").exists());
    // A plain deletion of an ordinary directory is still proven.
    std::fs::remove_dir(&data).unwrap();
    std::fs::create_dir_all(root.join("plain/kernel-policy")).unwrap();
    let plain_pins = root.join("bpf/reliaburger-plain");
    std::fs::create_dir(&plain_pins).unwrap();
    std::fs::write(
        root.join("plain/kernel-policy/owner.json"),
        serde_json::json!({ "pin_directory": plain_pins }).to_string(),
    )
    .unwrap();
    drop(
        kernel_owners::claim_record(&records, &plain_pins, &root.join("plain/kernel-policy"))
            .unwrap(),
    );
    std::fs::remove_dir_all(root.join("plain")).unwrap();
    assert!(matches!(
        kernel_owners::remove_orphan(&records, &plain_pins).unwrap(),
        kernel_owners::PinOwner::Orphaned { .. }
    ));
    assert!(!plain_pins.exists());
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn retiring_a_stopped_owner_removes_its_hooks_and_record() {
    assert!(ebpf_tests_enabled());
    let owned = OwnedPolicyFixture::new();
    drop(owned.load().unwrap());
    let record = owner_records().join(owned.pin.file_name().unwrap());
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    assert_eq!(
        written["state_directory"],
        serde_json::json!(std::fs::canonicalize(owned.root.path().join("ownership")).unwrap())
    );
    OnionEbpf::retire_owned_state(
        &owned.cgroup,
        &owned.root.path().join("ownership"),
        &owned.pin,
    )
    .unwrap();
    assert!(link_pins(&owned.pin).is_empty());
    assert!(!record.exists());
    std::fs::remove_dir_all(owned.root.path().join("ownership")).unwrap();
    assert!(link_pins(&owned.pin).is_empty());
}

/// `bun retire` and `bun cleanup --orphans`, run as an operator runs them.
#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn bun_retire_and_cleanup_remove_a_stopped_nodes_hooks() {
    assert!(ebpf_tests_enabled());
    let bun =
        reliaburger::testkit::bun_binary::bun_binary().unwrap_or_else(|error| panic!("{error}"));
    let cgroup = OwnedPolicyFixture::new();
    let data = tempfile::tempdir().unwrap();
    let data_path = std::fs::canonicalize(data.path()).unwrap();
    let pin = kernel_owners::pin_directory_for(&data_path);
    let _pins = RemovePins(pin.clone());
    let config = data.path().join("node.toml");
    std::fs::write(
        &config,
        format!(
            "[storage]\ndata = \"{}\"\n\n[ebpf]\nenabled = true\ncgroup_path = \"{}\"\n",
            data_path.display(),
            cgroup.cgroup.display()
        ),
    )
    .unwrap();
    let load =
        || OnionEbpf::load_owned(None, &cgroup.cgroup, &data_path.join("kernel-policy"), &pin);

    // A running owner: retire refuses and leaves its hooks.
    let loader = load().unwrap();
    let refused = std::process::Command::new(&bun)
        .arg("--config")
        .arg(&config)
        .arg("retire")
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("a running Bun holds"), "{stderr}");
    assert_eq!(link_pins(&pin).len(), 4);
    drop(loader);

    // Stopped: retire removes everything. With `--data` and no config, the
    // test's private cgroup comes from the manifest.
    let retired = std::process::Command::new(&bun)
        .arg("retire")
        .arg("--data")
        .arg(&data_path)
        .output()
        .unwrap();
    assert!(
        retired.status.success(),
        "{}",
        String::from_utf8_lossy(&retired.stderr)
    );
    assert!(!pin.exists(), "retire left the pin directory");

    // An orphan: cleanup removes it, with --yes and nobody to ask.
    std::fs::remove_dir_all(data_path.join("kernel-policy")).unwrap();
    drop(load().unwrap());
    std::fs::remove_dir_all(data_path.join("kernel-policy")).unwrap();
    let cleaned = std::process::Command::new(&bun)
        .args(["cleanup", "--orphans", "--yes", "--pin-directory"])
        .arg(&pin)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&cleaned.stdout);
    assert!(
        cleaned.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&cleaned.stderr)
    );
    assert!(
        stdout.contains(&format!("removed {}", pin.display())),
        "{stdout}"
    );
    assert!(!pin.exists());
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn persistent_policy_refuses_obsolete_destination_identity() {
    assert!(ebpf_tests_enabled());
    let owned = OwnedPolicyFixture::new();
    drop(owned.load().unwrap());
    let path = owned.root.path().join("ownership/owner.json");
    let original = std::fs::read(&path).unwrap();
    let mut obsolete: serde_json::Value = serde_json::from_slice(&original).unwrap();
    obsolete["version"] = 3.into();
    std::fs::write(&path, serde_json::to_vec(&obsolete).unwrap()).unwrap();
    let result = owned.load();
    let refused = result.is_err();
    drop(result);
    // Restore only this fixture's original ownership before its explicit cleanup.
    std::fs::write(path, original).unwrap();
    assert!(refused, "kernel maps with 32-bit identities were accepted");
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn persistent_policy_rebuilds_only_proven_prior_boot_empty_inventory() {
    assert!(ebpf_tests_enabled());
    let owned = OwnedPolicyFixture::new();
    drop(owned.load().unwrap());
    let path = owned.root.path().join("ownership/owner.json");
    let original = std::fs::read(&path).unwrap();
    let mut manifest: serde_json::Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(
        manifest["boot_id"],
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .unwrap()
            .trim()
    );
    manifest["boot_id"] = "00000000-0000-0000-0000-000000000001".into();
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(owned.load().is_err(), "prior-boot claim accepted live pins");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap(),
        manifest
    );
    // Only this fixture's pins are removed, simulating whole-kernel loss.
    for entry in std::fs::read_dir(&owned.pin).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    std::fs::write(&path, &original).unwrap();
    assert!(
        owned.load().is_err(),
        "same-boot absence authorised recreation"
    );
    manifest["cgroup_id"] = 0.into();
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let loader = owned.load().unwrap();
    assert!(
        loader.is_attached()
            && loader.connect6_attached()
            && loader.sendmsg4_attached()
            && loader.sendmsg6_attached()
    );
    let recovered: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        recovered["boot_id"],
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .unwrap()
            .trim()
    );
    assert_ne!(recovered["cgroup_id"], 0);
    drop(loader);
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn persistent_policy_refuses_missing_or_malformed_boot_identity() {
    assert!(ebpf_tests_enabled());
    let owned = OwnedPolicyFixture::new();
    drop(owned.load().unwrap());
    let path = owned.root.path().join("ownership/owner.json");
    let original = std::fs::read(&path).unwrap();
    for boot in [serde_json::Value::Null, serde_json::json!("invalid")] {
        let mut manifest: serde_json::Value = serde_json::from_slice(&original).unwrap();
        manifest["boot_id"] = boot;
        std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(owned.load().is_err());
    }
    std::fs::write(path, original).unwrap();
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn persistent_policy_never_recreates_a_missing_live_claim() {
    assert!(ebpf_tests_enabled());
    let owned = OwnedPolicyFixture::new();
    let loader = owned.load().unwrap();
    let lock = owned.root.path().join("ownership/owner.lock");
    let saved = owned.root.path().join("held.lock");
    std::fs::rename(&lock, &saved).unwrap();
    let second = owned.load();
    let refused = second.is_err();
    drop(second);
    let recreated = lock.exists();
    if recreated {
        std::fs::remove_file(&lock).unwrap();
    }
    std::fs::rename(saved, lock).unwrap();
    drop(loader);
    assert!(
        refused && !recreated,
        "missing live claim allowed a second owner"
    );
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn persistent_policy_never_recreates_a_missing_manifest() {
    assert!(ebpf_tests_enabled());
    let owned = OwnedPolicyFixture::new();
    let mut loader = owned.load().unwrap();
    loader.retire_owned().unwrap();
    drop(loader);
    let path = owned.root.path().join("ownership/owner.json");
    let saved = owned.root.path().join("retired.json");
    std::fs::rename(&path, &saved).unwrap();
    let result = owned.load();
    let refused = result.is_err();
    if let Ok(mut unexpected) = result {
        unexpected.retire_owned().unwrap();
    }
    let recreated = path.exists();
    if recreated {
        std::fs::remove_file(&path).unwrap();
    }
    std::fs::rename(saved, path).unwrap();
    assert!(
        refused && !recreated,
        "missing manifest resurrected a retired owner"
    );
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn persistent_policy_starts_after_a_refusal_and_a_reboot() {
    assert!(ebpf_tests_enabled());
    let owned = OwnedPolicyFixture::new();
    drop(owned.load().unwrap());
    // The data directory is emptied, and the kernel still holds the rules.
    let state = owned.root.path().join("ownership");
    std::fs::remove_dir_all(&state).unwrap();
    let refusal = match owned.load() {
        Ok(_) => "it started".to_owned(),
        Err(error) => error.to_string(),
    };
    let left_behind = state.exists();
    // Removing only this fixture's pins stands in for the reboot, which clears
    // bpffs. A real reboot hasn't been tried.
    for entry in std::fs::read_dir(&owned.pin).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    assert!(refusal.contains("reboot this machine"), "{refusal}");
    assert!(!left_behind, "the refused start left its state directory");
    assert!(owned.load().unwrap().is_attached());
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn persistent_policy_recovers_partial_startup_and_interrupted_retirement() {
    assert!(ebpf_tests_enabled());
    let owned = OwnedPolicyFixture::new();
    let loader = owned.load().unwrap();
    drop(loader);
    let manifest_path = owned.root.path().join("ownership/owner.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    manifest["phase"] = "Preparing".into();
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    std::fs::remove_file(owned.pin.join("onion_sendmsg4_link")).unwrap();
    std::fs::remove_file(owned.pin.join("onion_sendmsg6_link")).unwrap();
    let loader = owned.load().unwrap();
    assert!(loader.is_attached() && loader.sendmsg4_attached() && loader.sendmsg6_attached());
    std::fs::remove_file(owned.pin.join("onion_sendmsg6_link")).unwrap();
    assert!(
        !loader.sendmsg6_attached(),
        "missing pin still advertised durable enforcement"
    );
    drop(loader);
    assert!(
        owned.load().is_err(),
        "active ownership silently recreated a missing link"
    );
    manifest["phase"] = "Retiring".into();
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(
        owned.load().is_err(),
        "interrupted retirement allowed reactivation"
    );
    OnionEbpf::retire_owned_state(
        &owned.cgroup,
        &owned.root.path().join("ownership"),
        &owned.pin,
    )
    .unwrap();
    assert_eq!(std::fs::read_dir(&owned.pin).unwrap().count(), 0);
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn persistent_policy_refuses_wrong_map_layout_and_foreign_map_identity() {
    assert!(ebpf_tests_enabled());
    // `egress_enabled_map` looks exactly as the namespace and source maps did
    // while they held 32-bit numbers.
    for (name, foreign_name) in [
        ("egress_map", "backend_map"),
        ("egress_map", "egress_map"),
        ("cgroup_namespace_map", "egress_enabled_map"),
        ("cgroup_source_map", "egress_enabled_map"),
    ] {
        let owned = OwnedPolicyFixture::new();
        let loader = owned.load().unwrap();
        drop(loader);
        let foreign_cgroup = owned.cgroup.join("foreign");
        std::fs::create_dir(&foreign_cgroup).unwrap();
        let mut foreign = OnionEbpf::load_embedded(&foreign_cgroup).unwrap();
        let path = owned.pin.join(name);
        std::fs::remove_file(&path).unwrap();
        foreign.bpf.map(foreign_name).unwrap().pin(&path).unwrap();
        let error = owned
            .load()
            .err()
            .expect("foreign map accepted")
            .to_string();
        foreign.detach().unwrap();
        drop(foreign);
        std::fs::remove_dir(&foreign_cgroup).unwrap();
        assert!(
            error.contains(if foreign_name == name {
                "expected maps"
            } else {
                "incompatible ABI"
            }),
            "{name}: {error}"
        );
        OnionEbpf::retire_owned_state(
            &owned.cgroup,
            &owned.root.path().join("ownership"),
            &owned.pin,
        )
        .unwrap();
        assert_eq!(std::fs::read_dir(&owned.pin).unwrap().count(), 0);
    }
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn agent_adoption_restores_durable_egress_ownership_before_live_checks() {
    use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
    use reliaburger::config::Config;
    use reliaburger::grill::{InstanceId, mock::MockGrill, port::PortAllocator};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc, oneshot};
    assert!(ebpf_tests_enabled());
    let root = tempfile::tempdir().unwrap();
    let records = root.path().join("records");
    std::fs::create_dir(&records).unwrap();
    let ebpf = Arc::new(Mutex::new(
        OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).unwrap(),
    ));
    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    grill.set_pid(std::process::id());
    let (commands, receiver) = mpsc::channel(64);
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(43400, 43500),
        receiver,
        CancellationToken::new(),
        &root.path().join("volumes"),
    );
    agent.set_records_dir(records.clone());
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let task = tokio::spawn(async move { agent.run().await });
    let name = root_app_name("egress-adoption", root.path());
    let _cgroups = AppCgroups::new("default", &name);
    let config = Config::parse(&format!(
        "[app.{name}]\nimage = 'mock:image'\ncommand = ['sleep', '600']\n[app.{name}.egress]\nallow = ['203.0.113.9:443']\n",
    ))
    .unwrap();
    let (events, mut results) = mpsc::channel(64);
    commands
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    while let Some(event) = results.recv().await {
        assert!(!matches!(event, ApplyEvent::Error { .. }), "{event:?}");
    }
    let checkpoint_present = records.join("egress-owners.checkpoint").exists();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let id = InstanceId(format!("default__{name}-0"));
    grill.set_adopt_result(&id, true);
    let shutdown = CancellationToken::new();
    let (commands, receiver) = mpsc::channel(64);
    let mut restored = test_agent(
        grill,
        PortAllocator::new(43400, 43500),
        receiver,
        shutdown.clone(),
        &root.path().join("volumes"),
    );
    restored.set_records_dir(records.clone());
    restored.set_onion_ebpf(Arc::clone(&ebpf)).await;
    assert_eq!(restored.adopt_recorded_instances().await.unwrap(), 1);
    let task = tokio::spawn(async move { restored.run().await });
    // Cross two one-second health observations. A missing restored binding
    // previously caused the live checker to stop an otherwise healthy owner.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let (response, status) = oneshot::channel();
    commands
        .send(AgentCommand::Status { response })
        .await
        .unwrap();
    let instances = status.await.unwrap();
    let running = instances
        .iter()
        .any(|instance| instance.id == id.0 && instance.is_ready());
    let (response, retired) = oneshot::channel();
    commands
        .send(AgentCommand::Retire {
            app_name: name.clone(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    retired.await.unwrap().unwrap();
    shutdown.cancel();
    task.await.unwrap();
    ebpf.lock().await.detach().unwrap();
    assert!(
        checkpoint_present,
        "policy was programmed without durable workload ownership"
    );
    assert!(
        running,
        "adoption did not restore policy ownership before live checks"
    );
}

/// #2693: a sidecar runs in a cgroup of its own, and its namespace entry is
/// recorded under its instance's source owner before it's written. A Bun
/// that restarts with the pinned maps kept adopts the instance instead of
/// refusing to start over an entry nobody owns, and retiring the instance
/// removes the sidecar's entry with its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_restarted_bun_adopts_an_instance_whose_sidecar_has_kernel_entries() {
    use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
    use reliaburger::config::Config;
    use reliaburger::grill::{InstanceId, mock::MockGrill, port::PortAllocator};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc, oneshot};
    assert!(ebpf_tests_enabled());
    let root = tempfile::tempdir().unwrap();
    let records = root.path().join("records");
    std::fs::create_dir(&records).unwrap();
    let ebpf = Arc::new(Mutex::new(
        OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).unwrap(),
    ));
    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    grill.set_pid(std::process::id());
    let (commands, receiver) = mpsc::channel(64);
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(43500, 43600),
        receiver,
        CancellationToken::new(),
        &root.path().join("volumes"),
    );
    agent.set_records_dir(records.clone());
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let task = tokio::spawn(async move { agent.run().await });
    let name = root_app_name("sidecar-adoption", root.path());
    let _cgroups = AppCgroups::new("default", &name);
    // #1315: with an allowlist, which adoption must restore on the
    // sidecar's cgroup as well as the instance's.
    let config = Config::parse(&format!(
        "[app.{name}]\nimage = 'mock:image'\ncommand = ['sleep', '600']\n\
         [app.{name}.egress]\nallow = ['203.0.113.9:443']\n\
         [[app.{name}.sidecar]]\nname = 'helper'\n",
    ))
    .unwrap();
    let (events, mut results) = mpsc::channel(64);
    commands
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    while let Some(event) = results.recv().await {
        assert!(!matches!(event, ApplyEvent::Error { .. }), "{event:?}");
    }

    // The mock runtime runs nothing, so the sidecar's cgroup is made here,
    // where the runtime would put it.
    let sidecar = grill
        .calls()
        .into_iter()
        .find(|(op, id)| op == "create" && id.0.ends_with("__sidecar-helper"))
        .map(|(_, id)| id)
        .expect("the agent never created the sidecar");
    let path = grill
        .created_spec(&sidecar)
        .and_then(|spec| spec.linux.host_cgroup_path())
        .expect("the sidecar has no cgroup path");
    std::fs::create_dir_all(&path).unwrap();
    let sidecar_cgroup = reliaburger::sesame::egress::cgroup_id_of_path(&path).unwrap();
    let namespace_keys = || async {
        let mut e = ebpf.lock().await;
        reliaburger::sesame::firewall::list_cgroup_namespace_keys(&mut e.bpf).unwrap()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let bound = loop {
        let bound = namespace_keys().await.contains(&sidecar_cgroup);
        if bound || tokio::time::Instant::now() > deadline {
            break bound;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let id = InstanceId(format!("default__{name}-0"));
    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(records.join("egress-owners.checkpoint")).unwrap())
            .unwrap();
    let recorded = document["owners"].as_array().unwrap().iter().any(|entry| {
        entry["instance_id"] == id.0
            && entry["binding"]["sidecar_cgroups"]
                .as_array()
                .is_some_and(|cgroups| cgroups.contains(&sidecar_cgroup.into()))
    });

    // Bun dies; the pinned maps and the workloads stay. The sidecar's
    // allowlist entries are lost meanwhile, as a map rewrite cut short
    // would lose them; adoption writes them again.
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let enforced_before = {
        let mut e = ebpf.lock().await;
        let enforced = reliaburger::sesame::egress::list_enforced_cgroups(&mut e.bpf)
            .unwrap()
            .contains(&sidecar_cgroup);
        reliaburger::sesame::egress::delete_cgroup_egress_state(&mut e.bpf, sidecar_cgroup)
            .unwrap();
        enforced
    };
    grill.set_adopt_result(&id, true);
    grill.set_adopt_result(&sidecar, true);
    let shutdown = CancellationToken::new();
    let (commands, receiver) = mpsc::channel(64);
    let mut restored = test_agent(
        grill,
        PortAllocator::new(43500, 43600),
        receiver,
        shutdown.clone(),
        &root.path().join("volumes"),
    );
    restored.set_records_dir(records.clone());
    restored.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let adopted = restored.adopt_recorded_instances().await;
    let enforced_after_adoption = {
        let mut e = ebpf.lock().await;
        reliaburger::sesame::egress::list_enforced_cgroups(&mut e.bpf)
            .unwrap()
            .contains(&sidecar_cgroup)
    };
    let task = tokio::spawn(async move { restored.run().await });
    let (response, retired) = oneshot::channel();
    commands
        .send(AgentCommand::Retire {
            app_name: name.clone(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    let retired = retired.await.unwrap();
    let left = namespace_keys().await;
    shutdown.cancel();
    task.await.unwrap();
    {
        let mut e = ebpf.lock().await;
        reliaburger::sesame::firewall::delete_cgroup_firewall_state(&mut e.bpf, sidecar_cgroup)
            .ok();
    }
    ebpf.lock().await.detach().unwrap();
    assert!(
        bound,
        "the sidecar's cgroup was never bound to its namespace"
    );
    assert!(
        recorded,
        "the sidecar's kernel entry was written without a durable owner"
    );
    assert!(
        adopted.is_ok(),
        "a restart refused an instance with a sidecar: {adopted:?}"
    );
    assert!(
        enforced_before,
        "the sidecar's allowlist was never enforced"
    );
    assert!(
        enforced_after_adoption,
        "adoption didn't restore the sidecar's allowlist"
    );
    retired.unwrap();
    assert!(
        !left.contains(&sidecar_cgroup),
        "retirement left the sidecar's namespace entry behind"
    );
}

/// #2727: the firewall sync binds a running sidecar's cgroup on every tick,
/// and used to ask the runtime for it each time: on runc a journalled
/// `runc state` with an fsync, per sidecar per tick. The cgroup is read once
/// while the sidecar runs, and again only when a restart gives it a new
/// one, whose entry replaces the old cgroup's in the map and the record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn a_running_sidecars_cgroup_is_read_once_and_again_after_it_restarts() {
    use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
    use reliaburger::config::Config;
    use reliaburger::grill::{ContainerState, mock::MockGrill, port::PortAllocator};
    use std::collections::HashSet;
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc, oneshot};
    assert!(ebpf_tests_enabled());
    let root = tempfile::tempdir().unwrap();
    let records = root.path().join("records");
    std::fs::create_dir(&records).unwrap();
    let ebpf = Arc::new(Mutex::new(
        OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).unwrap(),
    ));
    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    grill.set_pid(std::process::id());
    let (commands, receiver) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(43700, 43800),
        receiver,
        shutdown.clone(),
        &root.path().join("volumes"),
    );
    agent.set_records_dir(records.clone());
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    // The kernel sweep reconciles the firewall maps on every tick.
    agent.set_ebpf_sweep_interval(1);
    let task = tokio::spawn(async move { agent.run().await });
    let name = root_app_name("sidecar-reads", root.path());
    let _cgroups = AppCgroups::new("default", &name);
    let config = Config::parse(&format!(
        "[app.{name}]\nimage = 'mock:image'\ncommand = ['sleep', '600']\n\
         [[app.{name}.sidecar]]\nname = 'helper'\n",
    ))
    .unwrap();
    let (events, mut results) = mpsc::channel(64);
    commands
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    while let Some(event) = results.recv().await {
        assert!(!matches!(event, ApplyEvent::Error { .. }), "{event:?}");
    }

    // The mock runtime runs nothing, so the sidecar's cgroup is made here,
    // where the runtime would put it.
    let sidecar = grill
        .calls()
        .into_iter()
        .find(|(op, id)| op == "create" && id.0.ends_with("__sidecar-helper"))
        .map(|(_, id)| id)
        .expect("the agent never created the sidecar");
    let path = grill
        .created_spec(&sidecar)
        .and_then(|spec| spec.linux.host_cgroup_path())
        .expect("the sidecar has no cgroup path");
    std::fs::create_dir_all(&path).unwrap();
    let first = reliaburger::sesame::egress::cgroup_id_of_path(&path).unwrap();
    let owner = format!("default__{name}-0");
    let checkpoint = records.join("egress-owners.checkpoint");
    let bound =
        sidecar_cgroups_settle(&ebpf, &checkpoint, &owner, &HashSet::from([first]), None).await;

    // Steady state: a few ticks, each reconciling the maps.
    let reads_when_bound = grill.workload_cgroup_reads(&sidecar);
    tokio::time::sleep(Duration::from_secs(4)).await;
    let steady_reads = grill.workload_cgroup_reads(&sidecar) - reads_when_bound;

    // The sidecar crashes and is restarted alone, in a new cgroup at the
    // same path: runc's new container gets a new cgroup inode.
    grill.block_creates();
    grill.set_state(&sidecar, ContainerState::Stopped);
    tokio::time::timeout(Duration::from_secs(15), grill.wait_for_creates(1))
        .await
        .expect("the crashed sidecar was never restarted");
    std::fs::remove_dir(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let second = reliaburger::sesame::egress::cgroup_id_of_path(&path).unwrap();
    grill.set_state(&sidecar, ContainerState::Running);
    grill.release_creates(1);
    let rebound = sidecar_cgroups_settle(
        &ebpf,
        &checkpoint,
        &owner,
        &HashSet::from([second]),
        Some(first),
    )
    .await;
    let reads_when_rebound = grill.workload_cgroup_reads(&sidecar);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let steady_reads_after_restart = grill.workload_cgroup_reads(&sidecar) - reads_when_rebound;

    let (response, retired) = oneshot::channel();
    commands
        .send(AgentCommand::Retire {
            app_name: name.clone(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    let retired = retired.await.unwrap();
    shutdown.cancel();
    task.await.unwrap();
    {
        let mut e = ebpf.lock().await;
        for cgroup in [first, second] {
            reliaburger::sesame::firewall::delete_cgroup_firewall_state(&mut e.bpf, cgroup).ok();
        }
    }
    ebpf.lock().await.detach().unwrap();
    std::fs::remove_dir(&path).ok();
    assert!(bound, "the sidecar's cgroup was never bound and recorded");
    assert_eq!(
        steady_reads, 0,
        "the firewall sync asked the runtime for a running sidecar's cgroup on {steady_reads} ticks"
    );
    assert_ne!(first, second);
    assert!(
        rebound,
        "the restarted sidecar's new cgroup {second} didn't replace its old one {first}"
    );
    assert_eq!(
        steady_reads_after_restart, 0,
        "the restarted sidecar's cgroup was read on {steady_reads_after_restart} more ticks"
    );
    retired.unwrap();
}

/// Whether, within 15 seconds, `owner`'s sidecar cgroups are exactly `want`
/// in its egress checkpoint, each has a namespace entry, and `gone` has
/// none.
async fn sidecar_cgroups_settle(
    ebpf: &tokio::sync::Mutex<OnionEbpf>,
    checkpoint: &std::path::Path,
    owner: &str,
    want: &std::collections::HashSet<u64>,
    gone: Option<u64>,
) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let keys = {
            let mut e = ebpf.lock().await;
            reliaburger::sesame::firewall::list_cgroup_namespace_keys(&mut e.bpf).unwrap()
        };
        let document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(checkpoint).unwrap_or_default())
                .unwrap_or_default();
        let recorded: std::collections::HashSet<u64> = document["owners"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["instance_id"] == owner)
            .filter_map(|entry| entry["binding"]["sidecar_cgroups"].as_array())
            .flatten()
            .filter_map(serde_json::Value::as_u64)
            .collect();
        let settled = want.iter().all(|cgroup| keys.contains(cgroup))
            && gone.is_none_or(|cgroup| !keys.contains(&cgroup))
            && &recorded == want;
        if settled || tokio::time::Instant::now() > deadline {
            return settled;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

struct EgressRecoveryFixture {
    root: tempfile::TempDir,
    /// The deployed app, named after `root` so its cgroup is this run's own.
    name: String,
    ebpf: std::sync::Arc<tokio::sync::Mutex<OnionEbpf>>,
    grill: reliaburger::grill::mock::MockGrill,
    commands: tokio::sync::mpsc::Sender<reliaburger::bun::agent::AgentCommand>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl EgressRecoveryFixture {
    /// Deploy an app named `prefix` plus this fixture's root; see `name`.
    async fn deploy(prefix: &str) -> Self {
        Self::prepare(prefix, false).await
    }

    async fn prepare(prefix: &str, failed_checkpoint: bool) -> Self {
        Self::prepare_with_service(prefix, failed_checkpoint, false).await
    }

    async fn prepare_with_service(prefix: &str, failed_checkpoint: bool, service: bool) -> Self {
        Self::prepare_with_policy(prefix, failed_checkpoint, service, true).await
    }

    async fn prepare_with_policy(
        prefix: &str,
        failed_checkpoint: bool,
        service: bool,
        allowlist: bool,
    ) -> Self {
        use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
        let root = tempfile::tempdir().unwrap();
        let name = root_app_name(prefix, root.path());
        std::fs::create_dir(root.path().join("records")).unwrap();
        if failed_checkpoint {
            std::fs::create_dir(root.path().join("records/egress-owners.checkpoint")).unwrap();
        }
        let ebpf = std::sync::Arc::new(tokio::sync::Mutex::new(
            OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).unwrap(),
        ));
        let grill = reliaburger::grill::mock::MockGrill::new();
        grill.set_honours_cgroup_path(true);
        grill.set_pid(std::process::id());
        let (commands, _) = tokio::sync::mpsc::channel(64);
        let mut fixture = Self {
            root,
            name: name.clone(),
            ebpf,
            grill,
            commands,
            task: None,
        };
        let (mut agent, commands, _) = fixture.agent().await;
        fixture.commands = commands;
        fixture.task = Some(tokio::spawn(async move { agent.run().await }));
        let port = if service { "port = 8080\n" } else { "" };
        let policy = if allowlist {
            format!("[app.{name}.egress]\nallow = ['203.0.113.9:443']\n")
        } else {
            String::new()
        };
        let config = reliaburger::config::Config::parse(&format!(
            "[app.{name}]\nimage = 'mock:image'\ncommand = ['sleep', '600']\n{port}{policy}"
        ))
        .unwrap();
        let (events, mut results) = tokio::sync::mpsc::channel(64);
        fixture
            .commands
            .send(AgentCommand::Deploy { config, events })
            .await
            .unwrap();
        let mut failed = false;
        while let Some(event) = results.recv().await {
            if matches!(event, ApplyEvent::Error { .. }) {
                failed = true;
            }
        }
        assert_eq!(failed, failed_checkpoint);

        fixture
    }

    async fn agent(
        &self,
    ) -> (
        reliaburger::bun::agent::BunAgent<reliaburger::grill::mock::MockGrill>,
        tokio::sync::mpsc::Sender<reliaburger::bun::agent::AgentCommand>,
        CancellationToken,
    ) {
        let (commands, receiver) = tokio::sync::mpsc::channel(64);
        let shutdown = CancellationToken::new();
        let mut agent = test_agent(
            self.grill.clone(),
            reliaburger::grill::port::PortAllocator::new(43400, 43500),
            receiver,
            shutdown.clone(),
            &self.root.path().join("volumes"),
        );
        agent.set_records_dir(self.root.path().join("records"));
        agent
            .set_onion_ebpf(std::sync::Arc::clone(&self.ebpf))
            .await;
        (agent, commands, shutdown)
    }

    async fn crash(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        }
    }

    async fn retire(&self, name: &str) -> Result<(), reliaburger::bun::BunError> {
        let (response, result) = tokio::sync::oneshot::channel();
        self.commands
            .send(reliaburger::bun::agent::AgentCommand::Retire {
                app_name: name.into(),
                namespace: "default".into(),
                response,
            })
            .await
            .unwrap();
        result.await.unwrap()
    }
}

impl Drop for EgressRecoveryFixture {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
        remove_app_cgroups("default", &self.name);
        if let Ok(entries) = std::fs::read_dir(self.root.path().join("volumes/.identity")) {
            for entry in entries.flatten() {
                if let Err(error) =
                    reliaburger::sesame::identity::cleanup_identity_dir(&entry.path())
                {
                    eprintln!("test identity cleanup failed: {error}");
                }
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn confirmed_egress_retirement_survives_interrupted_adoption_record_cleanup() {
    assert!(ebpf_tests_enabled());
    let mut fixture = EgressRecoveryFixture::deploy("egress-tombstone").await;
    let name = fixture.name.clone();
    let name = name.as_str();
    let identity = reliaburger::sesame::identity::instance_identity_dir(
        &fixture.root.path().join("volumes"),
        &format!("default__{name}-0"),
    );
    std::fs::create_dir_all(identity.parent().unwrap()).unwrap();
    reliaburger::sesame::identity::cleanup_identity_dir(&identity).unwrap();
    std::fs::write(&identity, b"block identity cleanup").unwrap();
    assert!(fixture.retire(name).await.is_err());
    let records = fixture.root.path().join("records");
    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(records.join("egress-owners.checkpoint")).unwrap())
            .unwrap();
    let tombstone = document["owners"].as_array().unwrap().iter().any(|entry| {
        entry["instance_id"] == format!("default__{name}-0")
            && entry["binding"]["phase"] == "Retired"
    });
    let record = reliaburger::grill::records::record_path(&records, &format!("default__{name}-0"));
    assert!(record.exists());
    fixture.crash().await;
    std::fs::remove_file(identity).unwrap();
    let (mut restored, _, _) = fixture.agent().await;
    assert_eq!(restored.adopt_recorded_instances().await.unwrap(), 0);
    assert!(!record.exists());
    fixture.ebpf.lock().await.detach().unwrap();
    assert!(
        tombstone,
        "confirmed kernel retirement disappeared before adoption cleanup completed"
    );
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn missing_policy_owner_refuses_even_a_stopped_recorded_runtime() {
    assert!(ebpf_tests_enabled());
    let mut fixture = EgressRecoveryFixture::deploy("egress-missing-owner").await;
    let name = fixture.name.clone();
    let name = name.as_str();
    fixture.crash().await;
    let records = fixture.root.path().join("records");
    std::fs::remove_file(records.join("egress-owners.checkpoint")).unwrap();
    let (mut restored, _, _) = fixture.agent().await;
    let result = restored.adopt_recorded_instances().await;
    let retained =
        reliaburger::grill::records::record_path(&records, &format!("default__{name}-0")).exists();
    fixture.ebpf.lock().await.detach().unwrap();
    assert!(
        result.is_err(),
        "runtime absence substituted for lost kernel ownership"
    );
    assert!(
        retained,
        "missing policy ownership discarded the adoption record"
    );
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn failed_policy_checkpoint_prevents_kernel_programming_and_workload_start() {
    assert!(ebpf_tests_enabled());
    let mut fixture = EgressRecoveryFixture::prepare("egress-checkpoint-failure", true).await;
    let name = fixture.name.clone();
    let name = name.as_str();
    let never_started = !fixture
        .grill
        .calls()
        .iter()
        .any(|(operation, _)| operation == "start");
    let path = reliaburger::grill::cgroup::cgroup_path("default", name, 0);
    let id = reliaburger::sesame::egress::cgroup_id_of_path(&path).unwrap();
    let enforced =
        reliaburger::sesame::egress::egress_enforced(&mut fixture.ebpf.lock().await.bpf, id)
            .unwrap();
    fixture.crash().await;
    fixture.ebpf.lock().await.detach().unwrap();
    assert!(
        never_started,
        "workload started despite failed policy ownership persistence"
    );
    assert!(
        !enforced,
        "kernel policy was programmed before durable ownership"
    );
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn agent_recovery_keeps_policy_ownership_when_kernel_retirement_is_refused() {
    assert!(ebpf_tests_enabled());
    let mut fixture = EgressRecoveryFixture::deploy("egress-recovery-cleanup").await;
    let name = fixture.name.clone();
    let name = name.as_str();
    fixture.crash().await;
    freeze_egress_map(&*fixture.ebpf.lock().await, "egress_map");
    let records = fixture.root.path().join("records");
    let (mut restored, _, _) = fixture.agent().await;
    assert!(restored.adopt_recorded_instances().await.is_err());
    assert!(restored.adopt_recorded_instances().await.is_err());
    let retained_record =
        reliaburger::grill::records::record_path(&records, &format!("default__{name}-0")).exists();
    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(records.join("egress-owners.checkpoint")).unwrap())
            .unwrap();
    let retained_owner = document["owners"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["binding"]["phase"] == "Owned");
    fixture.ebpf.lock().await.detach().unwrap();
    assert!(
        retained_record && retained_owner,
        "recovery forgot unconfirmed kernel cleanup"
    );
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn adoption_fences_missing_enforcement_before_publishing_the_workload() {
    use reliaburger::sesame::egress;
    assert!(ebpf_tests_enabled());
    let mut fixture = EgressRecoveryFixture::deploy("egress-missing-flag").await;
    let name = fixture.name.clone();
    let name = name.as_str();
    fixture.crash().await;
    let id = reliaburger::grill::InstanceId(format!("default__{name}-0"));
    fixture.grill.set_adopt_result(&id, true);
    let path = reliaburger::grill::cgroup::cgroup_path("default", name, 0);
    let cgroup = egress::cgroup_id_of_path(&path).unwrap();
    egress::clear_egress_enforced(&mut fixture.ebpf.lock().await.bpf, cgroup).unwrap();
    let (mut restored, _, _) = fixture.agent().await;
    let result = restored.adopt_recorded_instances().await;
    let killed = fixture
        .grill
        .calls()
        .iter()
        .any(|(operation, instance)| operation == "kill" && instance == &id);
    fixture.grill.set_adopt_result(&id, false);
    assert_eq!(restored.adopt_recorded_instances().await.unwrap(), 0);
    let records = fixture.root.path().join("records");
    assert!(!reliaburger::grill::records::record_path(&records, &id.0).exists());
    fixture.ebpf.lock().await.detach().unwrap();
    assert!(
        result.is_err() && killed,
        "unprotected adoption did not fence its runtime"
    );
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn agent_namespace_binding_uses_the_workload_cgroup_instead_of_its_launcher() {
    use reliaburger::sesame::{egress, firewall};
    assert!(ebpf_tests_enabled());
    let mut fixture =
        EgressRecoveryFixture::prepare_with_service("source-cgroup", false, true).await;
    let name = fixture.name.clone();
    let name = name.as_str();
    let path = reliaburger::grill::cgroup::cgroup_path("default", name, 0);
    let workload = egress::cgroup_id_of_path(&path).unwrap();
    let launcher = egress::cgroup_id_of_pid(std::process::id()).unwrap();
    let (workload_namespace, launcher_namespace) = {
        let mut ebpf = fixture.ebpf.lock().await;
        (
            firewall::read_cgroup_namespace(&mut ebpf.bpf, workload).unwrap(),
            firewall::read_cgroup_namespace(&mut ebpf.bpf, launcher).unwrap(),
        )
    };
    fixture.retire(name).await.unwrap();
    fixture.crash().await;
    fixture.ebpf.lock().await.detach().unwrap();
    std::fs::remove_dir(path).unwrap();
    assert_ne!(workload, launcher);
    assert_eq!(
        workload_namespace,
        Some(reliaburger::onion::identity::KernelIdentity::of_namespace(
            "default"
        ))
    );
    assert_eq!(launcher_namespace, None);
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn firewall_cleanup_refuses_frozen_maps_and_preserves_their_entries() {
    use reliaburger::onion::types::{FirewallKey, FirewallValue};
    use reliaburger::sesame::firewall;
    let mut ebpf = load_ebpf();
    let cgroup = 0xDEAD_BEEF_CAFE_6201;
    let key = FirewallKey::from_cgroup(
        cgroup,
        reliaburger::onion::identity::KernelIdentity::of_destination("default", "x"),
    );
    firewall::write_cgroup_namespace_entry(
        &mut ebpf.bpf,
        cgroup,
        reliaburger::onion::identity::KernelIdentity::of_namespace("nineteen"),
    )
    .unwrap();
    firewall::write_firewall_entry(
        &mut ebpf.bpf,
        key,
        FirewallValue {
            action: firewall::FIREWALL_ALLOW,
        },
    )
    .unwrap();
    freeze_egress_map(&ebpf, "firewall_map");
    freeze_egress_map(&ebpf, "cgroup_namespace_map");
    let allow_removed = firewall::delete_firewall_entry(&mut ebpf.bpf, key);
    let namespace_removed = firewall::delete_cgroup_namespace_entry(&mut ebpf.bpf, cgroup);
    let retained = firewall::read_firewall_state(&mut ebpf.bpf, cgroup, key.dst).unwrap();
    ebpf.detach().unwrap();
    assert!(allow_removed.is_err(), "accepted refused firewall removal");
    assert!(
        namespace_removed.is_err(),
        "accepted refused namespace removal"
    );
    assert_eq!(
        retained.source_namespace,
        Some(reliaburger::onion::identity::KernelIdentity::of_namespace(
            "nineteen"
        ))
    );
    assert_eq!(retained.action, Some(firewall::FIREWALL_ALLOW));
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn firewall_cleanup_confirms_removal_and_accepts_already_absent_entries() {
    use reliaburger::onion::types::{FirewallKey, FirewallValue};
    use reliaburger::sesame::firewall;
    let mut ebpf = load_ebpf();
    let cgroup = 0xDEAD_BEEF_CAFE_6202;
    let key = FirewallKey::from_cgroup(
        cgroup,
        reliaburger::onion::identity::KernelIdentity::of_destination("default", "x"),
    );
    firewall::write_cgroup_namespace_entry(
        &mut ebpf.bpf,
        cgroup,
        reliaburger::onion::identity::KernelIdentity::of_namespace("nineteen"),
    )
    .unwrap();
    firewall::write_firewall_entry(
        &mut ebpf.bpf,
        key,
        FirewallValue {
            action: firewall::FIREWALL_ALLOW,
        },
    )
    .unwrap();
    for _ in 0..2 {
        firewall::delete_firewall_entry(&mut ebpf.bpf, key).unwrap();
        firewall::delete_cgroup_namespace_entry(&mut ebpf.bpf, cgroup).unwrap();
        let state = firewall::read_firewall_state(&mut ebpf.bpf, cgroup, key.dst).unwrap();
        assert_eq!(state.source_namespace, None);
        assert_eq!(state.action, None);
    }
    assert!(
        !firewall::list_cgroup_namespace_keys(&mut ebpf.bpf)
            .unwrap()
            .contains(&cgroup)
    );
    ebpf.detach().unwrap();
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn firewall_reconciliation_retains_refused_cleanup_for_repeated_attempts() {
    use reliaburger::onion::types::{FirewallKey, FirewallValue};
    use reliaburger::sesame::firewall::{self, CgroupNamespaceEntry};
    assert!(ebpf_tests_enabled());
    for frozen in ["firewall_map", "cgroup_namespace_map"] {
        let mut ebpf = load_ebpf();
        let cgroup = 0xDEAD_BEEF_CAFE_6301;
        let key = FirewallKey::from_cgroup(
            cgroup,
            reliaburger::onion::identity::KernelIdentity::of_destination("default", "x"),
        );
        let mut namespaces = Default::default();
        let mut rules = Default::default();
        firewall::reconcile_firewall_maps(
            &mut ebpf.bpf,
            &[CgroupNamespaceEntry {
                cgroup_id: cgroup,
                namespace: reliaburger::onion::identity::KernelIdentity::of_namespace("nineteen"),
            }],
            &[(
                key,
                FirewallValue {
                    action: firewall::FIREWALL_ALLOW,
                },
            )],
            &mut namespaces,
            &mut rules,
            &mut Default::default(),
        )
        .unwrap();
        freeze_egress_map(&ebpf, frozen);
        for _ in 0..2 {
            let result = firewall::reconcile_firewall_maps(
                &mut ebpf.bpf,
                &[],
                &[],
                &mut namespaces,
                &mut rules,
                &mut Default::default(),
            );
            let retained = firewall::read_firewall_state(&mut ebpf.bpf, cgroup, key.dst).unwrap();
            assert!(result.is_err(), "forgot refused cleanup in {frozen}");
            assert!(namespaces.contains(&cgroup));
            assert_eq!(
                retained.source_namespace,
                Some(reliaburger::onion::identity::KernelIdentity::of_namespace(
                    "nineteen"
                ))
            );
            if frozen == "firewall_map" {
                assert!(rules.contains(&key));
                assert_eq!(retained.action, Some(firewall::FIREWALL_ALLOW));
            } else {
                assert!(!rules.contains(&key));
                assert_eq!(retained.action, None);
            }
        }
        ebpf.detach().unwrap();
    }
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn firewall_reconciliation_retains_partial_publication_and_unrelated_entries() {
    use reliaburger::onion::types::{FirewallKey, FirewallValue};
    use reliaburger::sesame::firewall::{self, CgroupNamespaceEntry};
    let mut ebpf = load_ebpf();
    let cgroup = 0xDEAD_BEEF_CAFE_6302;
    let other = cgroup + 1;
    let key = FirewallKey::from_cgroup(
        cgroup,
        reliaburger::onion::identity::KernelIdentity::of_destination("default", "x"),
    );
    let mut namespaces = Default::default();
    let mut rules = Default::default();
    firewall::write_cgroup_namespace_entry(
        &mut ebpf.bpf,
        other,
        reliaburger::onion::identity::KernelIdentity::of_namespace("other"),
    )
    .unwrap();
    freeze_egress_map(&ebpf, "firewall_map");
    let result = firewall::reconcile_firewall_maps(
        &mut ebpf.bpf,
        &[CgroupNamespaceEntry {
            cgroup_id: cgroup,
            namespace: reliaburger::onion::identity::KernelIdentity::of_namespace("nineteen"),
        }],
        &[(
            key,
            FirewallValue {
                action: firewall::FIREWALL_ALLOW,
            },
        )],
        &mut namespaces,
        &mut rules,
        &mut Default::default(),
    );
    let state = firewall::read_firewall_state(&mut ebpf.bpf, cgroup, key.dst).unwrap();
    let unrelated = firewall::read_cgroup_namespace(&mut ebpf.bpf, other).unwrap();
    ebpf.detach().unwrap();
    assert!(result.is_err());
    assert!(namespaces.contains(&cgroup));
    assert!(rules.contains(&key), "lost attempted publication");
    assert!(!namespaces.contains(&other), "claimed an unrelated entry");
    assert_eq!(
        state.source_namespace,
        Some(reliaburger::onion::identity::KernelIdentity::of_namespace(
            "nineteen"
        ))
    );
    assert_eq!(state.action, None);
    assert_eq!(
        unrelated,
        Some(reliaburger::onion::identity::KernelIdentity::of_namespace(
            "other"
        ))
    );
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn firewall_reconciliation_forgets_confirmed_removals_only() {
    use reliaburger::onion::types::{FirewallKey, FirewallValue};
    use reliaburger::sesame::firewall::{self, CgroupNamespaceEntry};
    let mut ebpf = load_ebpf();
    let cgroup = 0xDEAD_BEEF_CAFE_6304;
    let key = FirewallKey::from_cgroup(
        cgroup,
        reliaburger::onion::identity::KernelIdentity::of_destination("default", "x"),
    );
    let mut namespaces = Default::default();
    let mut rules = Default::default();
    firewall::reconcile_firewall_maps(
        &mut ebpf.bpf,
        &[CgroupNamespaceEntry {
            cgroup_id: cgroup,
            namespace: reliaburger::onion::identity::KernelIdentity::of_namespace("nineteen"),
        }],
        &[(
            key,
            FirewallValue {
                action: firewall::FIREWALL_ALLOW,
            },
        )],
        &mut namespaces,
        &mut rules,
        &mut Default::default(),
    )
    .unwrap();
    for _ in 0..2 {
        firewall::reconcile_firewall_maps(
            &mut ebpf.bpf,
            &[],
            &[],
            &mut namespaces,
            &mut rules,
            &mut Default::default(),
        )
        .unwrap();
        assert!(namespaces.is_empty() && rules.is_empty());
        let state = firewall::read_firewall_state(&mut ebpf.bpf, cgroup, key.dst).unwrap();
        assert_eq!(state.source_namespace, None);
        assert_eq!(state.action, None);
    }
    ebpf.detach().unwrap();
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn agent_namespace_binding_includes_outbound_only_workloads() {
    use reliaburger::sesame::{egress, firewall};
    assert!(ebpf_tests_enabled());
    let mut fixture =
        EgressRecoveryFixture::prepare_with_service("outbound-source", false, false).await;
    let name = fixture.name.clone();
    let name = name.as_str();
    let path = reliaburger::grill::cgroup::cgroup_path("default", name, 0);
    let workload = egress::cgroup_id_of_path(&path).unwrap();
    let launcher = egress::cgroup_id_of_pid(std::process::id()).unwrap();
    let (workload_namespace, launcher_namespace) = {
        let mut ebpf = fixture.ebpf.lock().await;
        (
            firewall::read_cgroup_namespace(&mut ebpf.bpf, workload).unwrap(),
            firewall::read_cgroup_namespace(&mut ebpf.bpf, launcher).unwrap(),
        )
    };
    fixture.retire(name).await.unwrap();
    fixture.crash().await;
    fixture.ebpf.lock().await.detach().unwrap();
    std::fs::remove_dir(path).unwrap();
    assert_ne!(workload, launcher);
    assert_eq!(
        workload_namespace,
        Some(reliaburger::onion::identity::KernelIdentity::of_namespace(
            "default"
        ))
    );
    assert_eq!(launcher_namespace, None);
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn agent_retirement_preserves_ownership_when_backend_removal_is_refused() {
    assert!(ebpf_tests_enabled());
    let mut fixture =
        EgressRecoveryFixture::prepare_with_service("backend-retirement", false, true).await;
    let name = fixture.name.clone();
    let name = name.as_str();
    let service = ServiceId::new("default", name);
    let vip = VirtualIP::from_service_id(&service);
    let record = reliaburger::grill::records::record_path(
        &fixture.root.path().join("records"),
        &format!("default__{name}-0"),
    );
    let bpf = BpfServiceMap::new();
    let before = bpf
        .read_backends(&mut *fixture.ebpf.lock().await, vip, 8080)
        .unwrap();
    freeze_egress_map(&*fixture.ebpf.lock().await, "backend_map");
    let first = fixture.retire(name).await;
    let first_record = record.exists();
    let second = fixture.retire(name).await;
    let second_record = record.exists();
    let retained = bpf
        .read_backends(&mut *fixture.ebpf.lock().await, vip, 8080)
        .unwrap();
    fixture.crash().await;
    fixture.ebpf.lock().await.detach().unwrap();
    std::fs::remove_dir(reliaburger::grill::cgroup::cgroup_path("default", name, 0)).unwrap();
    assert!(before.is_some_and(|entry| entry.count == 1));
    assert!(
        first.is_err() && second.is_err(),
        "accepted refused backend retirement: {first:?}, {second:?}"
    );
    assert!(
        first_record && second_record,
        "discarded backend cleanup owner"
    );
    assert!(retained.is_some_and(|entry| entry.count == 1));
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn agent_retirement_confirms_backend_absence_before_forgetting_ownership() {
    assert!(ebpf_tests_enabled());
    let mut fixture =
        EgressRecoveryFixture::prepare_with_service("backend-confirmed", false, true).await;
    let name = fixture.name.clone();
    let name = name.as_str();
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", name));
    let record = reliaburger::grill::records::record_path(
        &fixture.root.path().join("records"),
        &format!("default__{name}-0"),
    );
    fixture.retire(name).await.unwrap();
    fixture.retire(name).await.unwrap();
    let retained_record = record.exists();
    let backend = BpfServiceMap::new()
        .read_backends(&mut *fixture.ebpf.lock().await, vip, 8080)
        .unwrap();
    fixture.crash().await;
    fixture.ebpf.lock().await.detach().unwrap();
    std::fs::remove_dir(reliaburger::grill::cgroup::cgroup_path("default", name, 0)).unwrap();
    assert!(!retained_record);
    assert!(backend.is_none());
}

async fn assert_source_policy_precedes_start() {
    use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
    use reliaburger::grill::{mock::MockGrill, port::PortAllocator};
    use reliaburger::sesame::{egress, firewall};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc, oneshot};
    assert!(ebpf_tests_enabled());
    let kind = "app";
    let root = tempfile::tempdir().unwrap();
    let name = root_app_name(&format!("source-before-{kind}"), root.path());
    let target_name = root_app_name(&format!("source-target-{kind}"), root.path());
    let _cgroups = AppCgroups::new("default", &name);
    let _target_cgroups = AppCgroups::new("backend", &target_name);
    let records = root.path().join("records");
    let ebpf = Arc::new(Mutex::new(
        OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).unwrap(),
    ));
    let grill = MockGrill::new();
    grill.set_honours_cgroup_path(true);
    grill.set_pid(std::process::id());
    let (commands, receiver) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(43400, 43500),
        receiver,
        shutdown.clone(),
        &root.path().join("volumes"),
    );
    agent.set_records_dir(records.clone());
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let task = tokio::spawn(async move { agent.run().await });
    let _tasks = TestTasks::new(shutdown.clone(), vec![task]);
    let target_config = reliaburger::config::Config::parse(&format!(
        "[app.{target_name}]\nimage = 'mock:image'\ncommand = ['sleep', '600']\nnamespace = 'backend'\nport = 8080\n[app.{target_name}.firewall]\nallow_from = ['default/{name}']\n"
    )).unwrap();
    let (target_events, mut target_results) = mpsc::channel(64);
    commands
        .send(AgentCommand::Deploy {
            config: target_config,
            events: target_events,
        })
        .await
        .unwrap();
    while let Some(event) = target_results.recv().await {
        assert!(
            !matches!(event, ApplyEvent::Error { .. }),
            "target deploy failed: {event:?}"
        );
    }
    grill.block_starts();
    let config = reliaburger::config::Config::parse(&format!(
        "[{kind}.{name}]\nimage = 'mock:image'\ncommand = ['sleep', '600']\n"
    ))
    .unwrap();
    let (events, mut results) = mpsc::channel(64);
    commands
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), grill.wait_for_starts(1))
        .await
        .unwrap();
    let path = reliaburger::grill::cgroup::cgroup_path("default", &name, 0);
    let cgroup = egress::cgroup_id_of_path(&path);
    let namespace = if let Some(cgroup) = cgroup {
        firewall::read_cgroup_namespace(&mut ebpf.lock().await.bpf, cgroup).unwrap()
    } else {
        None
    };
    let action = if let Some(cgroup) = cgroup {
        firewall::read_firewall_state(
            &mut ebpf.lock().await.bpf,
            cgroup,
            reliaburger::onion::identity::KernelIdentity::of_service(VirtualIP::from_service_id(
                &ServiceId::new("backend", target_name.as_str()),
            )),
        )
        .unwrap()
        .action
    } else {
        None
    };
    let protected = if let Some(cgroup) = cgroup {
        egress::egress_enforced(&mut ebpf.lock().await.bpf, cgroup).unwrap()
    } else {
        false
    };
    let checkpoint = std::fs::read(records.join("egress-owners.checkpoint"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    grill.release_starts(1);
    let mut failed = false;
    while let Some(event) = results.recv().await {
        failed |= matches!(event, ApplyEvent::Error { .. });
    }
    let (response, result) = oneshot::channel();
    commands
        .send(AgentCommand::Retire {
            app_name: name.clone(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    result.await.unwrap().unwrap();
    let (response, result) = oneshot::channel();
    commands
        .send(AgentCommand::Retire {
            app_name: target_name.clone(),
            namespace: "backend".into(),
            response,
        })
        .await
        .unwrap();
    result.await.unwrap().unwrap();
    shutdown.cancel();
    ebpf.lock().await.detach().unwrap();
    if path.exists() {
        std::fs::remove_dir(path).unwrap();
    }
    let target_path = reliaburger::grill::cgroup::cgroup_path("backend", &target_name, 0);
    if target_path.exists() {
        std::fs::remove_dir(target_path).unwrap();
    }
    assert!(!failed);
    assert_eq!(
        action,
        Some(firewall::FIREWALL_ALLOW),
        "explicit allow rule was missing at start"
    );
    assert!(
        !protected,
        "source-only ownership unexpectedly imposed an egress allowlist"
    );
    let namespace_id = reliaburger::onion::identity::KernelIdentity::of_namespace("default");
    assert_eq!(
        namespace,
        Some(namespace_id),
        "namespace was missing at start"
    );
    let owners = checkpoint
        .as_ref()
        .and_then(|value| value["owners"].as_array())
        .expect("no durable source owner at start");
    assert!(
        owners
            .iter()
            .any(|owner| owner["instance_id"] == format!("default__{name}-0")
                && owner["binding"]["phase"] == "Owned"
                && owner["binding"]["source_namespace"] == namespace_id.to_string()
                && owner["binding"]["cgroup_id"].as_u64() == cgroup)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn source_policy_precedes_portless_application_start() {
    assert_source_policy_precedes_start().await;
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn namespace_retirement_keeps_original_ownership_through_recovery() {
    assert!(ebpf_tests_enabled());
    let mut fixture = EgressRecoveryFixture::deploy("namespace-retirement").await;
    let name = fixture.name.clone();
    let name = name.as_str();
    freeze_egress_map(&*fixture.ebpf.lock().await, "cgroup_namespace_map");
    let first = fixture.retire(name).await;
    let second = fixture.retire(name).await;
    fixture.crash().await;
    let (mut recovered, _, _) = fixture.agent().await;
    let recovery = recovered.adopt_recorded_instances().await;
    let record = reliaburger::grill::records::record_path(
        &fixture.root.path().join("records"),
        &format!("default__{name}-0"),
    );
    let retained_record = record.exists();
    let owners: serde_json::Value = serde_json::from_slice(
        &std::fs::read(fixture.root.path().join("records/egress-owners.checkpoint")).unwrap(),
    )
    .unwrap();
    let retained_owner = owners["owners"]
        .as_array()
        .unwrap()
        .iter()
        .any(|owner| owner["binding"]["phase"] == "Owned");
    fixture.ebpf.lock().await.detach().unwrap();
    std::fs::remove_dir(reliaburger::grill::cgroup::cgroup_path("default", name, 0)).unwrap();
    assert!(first.is_err() && second.is_err() && recovery.is_err());
    assert!(retained_record && retained_owner);
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn namespace_adoption_refuses_missing_original_enforcement() {
    use reliaburger::sesame::{egress, firewall};
    assert!(ebpf_tests_enabled());
    let mut fixture = EgressRecoveryFixture::deploy("namespace-adoption").await;
    let name = fixture.name.clone();
    let name = name.as_str();
    fixture.crash().await;
    let id = reliaburger::grill::InstanceId(format!("default__{name}-0"));
    fixture.grill.set_adopt_result(&id, true);
    let path = reliaburger::grill::cgroup::cgroup_path("default", name, 0);
    let cgroup = egress::cgroup_id_of_path(&path).unwrap();
    firewall::delete_cgroup_namespace_entry(&mut fixture.ebpf.lock().await.bpf, cgroup).unwrap();
    let (mut recovered, _, _) = fixture.agent().await;
    let result = recovered.adopt_recorded_instances().await;
    let killed = fixture
        .grill
        .calls()
        .iter()
        .any(|(operation, instance)| operation == "kill" && instance == &id);
    fixture.grill.set_adopt_result(&id, false);
    recovered.adopt_recorded_instances().await.unwrap();
    fixture.ebpf.lock().await.detach().unwrap();
    std::fs::remove_dir(path).unwrap();
    assert!(result.is_err() && killed);
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn source_namespace_loss_fences_a_live_workload() {
    use reliaburger::sesame::{egress, firewall};
    assert!(ebpf_tests_enabled());
    let mut fixture =
        EgressRecoveryFixture::prepare_with_policy("namespace-live-loss", false, false, false)
            .await;
    let name = fixture.name.clone();
    let name = name.as_str();
    let id = reliaburger::grill::InstanceId(format!("default__{name}-0"));
    let path = reliaburger::grill::cgroup::cgroup_path("default", name, 0);
    let cgroup = egress::cgroup_id_of_path(&path).unwrap();
    firewall::delete_cgroup_namespace_entry(&mut fixture.ebpf.lock().await.bpf, cgroup).unwrap();
    // A hang guard: the agent fences on its next sync tick, which a busy
    // host can delay well past a few ticks' worth of seconds (#2955).
    let stopped = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if reliaburger::grill::Grill::state(&fixture.grill, &id)
                .await
                .unwrap()
                == reliaburger::grill::ContainerState::Stopped
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .is_ok();
    fixture.retire(name).await.unwrap();
    fixture.crash().await;
    fixture.ebpf.lock().await.detach().unwrap();
    std::fs::remove_dir(path).unwrap();
    assert!(
        stopped,
        "continued running without original namespace enforcement"
    );
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn source_namespace_recovery_refuses_an_owner_with_erased_identity() {
    use reliaburger::sesame::{egress, firewall};
    assert!(ebpf_tests_enabled());
    let mut fixture = EgressRecoveryFixture::deploy("namespace-erased-owner").await;
    let name = fixture.name.clone();
    let name = name.as_str();
    fixture.crash().await;
    let id = reliaburger::grill::InstanceId(format!("default__{name}-0"));
    fixture.grill.set_adopt_result(&id, true);
    let path = reliaburger::grill::cgroup::cgroup_path("default", name, 0);
    let cgroup = egress::cgroup_id_of_path(&path).unwrap();
    firewall::delete_cgroup_namespace_entry(&mut fixture.ebpf.lock().await.bpf, cgroup).unwrap();
    let checkpoint = fixture.root.path().join("records/egress-owners.checkpoint");
    let mut document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&checkpoint).unwrap()).unwrap();
    document["owners"][0]["binding"]["source_namespace"] = serde_json::Value::Null;
    std::fs::write(checkpoint, serde_json::to_vec(&document).unwrap()).unwrap();
    let (mut recovered, _, _) = fixture.agent().await;
    let result = recovered.adopt_recorded_instances().await;
    let retained =
        reliaburger::grill::records::record_path(&fixture.root.path().join("records"), &id.0)
            .exists();
    fixture.ebpf.lock().await.detach().unwrap();
    std::fs::remove_dir(path).unwrap();
    assert!(
        result.is_err(),
        "adopted an owner with its namespace identity erased"
    );
    assert!(retained);
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn source_only_checkpoint_failure_prevents_execution() {
    use reliaburger::sesame::{egress, firewall};
    assert!(ebpf_tests_enabled());
    let mut fixture =
        EgressRecoveryFixture::prepare_with_policy("source-checkpoint-failure", true, false, false)
            .await;
    let name = fixture.name.clone();
    let name = name.as_str();
    let started = fixture
        .grill
        .calls()
        .iter()
        .any(|(operation, _)| operation == "start");
    let path = reliaburger::grill::cgroup::cgroup_path("default", name, 0);
    let cgroup = egress::cgroup_id_of_path(&path).unwrap();
    let namespace =
        firewall::read_cgroup_namespace(&mut fixture.ebpf.lock().await.bpf, cgroup).unwrap();
    fixture.crash().await;
    fixture.ebpf.lock().await.detach().unwrap();
    std::fs::remove_dir(path).unwrap();
    assert!(!started && namespace.is_none());
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn source_only_adoption_preserves_namespace_without_an_egress_allowlist() {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::sesame::{egress, firewall};
    assert!(ebpf_tests_enabled());
    let mut fixture =
        EgressRecoveryFixture::prepare_with_policy("source-only-adoption", false, false, false)
            .await;
    let name = fixture.name.clone();
    let name = name.as_str();
    fixture.crash().await;
    let id = reliaburger::grill::InstanceId(format!("default__{name}-0"));
    fixture.grill.set_adopt_result(&id, true);
    let (mut recovered, commands, shutdown) = fixture.agent().await;
    assert_eq!(recovered.adopt_recorded_instances().await.unwrap(), 1);
    let path = reliaburger::grill::cgroup::cgroup_path("default", name, 0);
    let cgroup = egress::cgroup_id_of_path(&path).unwrap();
    let namespace =
        firewall::read_cgroup_namespace(&mut fixture.ebpf.lock().await.bpf, cgroup).unwrap();
    let allowlist = egress::egress_enforced(&mut fixture.ebpf.lock().await.bpf, cgroup).unwrap();
    let task = tokio::spawn(async move { recovered.run().await });
    let (response, result) = tokio::sync::oneshot::channel();
    commands
        .send(AgentCommand::Retire {
            app_name: name.into(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    result.await.unwrap().unwrap();
    shutdown.cancel();
    task.await.unwrap();
    fixture.ebpf.lock().await.detach().unwrap();
    std::fs::remove_dir(path).unwrap();
    assert_eq!(
        namespace,
        Some(reliaburger::onion::identity::KernelIdentity::of_namespace(
            "default"
        ))
    );
    assert!(!allowlist);
}

type InitPolicyStart = (
    String,
    Option<reliaburger::onion::identity::KernelIdentity>,
    bool,
);

/// Supplies an offline BusyBox rootfs while retaining the real owned OCI path.
#[derive(Clone)]
struct InitPolicyGrill {
    runtime: reliaburger::grill::runc::RuncGrill,
    bundles: PathBuf,
    bpf: std::sync::Arc<tokio::sync::Mutex<OnionEbpf>>,
    starts: std::sync::Arc<tokio::sync::Mutex<Vec<InitPolicyStart>>>,
    refuse_init_cleanup: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl reliaburger::grill::Grill for InitPolicyGrill {
    async fn log_stem(&self, id: &reliaburger::grill::InstanceId) -> Option<PathBuf> {
        self.runtime.log_stem(id).await
    }

    async fn adopt(
        &self,
        id: &reliaburger::grill::InstanceId,
        record: &reliaburger::grill::records::InstanceRecord,
    ) -> Result<bool, reliaburger::grill::GrillError> {
        self.runtime.adopt(id, record).await
    }

    async fn retain_network_reference(
        &self,
        id: &reliaburger::grill::InstanceId,
    ) -> Result<
        Option<reliaburger::grill::runc_intent::NetworkReference>,
        reliaburger::grill::GrillError,
    > {
        self.runtime.retain_network_reference(id).await
    }
    async fn network_reference(
        &self,
        id: &reliaburger::grill::InstanceId,
    ) -> Result<
        Option<reliaburger::grill::runc_intent::NetworkReference>,
        reliaburger::grill::GrillError,
    > {
        self.runtime.network_reference(id).await
    }
    async fn release_network_reference(
        &self,
        reference: &reliaburger::grill::runc_intent::NetworkReference,
    ) -> Result<(), reliaburger::grill::GrillError> {
        self.runtime.release_network_reference(reference).await
    }

    async fn create(
        &self,
        id: &reliaburger::grill::InstanceId,
        spec: &reliaburger::grill::OciSpec,
    ) -> Result<(), reliaburger::grill::GrillError> {
        self.runtime.create(id, spec).await?;
        let bin = self.bundles.join(&id.0).join("rootfs/bin");
        tokio::fs::create_dir_all(&bin).await.unwrap();
        tokio::fs::copy("/usr/bin/busybox", bin.join("busybox"))
            .await
            .unwrap();
        tokio::fs::write(self.bundles.join(&id.0).join("rootfs/index.html"), &id.0)
            .await
            .unwrap();
        Ok(())
    }

    async fn start(
        &self,
        id: &reliaburger::grill::InstanceId,
    ) -> Result<(), reliaburger::grill::GrillError> {
        let launches = self.runtime.launch_inventory().await?.unwrap();
        let original = launches
            .iter()
            .find(|launch| launch.instance_id == *id)
            .unwrap();
        let path = original.spec.linux.host_cgroup_path().unwrap();
        let cgroup = reliaburger::sesame::egress::cgroup_id_of_path(&path);
        let mut bpf = self.bpf.lock().await;
        let (namespace, enforced) = if let Some(cgroup) = cgroup {
            (
                reliaburger::sesame::firewall::read_cgroup_namespace(&mut bpf.bpf, cgroup).unwrap(),
                reliaburger::sesame::egress::egress_enforced(&mut bpf.bpf, cgroup).unwrap(),
            )
        } else {
            (None, false)
        };
        drop(bpf);
        self.starts
            .lock()
            .await
            .push((id.0.clone(), namespace, enforced));
        self.runtime.start(id).await
    }

    async fn stop(
        &self,
        id: &reliaburger::grill::InstanceId,
    ) -> Result<(), reliaburger::grill::GrillError> {
        self.runtime.stop(id).await
    }
    async fn kill(
        &self,
        id: &reliaburger::grill::InstanceId,
    ) -> Result<(), reliaburger::grill::GrillError> {
        if id.0.ends_with("init-0")
            && self
                .refuse_init_cleanup
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(reliaburger::grill::GrillError::StateUnavailable {
                instance: id.clone(),
                reason: "injected initialiser cleanup refusal".into(),
            });
        }
        self.runtime.kill(id).await
    }
    async fn state(
        &self,
        id: &reliaburger::grill::InstanceId,
    ) -> Result<reliaburger::grill::ContainerState, reliaburger::grill::GrillError> {
        if id.0.ends_with("init-0")
            && self
                .refuse_init_cleanup
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(reliaburger::grill::GrillError::StateUnavailable {
                instance: id.clone(),
                reason: "injected initialiser inspection refusal".into(),
            });
        }
        self.runtime.state(id).await
    }
    async fn launch_inventory(
        &self,
    ) -> Result<Option<Vec<reliaburger::grill::RuntimeLaunch>>, reliaburger::grill::GrillError>
    {
        self.runtime.launch_inventory().await
    }
    fn runtime_kind(&self) -> reliaburger::grill::records::RuntimeKind {
        self.runtime.runtime_kind()
    }
    fn honours_cgroup_path(&self) -> bool {
        self.runtime.honours_cgroup_path()
    }
    async fn pid(
        &self,
        id: &reliaburger::grill::InstanceId,
    ) -> Result<Option<u32>, reliaburger::grill::GrillError> {
        self.runtime.pid(id).await
    }
    async fn container_ip(&self, id: &reliaburger::grill::InstanceId) -> Option<Ipv4Addr> {
        self.runtime.container_ip(id).await
    }
    async fn exit_code(
        &self,
        id: &reliaburger::grill::InstanceId,
    ) -> Result<Option<i32>, reliaburger::grill::GrillError> {
        self.runtime.exit_code(id).await
    }
    async fn workload_cgroup(
        &self,
        id: &reliaburger::grill::InstanceId,
    ) -> Result<Option<u64>, reliaburger::grill::GrillError> {
        self.runtime.workload_cgroup(id).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root, runc, static BusyBox and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn init_exit_preserves_policy_before_the_next_container_starts() {
    use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
    use reliaburger::grill::{Grill, ImageStore, port::PortAllocator, runc::RuncGrill};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc, oneshot};
    assert!(ebpf_tests_enabled());
    let root = tempfile::tempdir().unwrap();
    let ebpf = Arc::new(Mutex::new(
        OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).unwrap(),
    ));
    let bundles = root.path().join("bundles");
    let runtime = RuncGrill::new(
        bundles.clone(),
        ImageStore::new(root.path().join("images")),
        false,
        root.path().join("runc-state"),
        env!("CARGO_BIN_EXE_bun").into(),
    )
    .unwrap();
    let starts = Arc::new(Mutex::new(Vec::new()));
    let grill = InitPolicyGrill {
        runtime: runtime.clone(),
        bundles,
        bpf: Arc::clone(&ebpf),
        starts: Arc::clone(&starts),
        refuse_init_cleanup: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let (commands, receiver) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let mut agent = test_agent(
        grill,
        PortAllocator::new(43500, 43600),
        receiver,
        shutdown.clone(),
        &root.path().join("volumes"),
    );
    agent.set_records_dir(root.path().join("records"));
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let task = tokio::spawn(async move { agent.run().await });
    let name = root_app_name("init-policy-boundary", root.path());
    let _cgroups = AppCgroups::new("default", &name);
    let config = reliaburger::config::Config::parse(&format!(
        r#"
        [app.{name}]
        image = "/empty-fixture"
        command = ["/bin/busybox", "sleep", "60"]
        [app.{name}.egress]
        allow = ["203.0.113.9:443"]
        [[app.{name}.init]]
        command = ["/bin/busybox", "true"]
        [[app.{name}.init]]
        command = ["/bin/busybox", "true"]
    "#
    ))
    .unwrap();
    let (events, mut results) = mpsc::channel(64);
    commands
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    let mut failures = Vec::new();
    while let Some(event) = results.recv().await {
        if let ApplyEvent::Error { message, .. } = event {
            failures.push(message);
        }
    }
    let observed = starts.lock().await.clone();
    let (response, result) = oneshot::channel();
    commands
        .send(AgentCommand::Retire {
            app_name: name.clone(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    let retired = result.await.unwrap();
    shutdown.cancel();
    task.await.unwrap();
    for launch in runtime.launch_inventory().await.unwrap().unwrap() {
        runtime.kill(&launch.instance_id).await.unwrap();
    }
    ebpf.lock().await.detach().unwrap();
    let cgroup = reliaburger::grill::cgroup::cgroup_path("default", &name, 0);
    if cgroup.exists() {
        std::fs::remove_dir(cgroup).unwrap();
    }
    assert!(failures.is_empty(), "deployment failed: {failures:?}");
    assert!(retired.is_ok(), "retirement failed: {retired:?}");
    assert_eq!(
        observed.len(),
        3,
        "expected two initialisers and the main workload: {observed:?}"
    );
    let namespace = reliaburger::onion::identity::KernelIdentity::of_namespace("default");
    assert!(
        observed
            .iter()
            .all(|(_, source, egress)| *source == Some(namespace) && *egress),
        "policy disappeared between init/main containers: {observed:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root, runc, static BusyBox and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn uncertain_initialiser_preserves_parent_policy_until_confirmed_retirement() {
    use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
    use reliaburger::grill::{Grill, ImageStore, port::PortAllocator, runc::RuncGrill};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc, oneshot};
    assert!(ebpf_tests_enabled());
    let root = tempfile::tempdir().unwrap();
    let ebpf = Arc::new(Mutex::new(
        OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).unwrap(),
    ));
    let bundles = root.path().join("bundles");
    let runtime = RuncGrill::new(
        bundles.clone(),
        ImageStore::new(root.path().join("images")),
        false,
        root.path().join("runc-state"),
        env!("CARGO_BIN_EXE_bun").into(),
    )
    .unwrap();
    let starts = Arc::new(Mutex::new(Vec::new()));
    let grill = InitPolicyGrill {
        runtime: runtime.clone(),
        bundles,
        bpf: Arc::clone(&ebpf),
        starts: Arc::clone(&starts),
        refuse_init_cleanup: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let refusal = Arc::clone(&grill.refuse_init_cleanup);
    refusal.store(true, std::sync::atomic::Ordering::SeqCst);
    let (commands, receiver) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(43500, 43600),
        receiver,
        shutdown.clone(),
        &root.path().join("volumes"),
    );
    agent.set_records_dir(root.path().join("records"));
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    // The runtime never answers about the init, so the deploy gives up on
    // it once its patience runs out (#2293). A short one keeps this fast.
    agent.set_init_wait(reliaburger::bun::agent::InitWait {
        patience: Duration::from_secs(1),
        ..Default::default()
    });
    let task = tokio::spawn(async move { agent.run().await });
    let name = root_app_name("init-retirement-boundary", root.path());
    let _cgroups = AppCgroups::new("default", &name);
    let config = reliaburger::config::Config::parse(&format!(
        r#"
        [app.{name}]
        image = "/empty-fixture"
        command = ["/bin/busybox", "sleep", "60"]
        [app.{name}.egress]
        allow = ["203.0.113.9:443"]
        [[app.{name}.init]]
        command = ["/bin/busybox", "sleep", "60"]
    "#
    ))
    .unwrap();
    let (events, mut results) = mpsc::channel(64);
    commands
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    let mut failures = Vec::new();
    while let Some(event) = results.recv().await {
        if let ApplyEvent::Error { message, .. } = event {
            failures.push(message);
        }
    }
    let observed = starts.lock().await.clone();
    let (response, result) = oneshot::channel();
    commands
        .send(AgentCommand::Retire {
            app_name: name.clone(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    let first = result.await.unwrap();
    let initialiser = reliaburger::grill::InstanceId(observed[0].0.clone());
    let first_state = runtime.state(&initialiser).await.unwrap();
    let path = reliaburger::grill::cgroup::cgroup_path("default", &name, 0);
    let cgroup = reliaburger::sesame::egress::cgroup_id_of_path(&path).unwrap();
    let namespace =
        reliaburger::sesame::firewall::read_cgroup_namespace(&mut ebpf.lock().await.bpf, cgroup)
            .unwrap();
    task.abort();
    let _ = task.await;
    let (_, receiver) = mpsc::channel(64);
    let mut recovered = test_agent(
        grill,
        PortAllocator::new(43500, 43600),
        receiver,
        CancellationToken::new(),
        &root.path().join("volumes"),
    );
    recovered.set_records_dir(root.path().join("records"));
    recovered.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let recovery_refused = recovered.adopt_recorded_instances().await.is_err();
    let recovered_namespace =
        reliaburger::sesame::firewall::read_cgroup_namespace(&mut ebpf.lock().await.bpf, cgroup)
            .unwrap();
    refusal.store(false, std::sync::atomic::Ordering::SeqCst);
    let second = recovered.adopt_recorded_instances().await;
    let second_state = runtime.state(&initialiser).await.unwrap();
    for launch in runtime.launch_inventory().await.unwrap().unwrap() {
        runtime.kill(&launch.instance_id).await.unwrap();
    }
    ebpf.lock().await.detach().unwrap();
    let cgroup = reliaburger::grill::cgroup::cgroup_path("default", &name, 0);
    if cgroup.exists() {
        std::fs::remove_dir(cgroup).unwrap();
    }
    assert!(
        !failures.is_empty(),
        "injected init failure was not reported"
    );
    assert!(
        first.is_err(),
        "parent retired despite uncertain live initialiser"
    );
    assert_eq!(first_state, reliaburger::grill::ContainerState::Running);
    assert_eq!(
        namespace,
        Some(reliaburger::onion::identity::KernelIdentity::of_namespace(
            "default"
        )),
        "parent retirement lifted a live initialiser's policy"
    );
    assert!(
        recovery_refused,
        "unknown initialiser was accepted during recovery"
    );
    assert_eq!(
        recovered_namespace,
        Some(reliaburger::onion::identity::KernelIdentity::of_namespace(
            "default"
        )),
        "recovery lifted policy before all launches stopped"
    );
    assert!(second.is_ok(), "confirmed retry failed: {second:?}");
    assert_eq!(second_state, reliaburger::grill::ContainerState::Stopped);
}

async fn read_runtime_fixture_page(address: SocketAddr) -> anyhow::Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut stream = loop {
            match tokio::net::TcpStream::connect(address).await {
                Ok(stream) => break stream,
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        stream
            .write_all(b"GET / HTTP/1.0\r\nHost: fixture\r\n\r\n")
            .await?;
        let mut response = String::new();
        stream.take(4096).read_to_string(&mut response).await?;
        Ok::<_, anyhow::Error>(response)
    })
    .await?
}

#[test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
fn kernel_lookup_denial_is_not_reported_as_backend_absence() {
    assert!(ebpf_tests_enabled());
    const CHILD: &str = "RELIABURGER_LOOKUP_DENIAL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "kernel_lookup_denial_is_not_reported_as_backend_absence",
                "--ignored",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(
            status.success(),
            "kernel lookup denial was mistaken for absence"
        );
        return;
    }
    let mut ebpf = OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).unwrap();
    let map = reliaburger::onion::ebpf::maps::BpfServiceMap::new();
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", "lookup-denial"));
    assert!(map.read_backends(&mut ebpf, vip, 8080).unwrap().is_none());
    // Deny only this subprocess test thread's BPF syscalls. Closing the map/link
    // descriptors still releases the ephemeral objects after the assertion.
    use nix::libc;
    let mut filter = [
        libc::sock_filter {
            code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16,
            jt: 0,
            jf: 0,
            k: 0,
        },
        libc::sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            jt: 0,
            jf: 1,
            k: libc::SYS_bpf as u32,
        },
        libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_ERRNO | libc::EACCES as u32,
        },
        libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_ALLOW,
        },
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: scalar prctl arguments enable the calling thread's no-new-privileges flag.
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) },
        0
    );
    // SAFETY: program points to a live, correctly sized filter array for this call;
    // the kernel copies it, and the isolated child exits before another test runs.
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) },
        0
    );
    let result = map.read_backends(&mut ebpf, vip, 8080);
    assert!(
        result.is_err(),
        "denied kernel lookup was returned as absence"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root, runc, static BusyBox and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn refused_backend_withdrawal_cannot_redirect_a_vip_to_a_new_workload() {
    check_backend_retirement(None, true, DiscoveryExercise::Disabled).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root, runc, static BusyBox and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn refused_rollout_withdrawal_cannot_retire_the_original_destination() {
    check_backend_retirement(Some("rolling"), true, DiscoveryExercise::Disabled).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root, runc, static BusyBox and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn refused_blue_green_withdrawal_cannot_retire_the_original_destination() {
    check_backend_retirement(Some("blue-green"), true, DiscoveryExercise::Disabled).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root, runc, static BusyBox and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn confirmed_rollout_withdrawal_keeps_the_replacement_reachable() {
    check_backend_retirement(Some("rolling"), false, DiscoveryExercise::Disabled).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root, runc, static BusyBox and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn standalone_discovery_release_allows_confirmed_address_reuse() {
    check_backend_retirement(None, false, DiscoveryExercise::Release).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root, runc, static BusyBox and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn standalone_automatic_restart_replaces_the_original_address_owner() {
    check_backend_retirement(None, false, DiscoveryExercise::Restart).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root, runc, static BusyBox and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn standalone_discovery_recovery_preserves_original_routing_and_cleanup() {
    check_backend_retirement(None, false, DiscoveryExercise::Recover).await;
}

enum DiscoveryExercise {
    Disabled,
    Release,
    Restart,
    Recover,
}

async fn check_backend_retirement(
    strategy: Option<&str>,
    freeze: bool,
    discovery: DiscoveryExercise,
) {
    let durable = !matches!(discovery, DiscoveryExercise::Disabled);
    let restart_original = matches!(discovery, DiscoveryExercise::Restart);
    use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
    use reliaburger::grill::{Grill, ImageStore, InstanceId, port::PortAllocator, runc::RuncGrill};
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc, oneshot};
    assert!(ebpf_tests_enabled());
    let root = tempfile::tempdir().unwrap();
    let ebpf = Arc::new(Mutex::new(
        OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).unwrap(),
    ));
    let bundles = root.path().join("bundles");
    let runtime = RuncGrill::new(
        bundles.clone(),
        ImageStore::new(root.path().join("images")),
        false,
        root.path().join("runc-state"),
        env!("CARGO_BIN_EXE_bun").into(),
    )
    .unwrap();
    let grill = InitPolicyGrill {
        runtime: runtime.clone(),
        bundles,
        bpf: Arc::clone(&ebpf),
        starts: Arc::new(Mutex::new(Vec::new())),
        refuse_init_cleanup: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let (mut commands, receiver) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(43700, 43800),
        receiver,
        shutdown.clone(),
        &root.path().join("volumes"),
    );
    agent.set_records_dir(root.path().join("records"));
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    if durable {
        agent
            .enable_fresh_discovery_ownership(&root.path().join("discovery"))
            .await
            .unwrap();
    }
    let mut services = agent.service_map_watch();
    let mut task = Some(tokio::spawn(async move { agent.run().await }));
    let predecessor = root_app_name("address-predecessor", root.path());
    let successor = root_app_name("address-successor", root.path());
    let _cgroups = [
        AppCgroups::new("default", &predecessor),
        AppCgroups::new("default", &successor),
    ];
    let exercise = async {
        let mut original_address = None;
        for name in [predecessor.as_str(), successor.as_str()] {
            let is_predecessor = name == predecessor;
            let port = if is_predecessor { "port = 8080" } else { "" };
            let config = reliaburger::config::Config::parse(&format!(
                "[app.{name}]\nimage = '/empty-fixture'\ncommand = ['/bin/busybox', 'httpd', '-f', '-p', '8080', '-h', '/']\n{port}\n"
            ))?;
            let (events, mut results) = mpsc::channel(64);
            commands.send(AgentCommand::Deploy { config, events }).await?;
            while let Some(event) = results.recv().await {
                if let ApplyEvent::Error { message, .. } = event { anyhow::bail!(message); }
            }
            let id = InstanceId(format!("default__{name}-0"));
            let ip = runtime.container_ip(&id).await.ok_or_else(|| anyhow::anyhow!("runtime omitted container address"))?;
            if durable {
                if is_predecessor { original_address = Some(ip); }
                else { anyhow::ensure!(original_address == Some(ip), "confirmed release did not make the original address reusable"); }
            }
            let ready = read_runtime_fixture_page(SocketAddr::new(ip.into(), 8080))
                .await.map_err(|error| anyhow::anyhow!("direct {id} ({ip}): {error}"))?;
            anyhow::ensure!(ready.contains(&id.0), "fixture did not serve its own identity");
            if is_predecessor {
                let vip = VirtualIP::from_service_id(&ServiceId::new("default", name));
                let ready = read_runtime_fixture_page(SocketAddr::new(vip.0.into(), 8080))
                    .await.map_err(|error| anyhow::anyhow!("original VIP before retirement: {error}"))?;
                anyhow::ensure!(ready.contains(&id.0), "original VIP did not serve its own identity");
                if matches!(discovery, DiscoveryExercise::Recover) {
                    let original = runtime.network_reference(&id).await?.ok_or_else(|| anyhow::anyhow!("original address hold missing"))?;
                    let original_task = task.take().expect("original controller missing");
                    original_task.abort();
                    let stopped = original_task.await.expect_err("original controller did not stop");
                    anyhow::ensure!(stopped.is_cancelled(), "original controller panicked");
                    let mut foreign = ServiceMap::new();
                    let foreign_id = ServiceId::new("default", "unowned-recovery-fixture");
                    foreign.register(&foreign_id, 8080, None)?;
                    let foreign_entry = foreign.resolve(&foreign_id).unwrap();
                    let map = BpfServiceMap::new();
                    map.update_backends_bpf(&mut *ebpf.lock().await, foreign_entry.vip, foreign_entry.port, foreign_entry)?;
                    for refuse in [true, false] {
                        let (next_commands, receiver) = mpsc::channel(64);
                        let mut recovered = test_agent(grill.clone(), PortAllocator::new(43600, 43700), receiver, shutdown.clone(), &root.path().join("volumes"));
                        recovered.set_records_dir(root.path().join("records"));
                        recovered.set_onion_ebpf(Arc::clone(&ebpf)).await;
                        let recovery = recovered.recover_discovery_ownership(&root.path().join("discovery")).await;
                        if refuse {
                            anyhow::ensure!(recovery.is_err(), "unknown kernel owner was accepted");
                            anyhow::ensure!(runtime.network_reference(&id).await? == Some(original.clone()), "refused recovery changed the original hold");
                            anyhow::ensure!(map.read_backends(&mut *ebpf.lock().await, vip, 8080)?.is_some(), "refused recovery removed original routing");
                            map.remove_backends_bpf(&mut *ebpf.lock().await, foreign_entry.vip, foreign_entry.port)?;
                            continue;
                        }
                        recovery?;
                        anyhow::ensure!(recovered.adopt_recorded_instances().await? == 1, "original runtime was not adopted");
                        services = recovered.service_map_watch();
                        commands = next_commands;
                        task = Some(tokio::spawn(async move { recovered.run().await }));
                    }
                    anyhow::ensure!(runtime.network_reference(&id).await? == Some(original), "recovery changed runtime generation or allocation");
                    let ready = read_runtime_fixture_page(SocketAddr::new(vip.0.into(), 8080)).await?;
                    anyhow::ensure!(ready.contains(&id.0), "recovered original VIP did not reach its runtime");
                }
                if restart_original {
                    let original = runtime.network_reference(&id).await?.ok_or_else(|| anyhow::anyhow!("original address hold missing"))?;
                    runtime.kill(&id).await?;
                    let started = std::time::Instant::now();
                    let mut last = String::from("nothing observed");
                    // Each runtime read takes the instance's lifecycle lock,
                    // as the agent's state sweep and restart steps do, so the
                    // runtime is asked only every 250 ms. A read racing the
                    // restart's create can say it can't tell yet
                    // (`StateUnavailable`), which means look again (#2085).
                    let replacement = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                        loop {
                            let backends = services.borrow().resolve(&ServiceId::new("default", name)).map(|entry| entry.backends.iter().map(|backend| (backend.instance_id.clone(), backend.healthy)).collect::<Vec<_>>());
                            let published = backends.as_ref().is_some_and(|backends| backends.iter().any(|(instance, healthy)| *instance == id.0 && *healthy));
                            let reference = match runtime.network_reference(&id).await {
                                Err(reliaburger::grill::GrillError::StateUnavailable { .. }) => None,
                                reference => reference?,
                            };
                            let state = runtime.state(&id).await;
                            let new_generation = reference.as_ref().is_some_and(|reference| reference.generation != original.generation);
                            let running = matches!(state, Ok(reliaburger::grill::ContainerState::Running));
                            last = format!("at {:?}: new generation {new_generation} ({:?} -> {:?}), published {published} ({backends:?}), state {state:?}", started.elapsed(), original.generation, reference.as_ref().map(|reference| reference.generation.clone()));
                            if let Some(reference) = reference && new_generation && published && running {
                                break Ok::<_, anyhow::Error>(reference);
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        }
                    }).await.map_err(|_| anyhow::anyhow!("restart did not finish in 30 s; last seen {last}"))??;
                    eprintln!("restart finished in {:?}", started.elapsed());
                    let checkpoint: serde_json::Value = serde_json::from_slice(&std::fs::read(root.path().join("discovery/discovery.json"))?)?;
                    let inventory: reliaburger::bun::discovery_owners::DiscoveryInventory = serde_json::from_value(checkpoint["inventory"].clone())?;
                    anyhow::ensure!(inventory.references.len() == 1 && inventory.references[0].reference == replacement && inventory.references[0].phase == reliaburger::bun::discovery_owners::ReferencePhase::Held, "restart did not replace its original durable hold");
                    let ready = read_runtime_fixture_page(SocketAddr::new(vip.0.into(), 8080))
                        .await.map_err(|error| anyhow::anyhow!("replacement through the original VIP: {error}"))?;
                    anyhow::ensure!(ready.contains(&id.0), "replacement is not reachable through the original VIP");
                }
                if freeze {
                    freeze_egress_map(&*ebpf.lock().await, "backend_map");
                }
                if let Some(strategy) = strategy {
                    let config = reliaburger::config::Config::parse(&format!(
                        "[app.{name}]\nimage = '/empty-fixture'\ncommand = ['/bin/busybox', 'httpd', '-f', '-p', '8080', '-h', '/']\nport = 8080\n[app.{name}.deploy]\nstrategy = '{strategy}'\ndrain_timeout = '0s'\n"
                    ))?;
                    let (events, mut results) = mpsc::channel(64);
                    commands.send(AgentCommand::Deploy { config, events }).await?;
                    let mut refused = false;
                    let mut completed = false;
                    while let Some(event) = results.recv().await {
                        match event {
                            ApplyEvent::Error { message, .. } if freeze => {
                                refused |= message.contains("cannot retire backend") || message.contains("cannot publish backend");
                            }
                            ApplyEvent::Error { message, .. } => anyhow::bail!(message),
                            ApplyEvent::Complete { .. } => completed = true,
                            _ => {}
                        }
                    }
                    if freeze {
                        anyhow::ensure!(refused && !completed, "frozen backend rollout was acknowledged");
                        let service = ServiceId::new("default", name);
                        let view = services.borrow().clone();
                        anyhow::ensure!(view.resolve(&service).is_some_and(|entry|
                            entry.backends.iter().all(|backend| backend.instance_id == id.0 || !backend.healthy)),
                            "userspace advertised a replacement whose kernel publication was refused");
                        anyhow::ensure!(runtime.state(&id).await? == reliaburger::grill::ContainerState::Running,
                            "rollout retired the original destination before confirmed backend withdrawal");
                    } else {
                        anyhow::ensure!(completed, "rollout did not complete");
                        // Retired, and possibly forgotten already (#738).
                        anyhow::ensure!(matches!(runtime.state(&id).await,
                            Ok(reliaburger::grill::ContainerState::Stopped) | Err(reliaburger::grill::GrillError::NotFound { .. })),
                            "confirmed rollout did not retire the original destination");
                    }
                } else {
                    let (response, result) = oneshot::channel();
                    commands.send(AgentCommand::Retire { app_name: name.into(), namespace: "default".into(), response }).await?;
                    let retired = result.await?;
                    if durable {
                        retired?;
                        anyhow::ensure!(runtime.network_reference(&id).await?.is_none(), "runtime retained its released reference");
                        let checkpoint: serde_json::Value = serde_json::from_slice(&std::fs::read(root.path().join("discovery/discovery.json"))?)?;
                        let inventory: reliaburger::bun::discovery_owners::DiscoveryInventory = serde_json::from_value(checkpoint["inventory"].clone())?;
                        anyhow::ensure!(inventory.references.is_empty(), "acknowledged release remains in the checkpoint");
                        anyhow::ensure!(inventory.services.is_empty(), "confirmed service retirement remains in the checkpoint");
                    } else {
                        anyhow::ensure!(retired.is_err(), "frozen backend retirement was acknowledged");
                    }
                }
            }
        }
        let vip = VirtualIP::from_service_id(&ServiceId::new("default", predecessor.as_str()));
        let response = read_runtime_fixture_page(SocketAddr::new(vip.0.into(), 8080)).await;
        if durable {
            anyhow::ensure!(response.is_err(), "retired VIP reached a reused address");
            Ok(String::new())
        } else { response.map_err(|error| anyhow::anyhow!("original VIP after refused retirement: {error}")) }
    }.await;
    shutdown.cancel();
    if let Some(task) = task {
        task.await.unwrap();
    }
    let mut owned_cgroups = Vec::new();
    for launch in runtime.launch_inventory().await.unwrap().unwrap() {
        owned_cgroups.extend(launch.spec.linux.host_cgroup_path());
        runtime.kill(&launch.instance_id).await.unwrap();
    }
    ebpf.lock().await.detach().unwrap();
    for launch in runtime.launch_inventory().await.unwrap().unwrap() {
        if let Some(reference) = runtime
            .network_reference(&launch.instance_id)
            .await
            .unwrap()
        {
            runtime.release_network_reference(&reference).await.unwrap();
        }
    }
    for path in owned_cgroups {
        if path.exists() {
            std::fs::remove_dir(path).unwrap();
        }
    }
    retire_identity_mounts(&root.path().join("volumes"));
    let response = exercise.unwrap();
    if durable {
        return;
    }
    assert!(
        !response.contains(&format!("default__{successor}-0")),
        "old VIP served an unrelated replacement: {response}"
    );
    let expected = if freeze {
        format!("default__{predecessor}-0")
    } else {
        format!("default__{predecessor}-g1-0")
    };
    assert!(
        response.contains(&expected),
        "VIP lost its intended endpoint {expected}: {response}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn refused_backend_publication_cannot_report_a_completed_deployment() {
    use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
    use reliaburger::grill::{
        Grill, GrillError, InstanceId, port::PortAllocator, process::ProcessGrill,
    };
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};
    assert!(ebpf_tests_enabled());
    let root = tempfile::tempdir().unwrap();
    let ebpf = Arc::new(Mutex::new(
        OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).unwrap(),
    ));
    freeze_egress_map(&*ebpf.lock().await, "backend_map");
    let (commands, receiver) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let runtime = ProcessGrill::new();
    let mut agent = test_agent(
        runtime.clone(),
        PortAllocator::new(43800, 43900),
        receiver,
        shutdown.clone(),
        &root.path().join("volumes"),
    );
    agent.set_records_dir(root.path().join("records"));
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let task = tokio::spawn(async move { agent.run().await });
    let name = root_app_name("publication-refusal", root.path());
    let config = reliaburger::config::Config::parse(&format!(
        "[app.{name}]\nscript = 'exec sleep 60'\nport = 8080\n"
    ))
    .unwrap();
    let (events, mut results) = mpsc::channel(64);
    commands
        .send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    // A hang guard on the whole deploy's event stream: the refusal comes in
    // about a second, but a busy host can stretch that (#2955).
    let observation = tokio::time::timeout(Duration::from_secs(60), async {
        let mut completed = false;
        let mut failed = false;
        while let Some(event) = results.recv().await {
            completed |= matches!(event, ApplyEvent::Complete { .. });
            if let ApplyEvent::Error { message, .. } = event {
                failed |= message.contains("cannot publish backend");
            }
        }
        (completed, failed)
    })
    .await;
    let record = reliaburger::grill::records::record_path(
        &root.path().join("records"),
        &format!("default__{name}-0"),
    )
    .exists();
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", name.as_str()));
    let backend = BpfServiceMap::new()
        .read_backends(&mut *ebpf.lock().await, vip, 8080)
        .unwrap();
    let runtime_state = runtime
        .state(&InstanceId(format!("default__{name}-0")))
        .await;
    shutdown.cancel();
    task.await.unwrap();
    ebpf.lock().await.detach().unwrap();
    let (completed, failed) = observation.unwrap();
    assert!(
        backend.is_none(),
        "injected backend refusal was ineffective"
    );
    assert!(
        !record && matches!(runtime_state, Err(GrillError::NotFound { .. })),
        "initial publication refusal still launched a workload: record={record}, state={runtime_state:?}"
    );
    assert!(
        !completed && failed,
        "deployment completed without a published kernel backend"
    );
}

async fn check_destination_grant_retirement(frozen: bool) {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::onion::types::{FirewallKey, FirewallValue};
    use reliaburger::sesame::firewall;
    assert!(ebpf_tests_enabled());
    let prefix = if frozen {
        "grant-refused"
    } else {
        "grant-confirmed"
    };
    let mut fixture = EgressRecoveryFixture::prepare_with_service(prefix, false, true).await;
    let name = fixture.name.clone();
    let name = name.as_str();
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", name));
    let source = 0xDEAD_BEEF_CAFE_6401;
    let original = FirewallKey::from_cgroup(
        source,
        reliaburger::onion::identity::KernelIdentity::of_service(vip),
    );
    let unrelated = FirewallKey::from_cgroup(
        source,
        reliaburger::onion::identity::KernelIdentity::of_destination("default", "x"),
    );
    {
        let mut kernel = fixture.ebpf.lock().await;
        // Represent grants retained in the kernel but absent from the agent's
        // transient written-key cache. Destination ownership must still retire them.
        for key in [original, unrelated] {
            firewall::write_firewall_entry(
                &mut kernel.bpf,
                key,
                FirewallValue {
                    action: firewall::FIREWALL_ALLOW,
                },
            )
            .unwrap();
        }
        if frozen {
            freeze_egress_map(&kernel, "firewall_map");
        }
    }
    let first = fixture.retire(name).await;
    let second = fixture.retire(name).await;
    let record_retained = reliaburger::grill::records::record_path(
        &fixture.root.path().join("records"),
        &format!("default__{name}-0"),
    )
    .exists();
    let (response, reply) = tokio::sync::oneshot::channel();
    fixture
        .commands
        .send(AgentCommand::Resolve {
            app_name: name.into(),
            response,
        })
        .await
        .unwrap();
    let service_retained = reply.await.unwrap().is_some();
    let (grant, other_grant) = {
        let mut kernel = fixture.ebpf.lock().await;
        (
            firewall::read_firewall_state(&mut kernel.bpf, source, original.dst)
                .unwrap()
                .action,
            firewall::read_firewall_state(&mut kernel.bpf, source, unrelated.dst)
                .unwrap()
                .action,
        )
    };
    fixture.crash().await;
    fixture.ebpf.lock().await.detach().unwrap();
    std::fs::remove_dir(reliaburger::grill::cgroup::cgroup_path("default", name, 0)).unwrap();
    assert_eq!(
        other_grant,
        Some(firewall::FIREWALL_ALLOW),
        "removed another destination's grant"
    );
    if frozen {
        assert!(
            first.is_err() && second.is_err(),
            "accepted unretired destination grants: {first:?}, {second:?}"
        );
        assert!(
            first
                .unwrap_err()
                .to_string()
                .contains("destination grants")
        );
        assert!(
            second
                .unwrap_err()
                .to_string()
                .contains("destination grants")
        );
        assert!(
            record_retained && service_retained,
            "freed the original destination owner"
        );
        assert_eq!(grant, Some(firewall::FIREWALL_ALLOW));
    } else {
        assert!(first.is_ok() && second.is_ok(), "{first:?}, {second:?}");
        assert!(!record_retained && !service_retained);
        assert_eq!(
            grant, None,
            "service retirement retained an allow grant to a reusable VIP"
        );
    }
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn refused_destination_grant_removal_retains_the_original_service() {
    check_destination_grant_retirement(true).await;
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn confirmed_destination_retirement_removes_only_its_own_grants() {
    check_destination_grant_retirement(false).await;
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn natural_exit_keeps_its_address_while_a_retained_backend_can_reach_it() {
    check_stopped_address_retention(false, false).await;
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn lost_enforcement_stops_execution_even_when_backend_withdrawal_refuses() {
    check_stopped_address_retention(true, false).await;
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn durable_discovery_retains_original_reference_after_controller_loss() {
    check_stopped_address_retention(false, true).await;
}

async fn check_stopped_address_retention(lose_enforcement: bool, durable_discovery: bool) {
    use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
    use reliaburger::grill::{
        ContainerState, Grill, ImageStore, InstanceId, port::PortAllocator, runc::RuncGrill,
    };
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};
    assert!(ebpf_tests_enabled());
    let root = tempfile::tempdir().unwrap();
    let ebpf = Arc::new(Mutex::new(
        OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).unwrap(),
    ));
    let bundles = root.path().join("bundles");
    let runtime = RuncGrill::new(
        bundles.clone(),
        ImageStore::new(root.path().join("images")),
        false,
        root.path().join("runc-state"),
        env!("CARGO_BIN_EXE_bun").into(),
    )
    .unwrap();
    let grill = InitPolicyGrill {
        runtime: runtime.clone(),
        bundles: bundles.clone(),
        bpf: Arc::clone(&ebpf),
        starts: Arc::new(Mutex::new(Vec::new())),
        refuse_init_cleanup: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let (commands, receiver) = mpsc::channel(64);
    let mut agent = test_agent(
        grill.clone(),
        PortAllocator::new(43600, 43700),
        receiver,
        CancellationToken::new(),
        &root.path().join("volumes"),
    );
    agent.set_records_dir(root.path().join("records"));
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    if durable_discovery {
        agent
            .enable_fresh_discovery_ownership(&root.path().join("discovery"))
            .await
            .unwrap();
    }
    let mut task = Some(tokio::spawn(async move { agent.run().await }));
    let predecessor = root_app_name("natural-predecessor", root.path());
    let successor_name = root_app_name("natural-successor", root.path());
    let _cgroups = [
        AppCgroups::new("default", &predecessor),
        AppCgroups::new("default", &successor_name),
    ];
    let old = InstanceId(format!("default__{predecessor}-0"));
    let new = InstanceId(format!("default__{successor_name}-0"));
    let vip = VirtualIP::from_service_id(&ServiceId::new("default", predecessor.as_str()));
    let exercise = async {
        let mut config = reliaburger::config::Config::parse(&format!("[app.{predecessor}]\nimage = '/empty-fixture'\nport = 8080\n"))?;
        config.app.get_mut(&predecessor).unwrap().command = vec![
            "/bin/busybox".into(), "sh".into(), "-c".into(),
            "/bin/busybox httpd -f -p 8080 -h / & server=$!; while [ ! -f /exit-now ]; do /bin/busybox sleep 0.01; done; kill \"$server\"; wait \"$server\"; exit 0".into(),
        ];
        if lose_enforcement {
            config.app.get_mut(&predecessor).unwrap().egress = Some(
                toml::from_str("allow = ['203.0.113.9:443']")?,
            );
        }
        let (events, mut results) = mpsc::channel(64);
        commands.send(AgentCommand::Deploy { config, events }).await?;
        while let Some(event) = results.recv().await {
            if let ApplyEvent::Error { message, .. } = event { anyhow::bail!(message); }
        }
        let original_ip = runtime.container_ip(&old).await.ok_or_else(|| anyhow::anyhow!("original address absent"))?;
        let original = read_runtime_fixture_page(SocketAddr::new(vip.0.into(), 8080)).await?;
        anyhow::ensure!(original.contains(&old.0), "original VIP failed its positive control");
        freeze_egress_map(&*ebpf.lock().await, "backend_map");
        if lose_enforcement {
            let launch = runtime.launch_inventory().await?.unwrap().into_iter()
                .find(|launch| launch.instance_id == old).unwrap();
            let cgroup = reliaburger::sesame::egress::cgroup_id_of_path(
                &launch.spec.linux.host_cgroup_path().unwrap(),
            ).unwrap();
            let mut kernel = ebpf.lock().await;
            anyhow::ensure!(reliaburger::sesame::egress::egress_enforced(&mut kernel.bpf, cgroup)?,
                "positive control had no enforcement");
            reliaburger::sesame::egress::clear_egress_enforced(&mut kernel.bpf, cgroup)?;
            freeze_egress_map(&kernel, "egress_enabled_map");
        } else {
            // Controller loss must not authorise reuse after natural exit.
            let actor = task.take().unwrap();
            actor.abort();
            let _ = actor.await;
            if durable_discovery {
                let reference = runtime.network_reference(&old).await?
                    .ok_or_else(|| anyhow::anyhow!("original runtime hold disappeared"))?;
                let journal = reliaburger::bun::discovery_owners::DiscoveryJournal::open(&root.path().join("discovery"))?;
                anyhow::ensure!(journal.inventory().references.len() == 1,
                    "controller loss has no complete original reference");
                anyhow::ensure!(journal.inventory().references[0].reference == reference,
                    "discovery checkpoint changed the original runtime generation or allocation");
                anyhow::ensure!(journal.inventory().references[0].phase == reliaburger::bun::discovery_owners::ReferencePhase::Held,
                    "controller loss authorised address release");
            }

            tokio::fs::write(bundles.join(&old.0).join("rootfs/exit-now"), b"exit").await?;
        }
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                // Retired, and possibly forgotten already (#738).
                match runtime.state(&old).await {
                    Ok(ContainerState::Stopped) | Err(reliaburger::grill::GrillError::NotFound { .. }) => return Ok::<(), anyhow::Error>(()),
                    Ok(_) => {}
                    Err(error) => return Err(error.into()),
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await??;
        if lose_enforcement {
            anyhow::ensure!(runtime.network_reference(&old).await?.is_some(),
                "security fencing released an unconfirmed network reference");
            let (reply, result) = tokio::sync::oneshot::channel();
            commands.send(AgentCommand::Stop {
                app_name: predecessor.clone(), namespace: "default".into(), response: reply,
            }).await?;
            anyhow::ensure!(result.await?.is_err(), "failed withdrawal was acknowledged as cleanup");
            anyhow::ensure!(reliaburger::grill::records::load_records(&root.path().join("records"))?
                .iter().any(|record| record.instance_id == old.0),
                "security fencing forgot the unretired adoption record");
            let actor = task.take().unwrap();
            actor.abort();
            let _ = actor.await;
        } else {
            anyhow::ensure!(runtime.exit_code(&old).await? == Some(0), "original did not exit naturally");
        }
        let successor: reliaburger::config::app::AppSpec = toml::from_str("image = '/empty-fixture'\ncommand = ['/bin/busybox', 'httpd', '-f', '-p', '8080', '-h', '/']\n")?;
        let cgroup = reliaburger::grill::cgroup::instance_cgroup_path("default", &successor_name, &new)?;
        let spec = reliaburger::grill::oci::generate_oci_spec(&successor_name, "default", &successor, &new.0, None, &cgroup.to_string_lossy(), None, None);
        grill.create(&new, &spec).await?;
        grill.start(&new).await?;
        let successor_ip = runtime.container_ip(&new).await.ok_or_else(|| anyhow::anyhow!("successor address absent"))?;
        let direct = read_runtime_fixture_page(SocketAddr::new(successor_ip.into(), 8080)).await?;
        anyhow::ensure!(direct.contains(&new.0), "successor failed its direct positive control");
        let old_route = read_runtime_fixture_page(SocketAddr::new(vip.0.into(), 8080)).await.ok();
        Ok::<_, anyhow::Error>((original_ip, successor_ip, old_route))
    }.await;
    if let Some(actor) = task.take() {
        actor.abort();
        let _ = actor.await;
    }
    let launches = runtime.launch_inventory().await.unwrap().unwrap();
    let paths: Vec<_> = launches
        .iter()
        .filter_map(|launch| launch.spec.linux.host_cgroup_path())
        .collect();
    for launch in launches {
        runtime.kill(&launch.instance_id).await.unwrap();
    }
    ebpf.lock().await.detach().unwrap();
    for launch in runtime.launch_inventory().await.unwrap().unwrap() {
        if let Some(reference) = runtime
            .network_reference(&launch.instance_id)
            .await
            .unwrap()
        {
            runtime.release_network_reference(&reference).await.unwrap();
        }
    }
    for path in paths {
        if path.exists() {
            std::fs::remove_dir(path).unwrap();
        }
    }
    retire_identity_mounts(&root.path().join("volumes"));
    let (original_ip, successor_ip, old_route) = exercise.unwrap();
    assert!(
        old_route.is_none(),
        "old VIP reached a successor after natural exit: {old_route:?}"
    );
    assert_ne!(
        original_ip, successor_ip,
        "reused an address still held by a backend route"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn refused_health_publication_prevents_restart_and_preserves_ownership() {
    use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
    use reliaburger::grill::{Grill, InstanceId, port::PortAllocator, process::ProcessGrill};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::{Mutex, mpsc, oneshot},
    };
    assert!(ebpf_tests_enabled());
    let root = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let health_port = listener.local_addr().unwrap().port();
    let healthy = Arc::new(AtomicBool::new(true));
    let response_health = Arc::clone(&healthy);
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = [0_u8; 1024];
            if tokio::time::timeout(Duration::from_secs(1), stream.read(&mut request))
                .await
                .is_err()
            {
                continue;
            }
            let status = if response_health.load(Ordering::SeqCst) {
                "200 OK"
            } else {
                "503 Unavailable"
            };
            let response =
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    let ebpf = Arc::new(Mutex::new(
        OnionEbpf::load_embedded(CGROUP_PATH.as_ref()).unwrap(),
    ));
    let runtime = ProcessGrill::new();
    let (commands, receiver) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let mut agent = test_agent(
        runtime.clone(),
        PortAllocator::new(43900, 44000),
        receiver,
        shutdown.clone(),
        &root.path().join("volumes"),
    );
    agent.set_records_dir(root.path().join("records"));
    agent.set_onion_ebpf(Arc::clone(&ebpf)).await;
    let task = tokio::spawn(async move { agent.run().await });
    let name = root_app_name("health-refusal", root.path());
    let id = InstanceId(format!("default__{name}-0"));
    // A hang guard: a quiet host deploys, fails a probe and watches the
    // 2 s window in about 5 s. A loaded VM can take several times that to
    // start the process and run its probes, so the guard is a minute, under
    // nextest's 120 s kill (#2801).
    let exercise = tokio::time::timeout(Duration::from_secs(60), async {
        let config = reliaburger::config::Config::parse(&format!(
            "[app.{name}]\nscript = 'exec sleep 600'\nport = 8080\n[app.{name}.health]\npath = '/'\nport = {health_port}\ninterval = 1\ntimeout = 1\nthreshold_unhealthy = 1\nthreshold_healthy = 1\n"
        ))?;
        let (events, mut results) = mpsc::channel(64);
        commands.send(AgentCommand::Deploy { config, events }).await?;
        while let Some(event) = results.recv().await {
            if let ApplyEvent::Error { message, .. } = event { anyhow::bail!(message); }
        }
        let mut frozen = false;
        let mut unhealthy_since = None;
        loop {
            let (response, result) = oneshot::channel();
            commands.send(AgentCommand::Status { response }).await?;
            let instances = result.await?;
            let instance = instances.iter().find(|instance| instance.id == id.0)
                .ok_or_else(|| anyhow::anyhow!("health owner disappeared"))?;
            if !frozen && instance.is_ready() {
                freeze_egress_map(&*ebpf.lock().await, "backend_map");
                healthy.store(false, Ordering::SeqCst);
                frozen = true;
            }
            anyhow::ensure!(instance.restart_count == 0, "restart began before kernel health withdrawal was confirmed: {instance:?}");
            if frozen && instance.state == "not-ready" {
                let since = unhealthy_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() >= Duration::from_secs(2) { break; }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::ensure!(runtime.state(&id).await? == reliaburger::grill::ContainerState::Running,
            "refused health withdrawal retired the original runtime");
        anyhow::ensure!(reliaburger::grill::records::record_path(&root.path().join("records"), &id.0).exists(),
            "refused health withdrawal lost adoption ownership");
        Ok::<(), anyhow::Error>(())
    }).await;
    shutdown.cancel();
    task.await.unwrap();
    runtime.kill(&id).await.unwrap();
    retire_identity_mounts(&root.path().join("volumes"));
    ebpf.lock().await.detach().unwrap();
    server.abort();
    let _ = server.await;
    exercise.unwrap().unwrap();
}

async fn consumer_kernel_agent(
    root: &std::path::Path,
    ebpf: std::sync::Arc<tokio::sync::Mutex<OnionEbpf>>,
) -> Result<
    (
        tokio::sync::mpsc::Sender<reliaburger::bun::agent::AgentCommand>,
        tokio::task::JoinHandle<()>,
    ),
    reliaburger::bun::BunError,
> {
    use reliaburger::bun::agent::{BunAgent, ClusterHandle};
    let (_, membership_rx) = tokio::sync::watch::channel(Vec::new());
    let (_, snapshot_rx) = tokio::sync::mpsc::channel(1);
    let (commands, receiver) = tokio::sync::mpsc::channel(16);
    let grill = reliaburger::grill::mock::MockGrill::new();
    grill.set_launch_inventory(vec![]).await;
    let mut agent = BunAgent::with_cluster(
        grill,
        reliaburger::grill::port::PortAllocator::new(43600, 43700),
        receiver,
        CancellationToken::new(),
        ClusterHandle {
            local_node_id: reliaburger::meat::NodeId::new("consumer"),
            membership_rx,
            raft_metrics_rx: None,
            council: None,
            snapshot_rx,
            report_wake: Default::default(),
            wrapping_ikm: None,
            partition_blocklists: Default::default(),
            crl_handle: Default::default(),
        },
        "consumer".into(),
    );
    agent.set_records_dir(root.join("records"));
    agent.set_volumes_dir(root.join("volumes"));
    agent.set_onion_ebpf(ebpf).await;
    agent
        .recover_consumer_ownership(
            &root.join("discovery"),
            reliaburger::bun::consumer_owners::ConsumerIdentity {
                node_id: reliaburger::meat::NodeId::new("consumer"),
                cluster_identity: [42; 32],
            },
        )
        .await?;
    Ok((commands, tokio::spawn(async move { agent.run().await })))
}

async fn exercise_consumer_kernel_withdrawal(freeze: bool) {
    use reliaburger::bun::agent::AgentCommand;
    use reliaburger::onion::{
        catalog::{CatalogBackend, EndpointCatalog},
        withdrawal::{EndpointWithdrawalInstruction, ServiceWithdrawal},
    };
    assert!(ebpf_tests_enabled());
    let owned = OwnedPolicyFixture::new();
    let ebpf = std::sync::Arc::new(tokio::sync::Mutex::new(owned.load().unwrap()));
    let (commands, actor) = consumer_kernel_agent(owned.root.path(), ebpf.clone())
        .await
        .unwrap();
    let service = ServiceId::new("default", "remote-consumer");
    let catalog = EndpointCatalog::rebuild([(
        service.clone(),
        8080,
        vec![CatalogBackend {
            execution: None,
            node_id: "producer".into(),
            node_ip: "192.0.2.3".parse().unwrap(),
            host_port: 30001,
            healthy: true,
        }],
    )])
    .unwrap();
    let vip = catalog.resolve(&service).unwrap().vip;
    let instruction = EndpointWithdrawalInstruction {
        generation: 1,
        services: catalog
            .services
            .iter()
            .map(|(id, service)| {
                (
                    id.clone(),
                    ServiceWithdrawal {
                        service: service.clone(),
                        retire_vip: true,
                    },
                )
            })
            .collect(),
    };
    let (response, reply) = tokio::sync::oneshot::channel();
    commands
        .send(AgentCommand::SyncClusterConsumer {
            generation: 1,
            catalog: Box::new(catalog),
            ingress: vec![],
            withdrawals: vec![],
            requested_at_ns: reliaburger::onion::lease::boot_clock_ns(),
            response,
        })
        .await
        .unwrap();
    assert!(reply.await.unwrap().unwrap().published);
    let maps = BpfServiceMap::new();
    assert!(
        maps.read_backends(&mut *ebpf.lock().await, vip, 8080)
            .unwrap()
            .is_some_and(|value| value.count == 1)
    );
    if freeze {
        freeze_egress_map(&*ebpf.lock().await, "backend_map");
    }
    let (response, reply) = tokio::sync::oneshot::channel();
    commands
        .send(AgentCommand::SyncClusterConsumer {
            generation: 2,
            catalog: Box::default(),
            ingress: vec![],
            withdrawals: vec![instruction.clone()],
            requested_at_ns: reliaburger::onion::lease::boot_clock_ns(),
            response,
        })
        .await
        .unwrap();
    let result = reply.await.unwrap();
    actor.abort();
    let _ = actor.await;
    {
        let journal = reliaburger::bun::discovery_owners::DiscoveryJournal::open(
            &owned.root.path().join("discovery"),
        )
        .unwrap();
        let owner = journal.inventory().consumer.as_ref().unwrap();
        assert_eq!(owner.receipts[&1].withdrawal, instruction);
        if freeze {
            assert!(result.is_err());
            assert_eq!(
                owner.receipts[&1].phase,
                reliaburger::bun::consumer_owners::ReceiptPhase::Pending
            );
            assert_eq!(owner.publications.len(), 2);
        } else {
            assert_eq!(result.unwrap().receipts, vec![1]);
            assert_eq!(
                owner.receipts[&1].phase,
                reliaburger::bun::consumer_owners::ReceiptPhase::Ready
            );
            assert_eq!(owner.publications.len(), 1);
            assert!(
                maps.read_backends(&mut *ebpf.lock().await, vip, 8080)
                    .unwrap()
                    .is_none()
            );
        }
    }
    let recovered = consumer_kernel_agent(owned.root.path(), ebpf.clone()).await;
    if freeze {
        assert!(
            recovered.is_err(),
            "recovery acknowledged a refused kernel delete"
        );
    } else {
        let (commands, actor) = recovered.unwrap();
        let (response, reply) = tokio::sync::oneshot::channel();
        commands
            .send(AgentCommand::SyncClusterConsumer {
                generation: 2,
                catalog: Box::default(),
                ingress: vec![],
                withdrawals: vec![instruction],
                requested_at_ns: reliaburger::onion::lease::boot_clock_ns(),
                response,
            })
            .await
            .unwrap();
        assert_eq!(reply.await.unwrap().unwrap().receipts, vec![1]);
        actor.abort();
        let _ = actor.await;
    }
    drop(ebpf);
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn consumer_kernel_withdrawal_recovers_ready_receipt_without_republishing() {
    exercise_consumer_kernel_withdrawal(false).await;
}

#[tokio::test]
#[ignore = "requires Linux root and RELIABURGER_EBPF_TESTS=1; run with make test-linux"]
async fn consumer_kernel_delete_refusal_retains_pending_receipt_across_restart() {
    exercise_consumer_kernel_withdrawal(true).await;
}
