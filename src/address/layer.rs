//! The node-side work on a failover address: probe, add, announce, remove
//! (#2109).
//!
//! [`AddressLayer`] is the seam between the holder's decisions and the
//! kernel. [`LinuxLayer`] does the real work: `ip address` for the address,
//! with a valid lifetime so the kernel removes it by itself if Bun stops
//! refreshing it, and an `AF_PACKET` socket for the ARP and neighbour
//! discovery frames. [`RecordingLayer`] is the fake the in-process tests
//! use: it records every call and honours lifetimes like the kernel does.
//!
//! The calls block (a probe listens for up to a second), so the node task
//! runs them on `spawn_blocking`.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::types::{AddressNetwork, AddressNetworkOnInterface};

/// One of the node's interface addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceAddress {
    /// The interface's name.
    pub interface: String,
    /// The address.
    pub address: IpAddr,
    /// Its prefix length.
    pub prefix: u8,
    /// Whether it has the shape Bun gives a failover address: a host
    /// prefix, a valid lifetime that runs out, and a preferred lifetime of
    /// zero. Only such an address is Bun's to sweep; a node's own `/32`
    /// (a WireGuard or Tailscale address, say) lives for ever.
    pub managed: bool,
}

impl InterfaceAddress {
    /// The address and prefix, as a renewal reports them.
    pub fn as_report(&self) -> AddressNetworkOnInterface {
        AddressNetworkOnInterface {
            address: self.address,
            prefix: self.prefix,
        }
    }

    /// Whether this is a host address (`/32` or `/128`), the shape a
    /// failover address is added in.
    pub fn is_host(&self) -> bool {
        match self.address {
            IpAddr::V4(_) => self.prefix == 32,
            IpAddr::V6(_) => self.prefix == 128,
        }
    }
}

/// What a probe heard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// Nobody else answered.
    Clear,
    /// Another device answered, with this MAC.
    Conflict(String),
}

/// A failure of the node-side work.
#[derive(Debug, thiserror::Error)]
pub enum LayerError {
    /// A command failed.
    #[error("{command}: {detail}")]
    Command {
        /// What was run.
        command: String,
        /// What went wrong.
        detail: String,
    },
    /// A socket call failed.
    #[error("{operation}")]
    Socket {
        /// What was being done.
        operation: &'static str,
        /// The error.
        source: std::io::Error,
    },
    /// No interface to put the address on.
    #[error("no interface on {0}")]
    NoInterface(AddressNetwork),
    /// This host can't hold addresses.
    #[error("{0}")]
    Unsupported(String),
}

/// The node-side work on failover addresses.
pub trait AddressLayer: Send + Sync + 'static {
    /// The node's interface addresses.
    fn interfaces(&self) -> Result<Vec<InterfaceAddress>, LayerError>;
    /// Check whether another device answers for `network`'s address.
    fn probe(&self, network: &AddressNetwork, interface: &str) -> Result<ProbeOutcome, LayerError>;
    /// Put the address on `interface` as a host address that the kernel
    /// removes by itself after `lifetime`. Adding it again moves the expiry.
    fn add(
        &self,
        network: &AddressNetwork,
        interface: &str,
        lifetime: Duration,
    ) -> Result<(), LayerError>;
    /// Announce the address once: a gratuitous ARP, or an unsolicited
    /// neighbour advertisement.
    fn announce(&self, network: &AddressNetwork, interface: &str) -> Result<(), LayerError>;
    /// Take the address off `interface`. Removing an absent address is not
    /// an error.
    fn remove(&self, network: &AddressNetwork, interface: &str) -> Result<(), LayerError>;
    /// Probe for `network` and listen for the whole probe, returning every
    /// hardware address that answered, lowercase. A node that doesn't hold
    /// the address runs this to see who answers for it.
    fn observe(
        &self,
        network: &AddressNetwork,
        interface: &str,
    ) -> Result<Vec<String>, LayerError> {
        let _ = (network, interface);
        Err(LayerError::Unsupported(
            "observing addresses needs Linux".into(),
        ))
    }
    /// The hardware addresses of this host's Ethernet interfaces,
    /// lowercase.
    fn macs(&self) -> Result<Vec<String>, LayerError> {
        Ok(Vec::new())
    }
}

/// The most hardware addresses one observation keeps. A LAN has a handful
/// of devices that could answer for one address; more is someone forging
/// replies, and a renewal mustn't grow with them.
pub const MAX_ANSWERS: usize = 16;

/// Keep `mac` among the answers heard, once, while fewer than
/// [`MAX_ANSWERS`] are kept. Returns whether it's among them.
pub fn note_answer(heard: &mut std::collections::BTreeSet<String>, mac: String) -> bool {
    if heard.contains(&mac) {
        return true;
    }
    if heard.len() >= MAX_ANSWERS {
        return false;
    }
    heard.insert(mac)
}

