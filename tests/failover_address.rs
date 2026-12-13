//! A failover address on a real layer-2 segment (#2109).
//!
//! Three nodes and a client, each in a network namespace of its own, wired
//! to a Linux bridge in a fifth. Each node runs Bun's holder loop with the
//! real Linux layer (`ip address`, ARP and neighbour discovery on a packet
//! socket) and a TCP server that answers with the node's name. An
//! in-process council stands in for the leader: the record, the contacts
//! and the assigner are the real ones, without Raft and HTTP, which the
//! in-process cluster test in `cluster_failover.rs` covers. A packet socket
//! on the bridge records every ARP or neighbour advertisement for the
//! address, and the client asks the address ten times a second.
//!
//! The holder crashes (its loop stops, its address stays until the kernel's
//! lifetime runs out) and then a holder is switched off (its link goes
//! down). Each time, the client is answered again within the 15 s budget,
//! by another node, and the bridge never sees the new holder's MAC claim
//! the address before the old one has stopped.
//!
//! Needs root and `RELIABURGER_BRIDGE_TESTS=1`, and creates network
//! interfaces, so it runs in a throwaway VM, never the shared one:
//! `make test-failover-bridge`.

#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reliaburger::address::contacts::AddressContacts;
use reliaburger::address::frame::{self, Probed};
use reliaburger::address::layer::LinuxLayer;
use reliaburger::address::types::{ReleaseOutcome, ReleaseRequest};
use reliaburger::address::{
    AddressChange, AddressName, AddressNetwork, AddressPurpose, AddressSpec, FailoverAddresses,
    RenewAnswer, RenewRequest,
};
use reliaburger::bun::addresses::{HolderSettings, HolderTask, LeaderLink};
use reliaburger::meat::NodeId;

/// How long the client may go unanswered after a fault: the exit test's.
const BUDGET: Duration = Duration::from_secs(15);

const NODES: [&str; 3] = ["n1", "n2", "n3"];

fn enabled() -> bool {
    std::env::var("RELIABURGER_BRIDGE_TESTS").is_ok()
}

fn ip(args: &[&str]) {
    let status = Command::new("ip").args(args).status().unwrap();
    assert!(status.success(), "ip {}", args.join(" "));
}

/// The namespaces and the bridge; removed again when dropped.
struct Segment {
    prefix: String,
}

impl Segment {
    fn namespace(&self, name: &str) -> String {
        format!("{}-{name}", self.prefix)
    }

    /// A bridge in its own namespace, and the nodes and a client on it,
    /// each with an address of its own on `subnet` (`10.77.0` or
    /// `2001:db8:77:`).
    fn build(prefix: &str, v6: bool) -> Self {
        let segment = Self {
            prefix: prefix.to_string(),
        };
        let bridge = segment.namespace("br");
        ip(&["netns", "add", &bridge]);
        ip(&["-n", &bridge, "link", "add", "br0", "type", "bridge"]);
        ip(&["-n", &bridge, "link", "set", "br0", "up"]);
        for (index, name) in NODES.iter().chain(["cl"].iter()).enumerate() {
            let namespace = segment.namespace(name);
            ip(&["netns", "add", &namespace]);
            let port = format!("v-{name}");
            ip(&[
                "-n", &bridge, "link", "add", &port, "type", "veth", "peer", "name", "eth0",
                "netns", &namespace,
            ]);
            ip(&["-n", &bridge, "link", "set", &port, "master", "br0", "up"]);
            ip(&["-n", &namespace, "link", "set", "lo", "up"]);
            ip(&["-n", &namespace, "link", "set", "eth0", "up"]);
            let own = if v6 {
                format!("2001:db8:77::{}/64", 11 + index)
            } else {
                format!("10.77.0.{}/24", 11 + index)
            };
            let mut add = vec!["-n", &namespace, "address", "add", &own, "dev", "eth0"];
            if v6 {
                add.push("nodad");
            }
            ip(&add);
        }
        segment
    }