/// The Ethernet hardware addresses in `ip -j link show`'s output,
/// lowercase, without duplicates (a bond's members share one).
pub fn parse_link_macs(json: &[u8]) -> Result<Vec<String>, serde_json::Error> {
    #[derive(Deserialize)]
    struct Link {
        #[serde(default)]
        link_type: Option<String>,
        #[serde(default)]
        address: Option<String>,
    }
    let links: Vec<Link> = serde_json::from_slice(json)?;
    let mut macs: Vec<String> = links
        .into_iter()
        .filter(|link| link.link_type.as_deref() == Some("ether"))
        .filter_map(|link| link.address)
        .map(|mac| mac.to_lowercase())
        .collect();
    macs.sort();
    macs.dedup();
    Ok(macs)
}

/// Put `network` on `interface` until `lease_until`, working the lifetime
/// out now, just before the kernel is told: a stall between deciding and
/// adding (a stopped process, a frozen cgroup, a paused VM) must not set a
/// lifetime that outlives the lease. If the lease has ended by the time the
/// call returns, the address comes straight off again. Returns whether the
/// address is on.
///
/// The lease and the kernel's lifetime are measured on clocks that both
/// stop while the machine is suspended, so a suspend stretches both alike;
/// the leader's clock doesn't stop, and a node that wakes from a long
/// suspend has already lost the address on the leader's side. Its next
/// renewal says so.
pub fn add_until<L: AddressLayer + ?Sized>(
    layer: &L,
    network: &AddressNetwork,
    interface: &str,
    lease_until: Instant,
) -> Result<bool, LayerError> {
    let lifetime = lease_until.saturating_duration_since(Instant::now());
    // Under a whole second left: leave the kernel's earlier, shorter
    // lifetime alone rather than round it up.
    if lifetime.as_secs() == 0 {
        return Ok(false);
    }
    layer.add(network, interface, lifetime)?;
    if Instant::now() >= lease_until {
        layer.remove(network, interface)?;
        return Ok(false);
    }
    Ok(true)
}

/// The interface to put `network` on: the one `named` by `[ingress]
/// address_interface`, else the one with an address of its own on the
/// segment.
pub fn pick_interface(
    interfaces: &[InterfaceAddress],
    network: &AddressNetwork,
    named: Option<&str>,
) -> Option<String> {
    if let Some(named) = named {
        return Some(named.to_string());
    }
    interfaces
        .iter()
        .find(|own| {
            !own.is_host() && own.address != network.address && network.contains(own.address)
        })
        .map(|own| own.interface.clone())
}

/// One interface as `ip -j address show` prints it.
#[derive(Debug, Deserialize)]
struct IpLink {
    ifname: String,
    #[serde(default)]
    addr_info: Vec<IpAddressInfo>,
}

#[derive(Debug, Deserialize)]
struct IpAddressInfo {
    local: Option<IpAddr>,
    prefixlen: Option<u8>,
    valid_life_time: Option<u64>,
    preferred_life_time: Option<u64>,
}

/// What `ip -j` prints for a lifetime of "forever".
const FOREVER: u64 = u32::MAX as u64;

/// Parse `ip -j address show`.
pub fn parse_ip_addresses(json: &[u8]) -> Result<Vec<InterfaceAddress>, serde_json::Error> {
    let links: Vec<IpLink> = serde_json::from_slice(json)?;
    Ok(links
        .into_iter()
        .flat_map(|link| {
            let interface = link.ifname;
            link.addr_info.into_iter().filter_map(move |info| {
                let address = info.local?;
                let prefix = info.prefixlen?;
                let host = prefix == if address.is_ipv4() { 32 } else { 128 };
                let expires = info.valid_life_time.is_some_and(|valid| valid < FOREVER);
                Some(InterfaceAddress {
                    interface: interface.clone(),
                    address,
                    prefix,
                    managed: host && expires && info.preferred_life_time == Some(0),
                })
            })
        })
        .filter(|own| !own.address.is_loopback())
        .collect())
}

/// One call [`RecordingLayer`] saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayerCall {
    /// `probe`.
    Probe(IpAddr),
    /// `add`, with the lifetime in whole seconds.
    Add(IpAddr, u64),
    /// `announce`.
    Announce(IpAddr),
    /// `remove`.
    Remove(IpAddr),
}

#[derive(Debug, Default)]
struct Recorded {
    interfaces: Vec<InterfaceAddress>,
    present: BTreeMap<IpAddr, Instant>,
    conflicts: BTreeMap<IpAddr, String>,
    answers: BTreeMap<IpAddr, Vec<String>>,
    macs: Vec<String>,
    calls: Vec<LayerCall>,
    interface_reads: usize,
    fail_removes: bool,
    probe_delay: Duration,
}

/// A fake [`AddressLayer`] for tests: it records every call, keeps the
/// addresses "on the interface" until removed or until their lifetime runs
/// out, as the kernel does, and answers probes with conflicts the test sets.
#[derive(Debug, Default)]
pub struct RecordingLayer {
    recorded: Mutex<Recorded>,
}

impl RecordingLayer {
    /// A fake host with these interface addresses.
    pub fn new(interfaces: Vec<InterfaceAddress>) -> Self {
        Self {
            recorded: Mutex::new(Recorded {
                interfaces,
                ..Recorded::default()
            }),
        }
    }

    // The fake's lock is a `std::sync::Mutex`: every call is synchronous
    // and short, and none is held across an `.await`.
    fn with<T>(&self, f: impl FnOnce(&mut Recorded) -> T) -> T {
        let mut recorded = match self.recorded.lock() {
            Ok(recorded) => recorded,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut recorded)
    }

    /// Make every probe take this long, as a hung packet socket would.
    pub fn set_probe_delay(&self, delay: Duration) {
        self.with(|recorded| recorded.probe_delay = delay);
    }

    /// Make every `remove` fail, as `ip` can.
    pub fn fail_removes(&self, fail: bool) {
        self.with(|recorded| recorded.fail_removes = fail);
    }

    /// Make probes for `address` hear `mac`.
    pub fn set_conflict(&self, address: IpAddr, mac: &str) {
        self.with(|recorded| recorded.conflicts.insert(address, mac.to_string()));
    }

    /// Make `observe` for `address` hear these hardware addresses.
    pub fn set_answers(&self, address: IpAddr, macs: &[&str]) {
        let macs = macs.iter().map(|mac| mac.to_string()).collect();
        self.with(|recorded| recorded.answers.insert(address, macs));
    }

    /// This fake host's own hardware addresses.
    pub fn set_macs(&self, macs: &[&str]) {
        let macs = macs.iter().map(|mac| mac.to_string()).collect();
        self.with(|recorded| recorded.macs = macs);
    }

    /// Whether `address` is on the interface now, as the kernel would say.
    pub fn is_present(&self, address: IpAddr) -> bool {
        self.with(|recorded| {
            recorded
                .present
                .get(&address)
                .is_some_and(|expires| Instant::now() < *expires)
        })
    }

    /// Every call so far.
    pub fn calls(&self) -> Vec<LayerCall> {
        self.with(|recorded| recorded.calls.clone())
    }

    /// How many times the interfaces were listed (`ip` on a real node).
    pub fn interface_reads(&self) -> usize {
        self.with(|recorded| recorded.interface_reads)
    }
}

impl AddressLayer for RecordingLayer {
    fn interfaces(&self) -> Result<Vec<InterfaceAddress>, LayerError> {
        Ok(self.with(|recorded| {
            recorded.interface_reads += 1;
            let now = Instant::now();
            let mut interfaces = recorded.interfaces.clone();
            for (address, expires) in &recorded.present {
                if now < *expires {
                    interfaces.push(InterfaceAddress {
                        interface: "fake0".into(),
                        address: *address,
                        prefix: if address.is_ipv4() { 32 } else { 128 },
                        managed: true,
                    });
                }
            }
            interfaces
        }))
    }

    fn probe(
        &self,
        network: &AddressNetwork,
        _interface: &str,
    ) -> Result<ProbeOutcome, LayerError> {
        let delay = self.with(|recorded| recorded.probe_delay);
        std::thread::sleep(delay);
        Ok(self.with(|recorded| {
            recorded.calls.push(LayerCall::Probe(network.address));
            match recorded.conflicts.get(&network.address) {
                Some(mac) => ProbeOutcome::Conflict(mac.clone()),
                None => ProbeOutcome::Clear,
            }
        }))
    }

    fn add(
        &self,
        network: &AddressNetwork,
        _interface: &str,
        lifetime: Duration,
    ) -> Result<(), LayerError> {
        self.with(|recorded| {
            recorded
                .calls
                .push(LayerCall::Add(network.address, lifetime.as_secs()));
            recorded
                .present
                .insert(network.address, Instant::now() + lifetime);
        });
        Ok(())
    }

    fn announce(&self, network: &AddressNetwork, _interface: &str) -> Result<(), LayerError> {
        self.with(|recorded| recorded.calls.push(LayerCall::Announce(network.address)));
        Ok(())
    }

    fn observe(
        &self,
        network: &AddressNetwork,
        _interface: &str,
    ) -> Result<Vec<String>, LayerError> {
        let delay = self.with(|recorded| recorded.probe_delay);
        std::thread::sleep(delay);
        Ok(self.with(|recorded| {
            recorded.calls.push(LayerCall::Probe(network.address));
            recorded
                .answers
                .get(&network.address)
                .cloned()
                .unwrap_or_default()
        }))
    }

    fn macs(&self) -> Result<Vec<String>, LayerError> {
        Ok(self.with(|recorded| recorded.macs.clone()))
    }

    fn remove(&self, network: &AddressNetwork, _interface: &str) -> Result<(), LayerError> {
        self.with(|recorded| {
            recorded.calls.push(LayerCall::Remove(network.address));
            if recorded.fail_removes {
                return Err(LayerError::Command {
                    command: "ip address del".into(),
                    detail: "the fake was told to fail".into(),
                });
            }
            recorded.present.remove(&network.address);
            Ok(())
        })
    }
}

/// The layer on a host that can't hold addresses: it lists no interfaces
/// and refuses everything. The node reports why it can't hold one, so the
/// leader never grants it any.
#[derive(Debug, Default)]
pub struct UnsupportedLayer;

impl AddressLayer for UnsupportedLayer {
    fn interfaces(&self) -> Result<Vec<InterfaceAddress>, LayerError> {
        Ok(Vec::new())
    }

    fn probe(&self, _: &AddressNetwork, _: &str) -> Result<ProbeOutcome, LayerError> {
        Err(LayerError::Unsupported(
            "failover addresses need Linux".into(),
        ))
    }