    /// The MAC of `name`'s interface.
    fn mac(&self, name: &str) -> frame::Mac {
        let output = Command::new("ip")
            .args(["-n", &self.namespace(name), "-j", "link", "show", "eth0"])
            .output()
            .unwrap();
        let links: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        frame::parse_mac(links[0]["address"].as_str().unwrap()).unwrap()
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        for name in NODES.iter().chain(["cl", "br"].iter()) {
            let _ = Command::new("ip")
                .args(["netns", "del", &self.namespace(name)])
                .status();
        }
    }
}

/// Run `body` on a thread that has joined network namespace `namespace`.
/// Threads it starts, `ip` and tokio's blocking threads among them, join it
/// too.
fn in_namespace<T: Send + 'static>(
    namespace: String,
    body: impl FnOnce() -> T + Send + 'static,
) -> std::thread::JoinHandle<T> {
    std::thread::spawn(move || {
        let file = File::open(format!("/var/run/netns/{namespace}")).unwrap();
        nix::sched::setns(&file, nix::sched::CloneFlags::CLONE_NEWNET).unwrap();
        body()
    })
}

/// The council, in process: the real record, contacts and assigner.
struct Council {
    addresses: FailoverAddresses,
    contacts: AddressContacts,
}

#[derive(Clone)]
struct Link(Arc<Mutex<Council>>);

impl LeaderLink for Link {
    async fn renew(&self, request: RenewRequest) -> Option<RenewAnswer> {
        let mut council = self.0.lock().unwrap();
        let node = NodeId(request.node_id);
        council
            .contacts
            .record(node.clone(), request.report, Instant::now());
        Some(council.addresses.answer_for(&node))
    }

    async fn release(&self, request: ReleaseRequest) -> Option<ReleaseOutcome> {
        let mut council = self.0.lock().unwrap();
        let change = AddressChange::Release {
            name: request.name,
            node: NodeId(request.node_id),
            generation: request.generation,
            reason: request.reason,
            at_unix_ms: 0,
        };
        Some(match council.addresses.apply(&change) {
            Ok(()) => ReleaseOutcome::Released,
            Err(_) => ReleaseOutcome::AlreadyMoved,
        })
    }
}

/// One node: its holder loop and its server, until `stop` is set.
fn start_node(segment: &Segment, name: &'static str, link: Link, stop: Arc<AtomicBool>) {
    in_namespace(segment.namespace(name), move || {
        // The server answers every connection with the node's name. One
        // dual-stack socket on `[::]` takes IPv4 and IPv6 alike.
        for bind in ["[::]:8080"] {
            let listener = TcpListener::bind(bind).unwrap();
            std::thread::spawn(move || {
                // A crashed node's server keeps answering while its address
                // lingers, until the kernel's lifetime runs out.
                for stream in listener.incoming() {
                    if let Ok(mut stream) = stream {
                        let _ = stream.write_all(name.as_bytes());
                    }
                }
            });
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let mut task = HolderTask::new(
                HolderSettings::new(NodeId(name.to_string())),
                link,
                Arc::new(LinuxLayer::new()),
            );
            // A crash: the loop stops, with no handover.
            while !stop.load(Ordering::SeqCst) {
                task.round().await;
                tokio::time::sleep(reliaburger::address::RENEW_EVERY).await;
            }
        });
    });
}

/// Every ARP or neighbour advertisement that claims `address`, with its MAC
/// and when the bridge saw it.
type Claims = Arc<Mutex<Vec<(Instant, frame::Mac)>>>;