    fn add(&self, _: &AddressNetwork, _: &str, _: Duration) -> Result<(), LayerError> {
        Err(LayerError::Unsupported(
            "failover addresses need Linux".into(),
        ))
    }

    fn announce(&self, _: &AddressNetwork, _: &str) -> Result<(), LayerError> {
        Err(LayerError::Unsupported(
            "failover addresses need Linux".into(),
        ))
    }

    fn remove(&self, _: &AddressNetwork, _: &str) -> Result<(), LayerError> {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub use linux::LinuxLayer;

#[cfg(target_os = "linux")]
mod linux {
    use std::net::IpAddr;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::{AddressLayer, InterfaceAddress, LayerError, ProbeOutcome, parse_ip_addresses};
    use crate::address::frame::{self, ETHERTYPE_ARP, ETHERTYPE_IPV6, Mac, Probed};
    use crate::address::types::AddressNetwork;

    /// How long a probe listens for another device's answer.
    const PROBE_WAIT: Duration = Duration::from_millis(1000);

    /// The real thing: `ip address` and an `AF_PACKET` socket. Needs
    /// `CAP_NET_ADMIN` and `CAP_NET_RAW`, which a rootful Bun has.
    #[derive(Debug, Default)]
    pub struct LinuxLayer;

    impl LinuxLayer {
        /// The real layer.
        pub fn new() -> Self {
            Self
        }
    }

    fn run_ip(args: &[&str]) -> Result<Vec<u8>, LayerError> {
        let output =
            Command::new("ip")
                .args(args)
                .output()
                .map_err(|error| LayerError::Command {
                    command: format!("ip {}", args.join(" ")),
                    detail: error.to_string(),
                })?;
        if !output.status.success() {
            return Err(LayerError::Command {
                command: format!("ip {}", args.join(" ")),
                detail: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(output.stdout)
    }

    /// The interface's MAC, as the kernel reports it in this thread's
    /// network namespace. Not `/sys/class/net`: sysfs shows the namespace
    /// it was mounted in, so a Bun in a namespace of its own would announce
    /// the address at another interface's MAC (the bridge test found it).
    fn mac_of(interface: &str) -> Result<Mac, LayerError> {
        let json = run_ip(&["-j", "link", "show", "dev", interface])?;
        let invalid = |detail: String| LayerError::Command {
            command: format!("ip -j link show dev {interface}"),
            detail,
        };
        let links: serde_json::Value =
            serde_json::from_slice(&json).map_err(|error| invalid(error.to_string()))?;
        let text = links[0]["address"]
            .as_str()
            .ok_or_else(|| invalid("no address".into()))?;
        frame::parse_mac(text).ok_or_else(|| invalid(format!("not a MAC: {text}")))
    }

    /// A raw `AF_PACKET` socket bound to one interface and one EtherType.
    struct PacketSocket {
        fd: OwnedFd,
        address: libc::sockaddr_ll,
    }

    impl PacketSocket {
        fn open(interface: &str, ethertype: u16) -> Result<Self, LayerError> {
            let index =
                nix::net::if_::if_nametoindex(interface).map_err(|error| LayerError::Socket {
                    operation: "find the interface",
                    source: std::io::Error::from(error),
                })?;
            let protocol = ethertype.to_be();
            // SAFETY: `socket` takes plain integers and returns a new file
            // descriptor or -1; no memory is shared with the kernel.
            let raw = unsafe {
                libc::socket(
                    libc::AF_PACKET,
                    libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                    i32::from(protocol),
                )
            };
            if raw < 0 {
                return Err(LayerError::Socket {
                    operation: "open a packet socket",
                    source: std::io::Error::last_os_error(),
                });
            }
            // SAFETY: `raw` is a descriptor `socket` just returned, owned by
            // nobody else, so `OwnedFd` may close it.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            // SAFETY: `sockaddr_ll` is plain old data; all-zero is valid.
            let mut address: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
            address.sll_family = libc::AF_PACKET as u16;
            address.sll_protocol = protocol;
            address.sll_ifindex = i32::try_from(index).unwrap_or(i32::MAX);
            address.sll_halen = 6;
            // SAFETY: `address` is a valid `sockaddr_ll` and the length we
            // pass is its size; the kernel only reads it.
            let bound = unsafe {
                libc::bind(
                    fd.as_raw_fd(),
                    std::ptr::from_ref(&address).cast::<libc::sockaddr>(),
                    std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
                )
            };
            if bound < 0 {
                return Err(LayerError::Socket {
                    operation: "bind the packet socket",
                    source: std::io::Error::last_os_error(),
                });
            }
            Ok(Self { fd, address })
        }

        fn send(&self, frame: &[u8]) -> Result<(), LayerError> {
            let mut to = self.address;
            to.sll_addr[..6].copy_from_slice(&frame[0..6]);
            // SAFETY: `frame` is valid for `frame.len()` bytes and `to` is a
            // valid `sockaddr_ll`; the kernel only reads both.
            let sent = unsafe {
                libc::sendto(
                    self.fd.as_raw_fd(),
                    frame.as_ptr().cast(),
                    frame.len(),
                    0,
                    std::ptr::from_ref(&to).cast::<libc::sockaddr>(),
                    std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
                )
            };
            if sent < 0 {
                return Err(LayerError::Socket {
                    operation: "send a frame",
                    source: std::io::Error::last_os_error(),
                });
            }
            Ok(())
        }

        /// Wait up to `wait` for one frame; `None` on timeout.
        fn receive(&self, buffer: &mut [u8], wait: Duration) -> Result<Option<usize>, LayerError> {
            let mut poll = libc::pollfd {
                fd: self.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let millis = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
            // SAFETY: `poll` points at one valid `pollfd`, and we pass 1.
            let ready = unsafe { libc::poll(&mut poll, 1, millis) };
            if ready < 0 {
                return Err(LayerError::Socket {
                    operation: "wait for a frame",
                    source: std::io::Error::last_os_error(),
                });
            }
            if ready == 0 {
                return Ok(None);
            }
            // SAFETY: `buffer` is valid for writes of `buffer.len()` bytes.
            let read = unsafe {
                libc::recv(
                    self.fd.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    0,
                )
            };
            if read < 0 {
                return Err(LayerError::Socket {
                    operation: "read a frame",
                    source: std::io::Error::last_os_error(),
                });
            }
            Ok(Some(usize::try_from(read).unwrap_or(0)))
        }
    }

    impl AddressLayer for LinuxLayer {
        fn interfaces(&self) -> Result<Vec<InterfaceAddress>, LayerError> {
            let json = run_ip(&["-j", "address", "show"])?;
            parse_ip_addresses(&json).map_err(|error| LayerError::Command {
                command: "ip -j address show".into(),
                detail: error.to_string(),
            })
        }

        fn probe(
            &self,
            network: &AddressNetwork,
            interface: &str,
        ) -> Result<ProbeOutcome, LayerError> {
            let mac = mac_of(interface)?;
            let (socket, probe, probed) = match network.address {
                IpAddr::V4(address) => (
                    PacketSocket::open(interface, ETHERTYPE_ARP)?,
                    frame::arp_probe(mac, address).to_vec(),
                    Probed::V4(address),
                ),
                IpAddr::V6(address) => (
                    PacketSocket::open(interface, ETHERTYPE_IPV6)?,
                    frame::neighbour_probe(mac, address).to_vec(),
                    Probed::V6(address),
                ),
            };
            socket.send(&probe)?;
            let deadline = Instant::now() + PROBE_WAIT;
            let mut buffer = [0u8; 1514];
            let mut resent = false;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(ProbeOutcome::Clear);
                }
                // A second probe halfway, in case the first was lost.
                if !resent && left <= PROBE_WAIT / 2 {
                    socket.send(&probe)?;
                    resent = true;
                }
                let wait = if resent { left } else { left - PROBE_WAIT / 2 };
                let Some(read) = socket.receive(&mut buffer, wait)? else {
                    continue;
                };
                if let Some(theirs) = frame::conflict_in(&buffer[..read], probed, mac) {
                    return Ok(ProbeOutcome::Conflict(frame::format_mac(&theirs)));
                }
            }
        }

        fn observe(
            &self,
            network: &AddressNetwork,
            interface: &str,
        ) -> Result<Vec<String>, LayerError> {
            let mac = mac_of(interface)?;
            let (socket, probe, probed) = match network.address {
                IpAddr::V4(address) => (
                    PacketSocket::open(interface, ETHERTYPE_ARP)?,
                    frame::arp_probe(mac, address).to_vec(),
                    Probed::V4(address),
                ),
                IpAddr::V6(address) => (
                    PacketSocket::open(interface, ETHERTYPE_IPV6)?,
                    frame::neighbour_probe(mac, address).to_vec(),
                    Probed::V6(address),
                ),
            };
            socket.send(&probe)?;
            let deadline = Instant::now() + PROBE_WAIT;
            let mut buffer = [0u8; 1514];
            let mut heard = std::collections::BTreeSet::new();
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(heard.into_iter().collect());
                }
                let Some(read) = socket.receive(&mut buffer, left)? else {
                    continue;
                };
                if let Some(theirs) = frame::conflict_in(&buffer[..read], probed, mac) {
                    super::note_answer(&mut heard, frame::format_mac(&theirs));
                }
            }
        }

        fn macs(&self) -> Result<Vec<String>, LayerError> {
            let json = run_ip(&["-j", "link", "show"])?;
            super::parse_link_macs(&json).map_err(|error| LayerError::Command {
                command: "ip -j link show".into(),
                detail: error.to_string(),
            })
        }

        fn add(
            &self,
            network: &AddressNetwork,
            interface: &str,
            lifetime: Duration,
        ) -> Result<(), LayerError> {
            // Whole seconds, rounded down, so the kernel's fence never
            // outlives the lease.
            let seconds = lifetime.as_secs();
            if seconds == 0 {
                return self.remove(network, interface);
            }
            let host = format!("{}/{}", network.address, network.host_prefix());
            let valid = seconds.to_string();
            // `preferred_lft 0` marks the address deprecated: it still
            // receives, but the kernel never picks it as the source of a
            // connection this node opens, so Bun's own traffic keeps the
            // node's own address.
            let mut args = vec![
                "address",
                "replace",
                &host,
                "dev",
                interface,
                "valid_lft",
                &valid,
                "preferred_lft",
                "0",
            ];
            if network.address.is_ipv6() {
                // The probe already did duplicate address detection.
                args.push("nodad");
            }
            run_ip(&args).map(|_| ())
        }

        fn announce(&self, network: &AddressNetwork, interface: &str) -> Result<(), LayerError> {
            let mac = mac_of(interface)?;
            match network.address {
                IpAddr::V4(address) => PacketSocket::open(interface, ETHERTYPE_ARP)?
                    .send(&frame::arp_announcement(mac, address)),
                IpAddr::V6(address) => PacketSocket::open(interface, ETHERTYPE_IPV6)?
                    .send(&frame::neighbour_advertisement(mac, address)),
            }
        }

        fn remove(&self, network: &AddressNetwork, interface: &str) -> Result<(), LayerError> {
            let host = format!("{}/{}", network.address, network.host_prefix());
            match run_ip(&["address", "del", &host, "dev", interface]) {
                Ok(_) => Ok(()),
                // Already gone: the kernel's lifetime ran out, or networkd
                // took it.
                // iproute2 says "ipv4: Address not found" or "ipv6:
                // address not found", and older ones "Cannot assign
                // requested address".
                Err(LayerError::Command { detail, .. })
                    if detail.to_lowercase().contains("address not found")
                        || detail.contains("Cannot assign requested address")
                        || detail.contains("does not exist") =>
                {
                    Ok(())
                }
                Err(error) => Err(error),
            }
        }
    }
}

/// The real layer against a real kernel (#2109), in a network namespace of
/// the test's own so nothing on the host changes: its loopback is the only
/// interface, and it goes when the test's thread ends.
#[cfg(all(test, target_os = "linux"))]
mod netns_tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn netns_tests_enabled() -> bool {
        std::env::var("RELIABURGER_NETNS_TESTS").is_ok()
    }

    /// Run `body` on a thread that has moved into a fresh network
    /// namespace. `unshare` moves only the calling thread, and the `ip`
    /// commands it forks inherit its namespace.
    fn in_fresh_netns(body: impl FnOnce() + Send + 'static) {
        std::thread::spawn(move || {
            nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNET)
                .expect("unshare a network namespace (needs root)");
            let up = std::process::Command::new("ip")
                .args(["link", "set", "lo", "up"])
                .status()
                .unwrap();
            assert!(up.success());
            body();
        })
        .join()
        .unwrap();
    }

    fn present(layer: &LinuxLayer, network: &AddressNetwork) -> bool {
        layer
            .interfaces()
            .unwrap()
            .iter()
            .any(|own| own.address == network.address && own.is_host())
    }

    #[test]
    #[ignore = "requires Linux root and RELIABURGER_NETNS_TESTS=1; run with make test-linux"]
    fn netns_failover_address_expires_by_itself_when_its_lifetime_runs_out() {
        assert!(
            netns_tests_enabled(),
            "set RELIABURGER_NETNS_TESTS=1 after provisioning Linux network tools and root access"
        );
        in_fresh_netns(|| {
            let layer = LinuxLayer::new();
            let network: AddressNetwork = "198.51.100.50/24".parse().unwrap();
            layer.add(&network, "lo", Duration::from_secs(2)).unwrap();
            let added = Instant::now();
            assert!(present(&layer, &network));
            while present(&layer, &network) {
                assert!(
                    added.elapsed() < Duration::from_secs(10),
                    "the kernel kept an address whose lifetime ran out"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            let gone = added.elapsed();
            // The kernel fence must never run *early*, and how late it
            // runs is what MARGIN has to cover.
            eprintln!("a 2 s lifetime ended after {gone:?}");
            assert!(gone >= Duration::from_millis(1_900), "{gone:?}");
            assert!(
                gone <= Duration::from_secs(2) + crate::address::MARGIN,
                "the kernel removed the address {gone:?} after a 2 s lifetime, later than MARGIN covers"
            );
        });
    }

    #[test]
    #[ignore = "requires Linux root and RELIABURGER_NETNS_TESTS=1; run with make test-linux"]
    fn netns_failover_address_adds_refreshes_and_removes_v4_and_v6() {
        assert!(
            netns_tests_enabled(),
            "set RELIABURGER_NETNS_TESTS=1 after provisioning Linux network tools and root access"
        );
        in_fresh_netns(|| {
            let layer = LinuxLayer::new();
            for text in ["198.51.100.50/24", "2001:db8::50/64"] {
                let network: AddressNetwork = text.parse().unwrap();
                layer.add(&network, "lo", Duration::from_secs(60)).unwrap();
                assert!(present(&layer, &network), "{text} after add");
                // A refresh is the same call, and doesn't fail on an
                // address that's already there.
                layer.add(&network, "lo", Duration::from_secs(30)).unwrap();
                assert!(present(&layer, &network), "{text} after refresh");
                layer.remove(&network, "lo").unwrap();
                assert!(!present(&layer, &network), "{text} after remove");
                // Removing what's already gone is not an error.
                layer.remove(&network, "lo").unwrap();
                // A lifetime under a second adds nothing.
                layer
                    .add(&network, "lo", Duration::from_millis(500))
                    .unwrap();
                assert!(
                    !present(&layer, &network),
                    "{text} with no whole second left"
                );
            }
        });
    }

    #[test]
    #[ignore = "requires Linux root and RELIABURGER_NETNS_TESTS=1; run with make test-linux"]
    fn netns_failover_address_probes_and_announces_through_a_packet_socket() {
        assert!(
            netns_tests_enabled(),
            "set RELIABURGER_NETNS_TESTS=1 after provisioning Linux network tools and root access"
        );
        in_fresh_netns(|| {
            let layer = LinuxLayer::new();
            for text in ["198.51.100.50/24", "2001:db8::50/64"] {
                let network: AddressNetwork = text.parse().unwrap();
                // Nobody else is on this loopback, and our own frames,
                // looped back, are not a conflict.
                layer.announce(&network, "lo").unwrap();
                assert_eq!(layer.probe(&network, "lo").unwrap(), ProbeOutcome::Clear);
            }
        });
    }

    /// #2109: a node that doesn't hold an address listens the whole probe
    /// for every device answering; its own looped-back frames aren't one.
    /// A namespace with only loopback has no Ethernet MAC to report.
    #[test]
    #[ignore = "requires Linux root and RELIABURGER_NETNS_TESTS=1; run with make test-linux"]
    fn netns_failover_address_observes_who_answers_and_lists_the_nodes_macs() {
        assert!(
            netns_tests_enabled(),
            "set RELIABURGER_NETNS_TESTS=1 after provisioning Linux network tools and root access"
        );
        in_fresh_netns(|| {
            let layer = LinuxLayer::new();
            for text in ["198.51.100.50/24", "2001:db8::50/64"] {
                let network: AddressNetwork = text.parse().unwrap();
                assert_eq!(layer.observe(&network, "lo").unwrap(), Vec::<String>::new());
            }
            assert_eq!(layer.macs().unwrap(), Vec::<String>::new());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own(interface: &str, address: &str, prefix: u8) -> InterfaceAddress {
        InterfaceAddress {
            interface: interface.into(),
            address: address.parse().unwrap(),
            prefix,
            managed: false,
        }
    }

    #[test]
    fn the_interface_is_the_one_on_the_segment() {
        let interfaces = vec![
            own("wg0", "10.9.0.2", 24),
            own("enp1s0", "192.168.1.11", 24),
            own("enp1s0", "2001:db8::11", 64),
        ];
        let v4: AddressNetwork = "192.168.1.50/24".parse().unwrap();
        let v6: AddressNetwork = "2001:db8::50/64".parse().unwrap();
        assert_eq!(
            pick_interface(&interfaces, &v4, None).as_deref(),
            Some("enp1s0")
        );
        assert_eq!(
            pick_interface(&interfaces, &v6, None).as_deref(),
            Some("enp1s0")
        );
        let elsewhere: AddressNetwork = "172.16.0.50/24".parse().unwrap();
        assert_eq!(pick_interface(&interfaces, &elsewhere, None), None);
        assert_eq!(
            pick_interface(&interfaces, &elsewhere, Some("br0")).as_deref(),
            Some("br0")
        );
    }

    #[test]
    fn a_held_failover_address_is_not_the_nodes_own() {
        // Only the failover address itself is on the segment: that's no
        // interface to put it on.
        let interfaces = vec![own("enp1s0", "192.168.1.50", 32)];
        let v4: AddressNetwork = "192.168.1.50/24".parse().unwrap();
        assert_eq!(pick_interface(&interfaces, &v4, None), None);
    }

    #[test]
    fn ip_json_parses_into_interface_addresses() {
        let json = br#"[
            {"ifindex":1,"ifname":"lo","addr_info":[{"family":"inet","local":"127.0.0.1","prefixlen":8}]},
            {"ifindex":2,"ifname":"enp1s0","addr_info":[
                {"family":"inet","local":"192.168.1.11","prefixlen":24,"valid_life_time":86000},
                {"family":"inet","local":"192.168.1.50","prefixlen":32,"valid_life_time":4,"preferred_life_time":0},
                {"family":"inet6","local":"fe80::1","prefixlen":64}
            ]},
            {"ifindex":3,"ifname":"down0"}
        ]"#;
        let parsed = parse_ip_addresses(json).unwrap();
        let mut failover = own("enp1s0", "192.168.1.50", 32);
        failover.managed = true;
        assert_eq!(
            parsed,
            vec![
                own("enp1s0", "192.168.1.11", 24),
                failover,
                own("enp1s0", "fe80::1", 64),
            ]
        );
        assert!(parsed[1].is_host());
    }

    /// A node's own `/32`, a WireGuard or Tailscale address that lives for
    /// ever, isn't Bun's to sweep, even if it matches a declared address.
    #[test]
    fn only_an_address_shaped_like_bun_adds_them_is_managed() {
        let json = br#"[{"ifname":"wg0","addr_info":[
            {"family":"inet","local":"100.64.0.5","prefixlen":32,"valid_life_time":4294967295,"preferred_life_time":4294967295},
            {"family":"inet","local":"100.64.0.6","prefixlen":32,"valid_life_time":30,"preferred_life_time":30},
            {"family":"inet","local":"100.64.0.7","prefixlen":24,"valid_life_time":4,"preferred_life_time":0},
            {"family":"inet6","local":"2001:db8::50","prefixlen":128,"valid_life_time":4,"preferred_life_time":0}
        ]}]"#;
        let managed: Vec<bool> = parse_ip_addresses(json)
            .unwrap()
            .iter()
            .map(|own| own.managed)
            .collect();
        assert_eq!(managed, [false, false, false, true]);
    }

    /// #2109: the leader tells the holder's answers from another device's
    /// by the holder's own hardware addresses: every Ethernet link's, not
    /// loopback's, lowercase, once each.
    #[test]
    fn the_node_reports_each_ethernet_mac_once() {
        let json = br#"[
            {"ifname":"lo","link_type":"loopback","address":"00:00:00:00:00:00"},
            {"ifname":"enp1s0","link_type":"ether","address":"52:54:00:AB:CD:01"},
            {"ifname":"bond0","link_type":"ether","address":"52:54:00:ab:cd:01"},
            {"ifname":"wg0","link_type":"none"},
            {"ifname":"wlan0","link_type":"ether","address":"52:54:00:ab:cd:02"}
        ]"#;
        assert_eq!(
            parse_link_macs(json).unwrap(),
            ["52:54:00:ab:cd:01", "52:54:00:ab:cd:02"]
        );
    }