fn sniff(segment: &Segment, address: IpAddr, claims: Claims, stop: Arc<AtomicBool>) {
    in_namespace(segment.namespace("br"), move || {
        let protocol = i32::from((libc::ETH_P_ALL as u16).to_be());
        let socket = socket2::Socket::new(
            socket2::Domain::PACKET,
            socket2::Type::RAW,
            Some(socket2::Protocol::from(protocol)),
        )
        .unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let probed = match address {
            IpAddr::V4(v4) => Probed::V4(v4),
            IpAddr::V6(v6) => Probed::V6(v6),
        };
        let mut buffer = [0u8; 1514];
        while !stop.load(Ordering::SeqCst) {
            let Ok(read) = (&socket).read(&mut buffer) else {
                continue;
            };
            // `own` is all zeros: every claim counts.
            if let Some(mac) = frame::conflict_in(&buffer[..read], probed, [0; 6]) {
                claims.lock().unwrap().push((Instant::now(), mac));
            }
        }
    });
}

/// Who answered the client at each try, ten times a second.
type Answers = Arc<Mutex<Vec<(Instant, Option<String>)>>>;

fn ask(segment: &Segment, address: IpAddr, answers: Answers, stop: Arc<AtomicBool>) {
    in_namespace(segment.namespace("cl"), move || {
        let target = SocketAddr::new(address, 8080);
        while !stop.load(Ordering::SeqCst) {
            let answer = TcpStream::connect_timeout(&target, Duration::from_millis(300))
                .ok()
                .and_then(|mut stream| {
                    stream
                        .set_read_timeout(Some(Duration::from_millis(300)))
                        .ok()?;
                    let mut name = String::new();
                    stream.read_to_string(&mut name).ok()?;
                    (!name.is_empty()).then_some(name)
                });
            answers.lock().unwrap().push((Instant::now(), answer));
            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

/// The node answering now, waiting up to `within` for one other than
/// `not`.
fn wait_for_answer_from_other(answers: &Answers, not: &[&str], within: Duration) -> String {
    let deadline = Instant::now() + within;
    loop {
        if let Some((_, Some(name))) = answers.lock().unwrap().last()
            && !not.contains(&name.as_str())
        {
            return name.clone();
        }
        assert!(
            Instant::now() < deadline,
            "nobody but {not:?} answered within {within:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The longest stretch since `from` with no answer.
fn longest_gap(answers: &Answers, from: Instant) -> Duration {
    let answers = answers.lock().unwrap();
    let mut gap = Duration::ZERO;
    let mut last_answered = from;
    for (at, answer) in answers.iter().filter(|(at, _)| *at >= from) {
        if answer.is_some() {
            gap = gap.max(at.saturating_duration_since(last_answered));
            last_answered = *at;
        }
    }
    gap
}

/// After `fault`, the new holder's first claim came after the old
/// holder's last one: never two MACs answering at once.
fn assert_claims_handed_over(claims: &Claims, fault: Instant, old: frame::Mac, new: frame::Mac) {
    let claims = claims.lock().unwrap();
    let old_last = claims
        .iter()
        .filter(|(at, mac)| *at >= fault && *mac == old)
        .map(|(at, _)| *at)
        .max();
    let new_first = claims
        .iter()
        .filter(|(at, mac)| *at >= fault && *mac == new)
        .map(|(at, _)| *at)
        .min()
        .expect("the new holder never announced the address");
    if let Some(old_last) = old_last {
        assert!(
            old_last < new_first,
            "the old holder answered {:?} after the new one first did",
            old_last - new_first
        );
    }
}

fn run(prefix: &str, network: &str, v6: bool) {
    let segment = Segment::build(prefix, v6);
    let network: AddressNetwork = network.parse().unwrap();
    let council = Arc::new(Mutex::new(Council {
        addresses: FailoverAddresses::default(),
        contacts: AddressContacts::new(),
    }));
    let start = Instant::now();
    council.lock().unwrap().contacts.observe_term(1, start);
    let link = Link(Arc::clone(&council));
    let stops: Vec<Arc<AtomicBool>> = NODES.iter().map(|_| Arc::default()).collect();
    for (name, stop) in NODES.iter().zip(&stops) {
        start_node(&segment, name, link.clone(), Arc::clone(stop));
    }
    let done = Arc::new(AtomicBool::new(false));
    let claims: Claims = Arc::default();
    sniff(
        &segment,
        network.address,
        Arc::clone(&claims),
        Arc::clone(&done),
    );
    let answers: Answers = Arc::default();
    ask(
        &segment,
        network.address,
        Arc::clone(&answers),
        Arc::clone(&done),
    );

    // The leader's loop, once a second.
    let leader_done = Arc::clone(&done);
    let leader = Arc::clone(&council);
    std::thread::spawn(move || {
        while !leader_done.load(Ordering::SeqCst) {
            {
                let mut council = leader.lock().unwrap();
                let changes = reliaburger::address::assign::assign(
                    &council.addresses,
                    &council.contacts,
                    &NodeId("leader".into()),
                    Instant::now(),
                    0,
                );
                for change in changes {
                    let _ = council.addresses.apply(&change);
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });

    let name: AddressName = "front".parse().unwrap();
    council
        .lock()
        .unwrap()
        .addresses
        .apply(&AddressChange::Declare {
            name,
            spec: AddressSpec {
                network,
                serves: AddressPurpose::Ingress,
            },
        })
        .unwrap();
    let first = wait_for_answer_from_other(&answers, &[], BUDGET);
    eprintln!("{prefix}: {first} answers for {}", network.address);
    let index = |name: &str| NODES.iter().position(|node| *node == name).unwrap();

    // 1. The holder crashes: its loop stops and its address lingers until
    //    the kernel's lifetime runs out; the leader waits out the lease.
    let crash = Instant::now();
    stops[index(&first)].store(true, Ordering::SeqCst);
    let second = wait_for_answer_from_other(&answers, &[first.as_str()], BUDGET);
    let gap = longest_gap(&answers, crash);
    eprintln!("{prefix}: after a crash, {second} answered; longest gap {gap:?}");
    assert!(gap <= BUDGET, "{gap:?}");
    assert_claims_handed_over(&claims, crash, segment.mac(&first), segment.mac(&second));

    // 2. The new holder is switched off: its link goes down with its loop.
    let off = Instant::now();
    stops[index(&second)].store(true, Ordering::SeqCst);
    ip(&[
        "-n",
        &segment.namespace(&second),
        "link",
        "set",
        "eth0",
        "down",
    ]);
    let third = wait_for_answer_from_other(&answers, &[first.as_str(), second.as_str()], BUDGET);
    let gap = longest_gap(&answers, off);
    eprintln!("{prefix}: after a switch-off, {third} answered; longest gap {gap:?}");
    assert!(gap <= BUDGET, "{gap:?}");
    assert_claims_handed_over(&claims, off, segment.mac(&second), segment.mac(&third));

    done.store(true, Ordering::SeqCst);
    for stop in &stops {
        stop.store(true, Ordering::SeqCst);
    }
    std::thread::sleep(Duration::from_millis(500));
}

#[test]
#[ignore = "requires root, RELIABURGER_BRIDGE_TESTS=1 and a throwaway VM; run with make test-failover-bridge"]
fn an_ipv4_address_moves_on_a_real_bridge_when_its_holder_crashes_or_is_switched_off() {
    assert!(
        enabled(),
        "set RELIABURGER_BRIDGE_TESTS=1 in a throwaway VM, as root"
    );
    run("rbfa4", "10.77.0.50/24", false);
}

#[test]
#[ignore = "requires root, RELIABURGER_BRIDGE_TESTS=1 and a throwaway VM; run with make test-failover-bridge"]
fn an_ipv6_address_moves_on_a_real_bridge_when_its_holder_crashes_or_is_switched_off() {
    assert!(
        enabled(),
        "set RELIABURGER_BRIDGE_TESTS=1 in a throwaway VM, as root"
    );
    run("rbfa6", "2001:db8:77::50/64", true);
}