    /// #2109 review: forged ARP or neighbour replies can't make a renewal
    /// carry more than [`MAX_ANSWERS`] hardware addresses, and each is kept
    /// once.
    #[test]
    fn the_answers_an_observation_keeps_are_capped_and_unique() {
        let mut heard = std::collections::BTreeSet::new();
        assert!(note_answer(&mut heard, "aa:bb:cc:dd:ee:01".into()));
        assert!(note_answer(&mut heard, "aa:bb:cc:dd:ee:01".into()));
        assert_eq!(heard.len(), 1);
        for i in 0..100 {
            note_answer(&mut heard, format!("aa:bb:cc:dd:ef:{i:02x}"));
        }
        assert_eq!(heard.len(), MAX_ANSWERS);
        assert!(!note_answer(&mut heard, "aa:bb:cc:dd:ff:ff".into()));
    }

    /// A layer whose `add` takes as long as a stalled `ip` would.
    struct SlowLayer {
        inner: RecordingLayer,
        stall: Duration,
    }

    impl AddressLayer for SlowLayer {
        fn interfaces(&self) -> Result<Vec<InterfaceAddress>, LayerError> {
            self.inner.interfaces()
        }
        fn probe(&self, n: &AddressNetwork, i: &str) -> Result<ProbeOutcome, LayerError> {
            self.inner.probe(n, i)
        }
        fn add(&self, n: &AddressNetwork, i: &str, lifetime: Duration) -> Result<(), LayerError> {
            std::thread::sleep(self.stall);
            self.inner.add(n, i, lifetime)
        }
        fn announce(&self, n: &AddressNetwork, i: &str) -> Result<(), LayerError> {
            self.inner.announce(n, i)
        }
        fn remove(&self, n: &AddressNetwork, i: &str) -> Result<(), LayerError> {
            self.inner.remove(n, i)
        }
    }

    /// The lifetime is worked out when the kernel is told, so a stall
    /// between deciding and adding can't stretch it past the lease; and an
    /// address added after the lease ended comes straight off again.
    #[test]
    fn an_add_that_stalls_past_the_lease_leaves_nothing_on() {
        let network: AddressNetwork = "192.168.1.50/24".parse().unwrap();
        let layer = SlowLayer {
            inner: RecordingLayer::new(vec![]),
            stall: Duration::from_millis(1_500),
        };
        // A whole second left when decided, none by the time `ip` returns.
        let lease_until = Instant::now() + Duration::from_millis(1_200);
        assert!(!add_until(&layer, &network, "fake0", lease_until).unwrap());
        assert!(!layer.inner.is_present(network.address));
        // A lease that has already ended never reaches the kernel.
        let calls = layer.inner.calls().len();
        assert!(!add_until(&layer, &network, "fake0", Instant::now()).unwrap());
        assert_eq!(layer.inner.calls().len(), calls);
        // An ordinary add gets what's left of the lease, in whole seconds.
        let quick = RecordingLayer::new(vec![]);
        let lease_until = Instant::now() + Duration::from_millis(4_500);
        assert!(add_until(&quick, &network, "fake0", lease_until).unwrap());
        assert_eq!(quick.calls(), [LayerCall::Add(network.address, 4)]);
    }

    #[test]
    fn the_fake_drops_an_address_when_its_lifetime_runs_out() {
        let layer = RecordingLayer::new(vec![]);
        let network: AddressNetwork = "192.168.1.50/24".parse().unwrap();
        layer.add(&network, "fake0", Duration::ZERO).unwrap();
        assert!(!layer.is_present(network.address));
        layer
            .add(&network, "fake0", Duration::from_secs(5))
            .unwrap();
        assert!(layer.is_present(network.address));
        layer.remove(&network, "fake0").unwrap();
        assert!(!layer.is_present(network.address));
    }
}
