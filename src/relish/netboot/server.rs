//! Start the three servers, run them for `--for`, then stop.

use std::io::IsTerminal;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{Mutex, mpsc};

use super::artefacts::{self, Artefacts};
use super::dhcp::{self, DhcpContext, ListenPort};
use super::http::{self, HttpState};
use super::installed::{
    InstallTickets, InstalledMachine, InstalledRecord, RECORD_FILE, REINSTALL_HOLD, chain_script,
};
use super::interface::{self, Interface, udp_socket};
use super::netlog::{self, NETLOG_PORT, SharedPeers, StreamLogs};
use super::tftp::{self, Outcome, TftpFiles, TftpSettings};
use super::wipe::{self, DiskSession, Question};
use super::{DhcpSetup, IpxeBuild, Log, MacAddress, NetbootError, NetbootOptions};

/// How long to listen for the LAN's DHCP server and another ProxyDHCP
/// before starting. dnsmasq, which many home routers run, pings an address
/// for about three seconds before offering it, so two seconds missed it.
const PROBE_WAIT: Duration = Duration::from_secs(5);

/// Check the artefacts, make sure no other netboot server is answering,
/// then serve until `options.duration` passes or Ctrl-C.
pub async fn run(options: NetbootOptions) -> Result<(), NetbootError> {
    let interface = interface::find(&options.interface)?;
    let artefacts = Arc::new(check_artefacts(&options).await?);
    let server = interface.address;
    let files = Arc::new(tftp_files(
        &artefacts,
        options.ipxe,
        &options.directory,
        server,
        options.http_port,
    )?);
    check_the_network(&interface, options.dhcp).await?;

    let any = Ipv4Addr::UNSPECIFIED;
    // With the DHCP server on this machine, it owns UDP 67 and sends PXE
    // clients to 4011, so there's nothing for us to hear on 67.
    let dhcp_socket = match options.dhcp {
        DhcpSetup::Router => Some(udp_socket(
            "DHCP",
            SocketAddrV4::new(any, dhcp::DHCP_SERVER_PORT),
            Some(&interface),
        )?),
        DhcpSetup::ThisMachine => None,
    };
    let proxy_socket = udp_socket(
        "ProxyDHCP",
        SocketAddrV4::new(any, dhcp::PROXY_DHCP_PORT),
        Some(&interface),
    )?;
    let tftp_socket = udp_socket("TFTP", SocketAddrV4::new(server, tftp::TFTP_PORT), None)?;
    let listener = TcpListener::bind(SocketAddrV4::new(server, options.http_port))
        .await
        .map_err(|e| interface::bind_error("HTTP", options.http_port, e))?;
    let netlog_socket = match options.stream_logs {
        Some(shown) => Some((
            udp_socket(
                "the boot log listener",
                SocketAddrV4::new(server, NETLOG_PORT),
                None,
            )?,
            shown,
        )),
        None => None,
    };
    // BLOCKING-OK: relish netboot: read once at start, before it serves anything
    let record = InstalledRecord::load(&options.directory.join(RECORD_FILE))?;

    print_summary(&options, &interface, &artefacts, &record);
    let log: Log = Arc::new(|line| println!("{}", stamped(time_of_day(), &line)));
    let context = Arc::new(DhcpContext {
        server,
        http_port: options.http_port,
        architectures: artefacts.architectures.keys().copied().collect(),
        allowed: options.allowed.clone(),
    });
    let peers = SharedPeers::default();
    let state = Arc::new(HttpState {
        artefacts,
        server,
        port: options.http_port,
        installed: Mutex::new(record),
        allowed: options.allowed.clone(),
        reinstall: options.reinstall,
        reinstall_again: options.reinstall_again,
        reinstalled: Mutex::new(Vec::new()),
        wipe: options.wipe.clone(),
        operator: operator(),
        question_timeout: wipe::QUESTION_TIMEOUT,
        disks: Mutex::new(DiskSession::default()),
        installs: Mutex::new(InstallTickets::default()),
        netlog: options
            .stream_logs
            .map(|_| SocketAddrV4::new(server, NETLOG_PORT)),
        peers: peers.clone(),
        log: log.clone(),
    });
    let http_state = state.clone();

    let (dhcp_context, dhcp_log, dhcp_peers) = (context.clone(), log.clone(), peers.clone());
    let dhcp_task = async move {
        match dhcp_socket {
            Some(socket) => {
                dhcp_loop(socket, ListenPort::Dhcp, dhcp_context, dhcp_log, dhcp_peers).await
            }
            // Never finishes, so the select! below never picks it.
            None => std::future::pending().await,
        }
    };
    let proxy_task = dhcp_loop(
        proxy_socket,
        ListenPort::ProxyDhcp,
        context,
        log.clone(),
        peers.clone(),
    );
    // Its lines go through the same `log` as the servers' own, so they
    // print the same way, among them.
    let directory = options.directory.clone();
    let netlog_log = log.clone();
    let netlog_task = async move {
        match netlog_socket {
            Some((socket, shown)) => {
                netlog::listen(socket, peers, Some(directory), shown, netlog_log).await
            }
            None => std::future::pending().await,
        }
    };
    let tftp_log = log.clone();
    let tftp_task = tftp::serve(
        tftp_socket,
        files,
        TftpSettings::default(),
        move |peer, name, outcome| log_transfer(&tftp_log, peer, name, outcome),
    );
    let http_task = axum::serve(listener, http::service(http_state));

    // Ctrl-C and --for end the run; a server that stops ends it as a
    // failure, so the exit status says so.
    let stopped = tokio::select! {
        _ = tokio::signal::ctrl_c() => Ok("stopped".to_string()),
        stopped = time_is_up(&state, options.duration, &log) => Ok(stopped),
        result = dhcp_task => Err(failed("DHCP", result)),
        result = proxy_task => Err(failed("ProxyDHCP", result)),
        result = tftp_task => Err(failed("TFTP", result)),
        result = http_task => Err(failed("HTTP", result)),
        result = netlog_task => Err(failed("boot log", result)),
    };
    log(format!("relish netboot: {}", stopped?));
    Ok(())
}

/// When stdin is a terminal, a way to ask the operator about used disks:
/// a thread reads stdin a line at a time (a blocking read can't be
/// cancelled, so it gets a thread of its own, as tokio's docs advise for
/// interactive input), and [`wipe::ask_operator`] asks one question at a
/// time. Without a terminal there's nobody to ask: `None`.
fn operator() -> Option<mpsc::UnboundedSender<Question>> {
    if !std::io::stdin().is_terminal() {
        return None;
    }
    let (send_line, lines) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            if send_line.send(line).is_err() {
                break;
            }
        }
    });
    let (ask, questions) = mpsc::unbounded_channel();
    tokio::spawn(wipe::ask_operator(
        questions,
        lines,
        wipe::ANSWER_GRACE,
        |line| {
            println!(
                "{}",
                stamped(time_of_day(), &format!("relish netboot: {line}"))
            )
        },
    ));
    Some(ask)
}

async fn check_artefacts(options: &NetbootOptions) -> Result<Artefacts, NetbootError> {
    let directory = options.directory.clone();
    let keys = options.keys.clone();
    println!(
        "relish netboot: checking {} against the trusted keys",
        directory.display()
    );
    // Hashing a 2 GB disk image takes seconds: keep it off the runtime.
    tokio::task::spawn_blocking(move || {
        artefacts::load(&directory, &keys, |line| println!("  {line}"))
    })
    .await
    .map_err(|e| NetbootError::io("checking the artefacts", std::io::Error::other(e)))?
}

/// What answered the start-up probe.
#[derive(Debug, PartialEq, Eq)]
enum Network {
    /// Another PXE boot server: the two would race for every machine.
    BootServer(Ipv4Addr),
    /// DHCP servers handing out addresses, in the order they answered, and
    /// no other boot server: what a ProxyDHCP needs beside it.
    AddressServers(Vec<AddressServer>),
    /// Nothing at all.
    Silent,
}

/// A DHCP server that offered the probe an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AddressServer {
    address: Ipv4Addr,
    /// Its offer carried option 60 `PXEClient`, sending PXE clients to its
    /// UDP 4011 ([`DhcpSetup::ThisMachine`]).
    pxe_client: bool,
}

/// What to print about the network before serving.
#[derive(Debug, PartialEq, Eq)]
enum Report {
    Fine(String),
    Warning(String),
}

/// Broadcast a PXE DHCPDISCOVER on `interface` and act on what answers:
/// refuse to start beside another boot server, and warn when nothing hands
/// out addresses, since the machines we boot need one before they ask us
/// anything. With `setup` [`DhcpSetup::ThisMachine`], the DHCP server must
/// be this machine's alone.
async fn check_the_network(interface: &Interface, setup: DhcpSetup) -> Result<(), NetbootError> {
    let socket = match interface::probe_socket(dhcp::DHCP_CLIENT_PORT, Some(interface)) {
        Ok(socket) => socket,
        Err(error) => return print_report(when_the_probe_cannot_run(error)?),
    };
    let broadcast = SocketAddrV4::new(Ipv4Addr::BROADCAST, dhcp::DHCP_SERVER_PORT);
    let network = match probe(&socket, broadcast, interface.address, PROBE_WAIT).await {
        Ok(network) => network,
        Err(error) => {
            let error = NetbootError::io("probing the network", error);
            return print_report(when_the_probe_cannot_run(error)?);
        }
    };
    let report = match setup {
        DhcpSetup::Router => verdict(network, interface)?,
        DhcpSetup::ThisMachine => {
            verdict_beside_local_dhcp(network, interface, local_dhcp_server_runs())?
        }
    };
    print_report(report)
}

fn print_report(report: Report) -> Result<(), NetbootError> {
    match report {
        Report::Fine(line) => println!("{line}"),
        Report::Warning(line) => eprintln!("{line}"),
    }
    Ok(())
}

/// What to do when the start-up probe can't run: warn and serve, except
/// without root, which nothing after this would have either.
///
/// The usual cause is the host's own DHCP client holding UDP 68 alone, as
/// many Linux ones do. Refusing then would stop netboot on an ordinary
/// laptop, and the operator couldn't fix it without stopping their DHCP
/// client. So it's a warning, which names what the check would have
/// caught, and serving goes on.
fn when_the_probe_cannot_run(error: NetbootError) -> Result<Report, NetbootError> {
    if let NetbootError::NeedsRoot = error {
        return Err(error);
    }
    Ok(Report::Warning(format!(
        "relish netboot: warning: can't check the network ({error}); make sure no other netboot server runs on it, and that its DHCP server is up"
    )))
}

/// Whether something on this machine holds UDP 67, as a DHCP server does.
/// Our own server socket is exclusive, so binding it fails if anything
/// else has the port.
fn local_dhcp_server_runs() -> bool {
    let any = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, dhcp::DHCP_SERVER_PORT);
    matches!(
        udp_socket("DHCP", any, None),
        Err(NetbootError::PortInUse { .. })
    )
}

/// Send a PXE-looking DHCPDISCOVER from `socket` to `target`, then listen
/// for `wait`. Another boot server's offer ends the wait at once. Offers
/// from `own` address (this machine, already serving) and for other
/// transactions don't count.
async fn probe(
    socket: &UdpSocket,
    target: SocketAddrV4,
    own: Ipv4Addr,
    wait: Duration,
) -> std::io::Result<Network> {
    let xid: u32 = rand::random();
    // A locally administered address, so it's never a real machine's.
    let mut mac = rand::random::<[u8; 6]>();
    mac[0] = (mac[0] & 0xfe) | 0x02;
    let discover = dhcp::probe_discover(xid, MacAddress(mac));
    let bytes =
        dhcp::encode(&discover).ok_or_else(|| std::io::Error::other("can't encode the probe"))?;
    socket.send_to(&bytes, target).await?;

    let mut address_servers: Vec<AddressServer> = Vec::new();
    let mut buffer = vec![0u8; 1500];
    let deadline = tokio::time::Instant::now() + wait;
    // `timeout_at` gives up at the deadline: `Err` means the wait is over.
    while let Ok(received) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buffer)).await
    {
        let (len, source) = received?;
        let SocketAddr::V4(source) = source else {
            continue;
        };
        let Some(reply) = dhcp::decode(&buffer[..len]) else {
            continue;
        };
        if let Some(server) = dhcp::competing_server(&reply, xid, *source.ip())
            && server != own
        {
            return Ok(Network::BootServer(server));
        }
        if let Some(address) = dhcp::address_server(&reply, xid, *source.ip())
            && !address_servers.iter().any(|s| s.address == address)
        {
            address_servers.push(AddressServer {
                address,
                pxe_client: dhcp::says_pxe_client(&reply),
            });
        }
    }
    if address_servers.is_empty() {
        Ok(Network::Silent)
    } else {
        Ok(Network::AddressServers(address_servers))
    }
}

/// The line to print about what the probe found beside the LAN's router,
/// or the refusal to start.
fn verdict(network: Network, interface: &Interface) -> Result<Report, NetbootError> {
    let name = &interface.name;
    match network {
        Network::BootServer(server) => Err(NetbootError::CompetingServer { server }),
        Network::AddressServers(servers) => {
            let addresses: Vec<String> = servers.iter().map(|s| s.address.to_string()).collect();
            Ok(Report::Fine(format!(
                "relish netboot: {} hands out addresses on {name}, and no other netboot server answers",
                addresses.join(" and ")
            )))
        }
        Network::Silent => Ok(Report::Warning(format!(
            "relish netboot: warning: nothing hands out addresses on {name}; no DHCP server answered within {}s. \
             Machines that network-boot need an address before they ask relish anything. \
             Is your router up, and on the same switch? Serving anyway",
            PROBE_WAIT.as_secs()
        ))),
    }
}

/// The same for `--mode-dhcp-proxy`, where this machine's own DHCP server
/// hands out the addresses and sends PXE clients to our UDP 4011.
/// `local_dhcp` says whether anything here holds UDP 67: the probe can't
/// always hear a server on its own machine.
fn verdict_beside_local_dhcp(
    network: Network,
    interface: &Interface,
    local_dhcp: bool,
) -> Result<Report, NetbootError> {
    let name = &interface.name;
    let own = interface.address;
    let servers = match network {
        Network::BootServer(server) => return Err(NetbootError::CompetingServer { server }),
        Network::AddressServers(servers) => servers,
        Network::Silent if local_dhcp => {
            return Ok(Report::Fine(format!(
                "relish netboot: a DHCP server on this machine holds UDP 67 (the probe heard no offer on {name}, \
                 which happens when the server answers from the same machine); answering PXE on UDP 4011 only"
            )));
        }
        Network::Silent => {
            return Ok(Report::Warning(format!(
                "relish netboot: warning: --mode-dhcp-proxy, but nothing on this machine holds UDP 67 and nothing answered on {name}. \
                 Start the DHCP server (dnsmasq, image/lab/mac/README.md) before the machines boot. Serving anyway"
            )));
        }
    };
    if let Some(other) = servers.iter().find(|s| s.address != own) {
        return Err(NetbootError::AnotherDhcpServer {
            server: other.address,
            interface: name.clone(),
        });
    }
    if servers.iter().any(|s| s.pxe_client) {
        Ok(Report::Fine(format!(
            "relish netboot: this machine's DHCP server ({own}) hands out addresses on {name} and sends PXE clients to UDP 4011; answering there only"
        )))
    } else {
        Ok(Report::Warning(format!(
            "relish netboot: warning: this machine's DHCP server answers on {name} without option 60 PXEClient, \
             so PXE firmware won't ask relish on UDP 4011. For dnsmasq: dhcp-vendorclass=set:pxe,PXEClient \
             and dhcp-option-force=tag:pxe,60,PXEClient (image/lab/mac/dnsmasq.conf). Serving anyway"
        )))
    }
}

async fn dhcp_loop(
    socket: UdpSocket,
    port: ListenPort,
    context: Arc<DhcpContext>,
    log: Log,
    peers: SharedPeers,
) -> std::io::Result<()> {
    dhcp::serve(
        Arc::new(socket),
        port,
        context,
        move |line| log(line),
        {
            let peers = peers.clone();
            move |address, mac| netlog::learn(&peers, address, mac)
        },
        move |address, mac| netlog::requested(&peers, address, mac),
    )
    .await
}

/// What TFTP serves: iPXE for each architecture and the chain script.
/// DHCP names `ipxe-<arch>.efi`, so that name gets the `build` chosen
/// (`--ipxe`); the SNP build is also there under its own name. `directory`
/// is the served directory, for naming a full build that isn't there.
fn tftp_files(
    artefacts: &Artefacts,
    build: IpxeBuild,
    directory: &Path,
    server: Ipv4Addr,
    http_port: u16,
) -> Result<TftpFiles, NetbootError> {
    let mut files = TftpFiles::new();
    for (arch, release) in &artefacts.architectures {
        let chosen = release
            .ipxe_build(build)
            .ok_or_else(|| NetbootError::IpxeMissing {
                file: directory
                    .join(arch.directory())
                    .join("netboot")
                    .join(build.file(*arch)),
            })?;
        files.insert(arch.boot_file(), chosen.clone());
        files.insert(arch.snp_file(), release.ipxe.clone());
    }
    files.insert(
        "boot.ipxe".to_string(),
        chain_script(server, http_port).into_bytes().into(),
    );
    Ok(files)
}

fn log_transfer(log: &Log, peer: SocketAddr, name: &str, outcome: Outcome) {
    if let Some(line) = outcome.describe(peer, name) {
        log(line);
    }
}

/// The longest `--for` waits, past its time, for installs still running.
const FINISH_WAIT: Duration = Duration::from_secs(20 * 60);

/// Wait out `duration`, then for the installs still running, so `--for`
/// never cuts one off halfway: up to [`FINISH_WAIT`] more.
async fn time_is_up(state: &HttpState, duration: Duration, log: &Log) -> String {
    tokio::time::sleep(duration).await;
    let deadline = tokio::time::Instant::now() + FINISH_WAIT;
    let mut told = false;
    loop {
        let running = state
            .installs
            .lock()
            .await
            .in_flight(std::time::Instant::now());
        if running == 0 {
            return format!("stopping after {} (--for)", describe_duration(duration));
        }
        if tokio::time::Instant::now() >= deadline {
            return format!(
                "stopping after {} (--for) and {} more, with {running} install(s) still unfinished",
                describe_duration(duration),
                describe_duration(FINISH_WAIT)
            );
        }
        if !told {
            log(format!(
                "relish netboot: --for is up; waiting for {running} install(s) still running (up to {})",
                describe_duration(FINISH_WAIT)
            ));
            told = true;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

fn failed<E: std::fmt::Display>(what: &str, result: Result<(), E>) -> NetbootError {
    let reason = match result {
        Ok(()) => format!("the {what} server stopped"),
        Err(error) => format!("the {what} server failed: {error}"),
    };
    NetbootError::ServerStopped { reason }
}

fn describe_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds {
        s if s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s % 3600 == 0 => format!("{}h", s / 3600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// The local wall-clock time now. When the time zone can't be read, jiff
/// falls back to UTC rather than failing, which still orders the lines.
fn time_of_day() -> jiff::civil::Time {
    jiff::Zoned::now().time()
}

/// `line` with `time` in front, to the second: `21:04:17 dhcp: …`. Every
/// line `relish netboot` logs while it serves goes through this, so a lab
/// can time each machine's stages from the log alone.
fn stamped(time: jiff::civil::Time, line: &str) -> String {
    format!(
        "{:02}:{:02}:{:02} {line}",
        time.hour(),
        time.minute(),
        time.second()
    )
}

/// The summary's line for `--stream-logs`: where installs send their
/// boot logs, what prints here, and the file that keeps every line.
fn stream_logs_summary(shown: StreamLogs, server: Ipv4Addr, file: &Path) -> String {
    let file = file.display();
    match shown {
        StreamLogs::All => format!(
            "  --stream-logs: installs send their boot logs to {server}:{NETLOG_PORT}; they print here as log <mac>: and go to {file}"
        ),
        StreamLogs::Units => format!(
            "  --stream-logs=units: installs send their boot logs to {server}:{NETLOG_PORT}; the boot units' lines and kernel panics print here as log <mac>:, and every line goes to {file}"
        ),
    }
}

fn print_summary(
    options: &NetbootOptions,
    interface: &Interface,
    artefacts: &Artefacts,
    record: &InstalledRecord,
) {
    let server = interface.address;
    let port = options.http_port;
    // The one stamped line of the summary: when serving started, the T0
    // a lab measures each machine's stages from.
    let serving = format!(
        "relish netboot: serving on {} ({server}) for {}; Ctrl-C stops it",
        interface.name,
        describe_duration(options.duration)
    );
    println!("{}", stamped(time_of_day(), &serving));
    for (arch, release) in &artefacts.architectures {
        println!(
            "  {arch}: OS {}, {} files checked; PXE boots {} (TFTP, iPXE's {} build), then http://{server}:{port}/{}/installer.efi",
            release.version,
            release.files.len(),
            arch.boot_file(),
            options.ipxe,
            arch.ipxe_name(),
        );
    }
    if options.dhcp == DhcpSetup::ThisMachine {
        println!(
            "  --mode-dhcp-proxy: answering PXE on UDP 4011 only; this machine's DHCP server owns UDP 67"
        );
    }
    if options.allowed.is_empty() {
        println!("  answering every PXE client on the network");
    } else {
        let macs: Vec<String> = options.allowed.iter().map(|m| m.to_string()).collect();
        println!("  answering only {}", macs.join(", "));
    }
    if let Some(shown) = options.stream_logs {
        let file = options
            .directory
            .join(netlog::LOGS_DIRECTORY)
            .join("<mac>.log");
        println!("{}", stream_logs_summary(shown, server, &file));
    }
    for line in wipe_summary(&options.wipe, std::io::stdin().is_terminal()) {
        println!("{line}");
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    for line in reinstall_summary(options, record, now) {
        println!("{line}");
    }
}

/// The summary's lines on used disks: which machines `--wipe` wipes
/// without asking, and what happens to every other used disk. With
/// `--wipe`, the question is for the machines it doesn't list and for any
/// disk that holds a node's data, and the lines say so (#2885).
fn wipe_summary(wipe: &[MacAddress], terminal: bool) -> Vec<String> {
    let mut lines = Vec::new();
    let others = if wipe.is_empty() {
        "a machine whose disk isn't blank"
    } else {
        let macs: Vec<String> = wipe.iter().map(|m| m.to_string()).collect();
        lines.push(format!(
            "  --wipe: the disks of {} are wiped without asking, unless one holds a node's data",
            macs.join(", ")
        ));
        "any other machine whose disk isn't blank, and any node,"
    };
    lines.push(if terminal {
        format!("  {others} asks here first: answer y to wipe it")
    } else {
        format!("  no terminal to ask on: {others} keeps its disk")
    });
    lines
}

/// The summary's lines on machines in the record: which get exit, which
/// install again, and which an earlier `--reinstall` run installed so
/// recently that this one holds them back (#2885).
fn reinstall_summary(options: &NetbootOptions, record: &InstalledRecord, now: u64) -> Vec<String> {
    let file = options.directory.join(RECORD_FILE);
    let installed = record.machines().len();
    if !options.reinstall {
        if installed == 0 {
            return Vec::new();
        }
        return vec![format!(
            "  {installed} machine(s) installed already get exit (listed in {}; --reinstall to ignore it)",
            file.display()
        )];
    }
    let hours = REINSTALL_HOLD.as_secs() / 3600;
    let recent = record.reinstalled_since(now.saturating_sub(REINSTALL_HOLD.as_secs()) + 1);
    let describe = |machines: &[&InstalledMachine]| -> String {
        machines
            .iter()
            .map(|machine| {
                let ago = now.saturating_sub(machine.reinstalled_at.unwrap_or(now));
                format!("{} ({} ago)", machine.name(), http::describe_age(ago))
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut lines =
        vec!["  --reinstall: machines that installed already install again, once each".to_string()];
    if recent.is_empty() {
        return lines;
    }
    if options.reinstall_again {
        lines.push(format!(
            "  --reinstall-again: {} install again too, though a --reinstall run installed them in the last {hours} h",
            describe(&recent)
        ));
    } else {
        lines.push(format!(
            "  held back: {} get exit, since a --reinstall run installed them in the last {hours} h (listed in {}); --reinstall-again to install them again",
            describe(&recent),
            file.display()
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relish::netboot::Arch;
    use crate::relish::netboot::artefacts::fixture;

    use crate::relish::netboot::dhcp::DhcpContext;
    use dhcproto::v4::{DhcpOption, Message, MessageType, Opcode};

    /// A lab times each machine's stages from the log (#2159), so every
    /// line starts with the wall-clock time, seconds included and
    /// zero-padded so the columns line up.
    #[test]
    fn a_log_line_starts_with_the_time_of_day() {
        let evening = jiff::civil::time(21, 4, 17, 0);
        assert_eq!(
            stamped(
                evening,
                "dhcp: 6c:4b:90:12:34:56 (iPXE): ack on 4011, boot boot.ipxe"
            ),
            "21:04:17 dhcp: 6c:4b:90:12:34:56 (iPXE): ack on 4011, boot boot.ipxe"
        );
        let morning = jiff::civil::time(9, 5, 3, 999_999_999);
        assert_eq!(stamped(morning, "http: done"), "09:05:03 http: done");
    }

    #[test]
    fn the_summary_says_what_prints_and_where_every_line_goes() {
        let server = Ipv4Addr::new(10, 42, 0, 1);
        let file = Path::new("os/logs/<mac>.log");
        assert_eq!(
            stream_logs_summary(StreamLogs::All, server, file),
            "  --stream-logs: installs send their boot logs to 10.42.0.1:6666; they print here as log <mac>: and go to os/logs/<mac>.log"
        );
        assert_eq!(
            stream_logs_summary(StreamLogs::Units, server, file),
            "  --stream-logs=units: installs send their boot logs to 10.42.0.1:6666; the boot units' lines and kernel panics print here as log <mac>:, and every line goes to os/logs/<mac>.log"
        );
    }

    /// #2885: the `--wipe` line and the question line read together. A
    /// listed machine is wiped without a question unless its disk holds a
    /// node, so the question is for every other machine and every node.
    #[test]
    fn the_wipe_lines_do_not_promise_a_question_to_listed_machines() {
        let listed: Vec<MacAddress> = vec![
            "8c:ec:4b:54:51:92".parse().unwrap(),
            "8c:ec:4b:55:2b:c4".parse().unwrap(),
        ];
        assert_eq!(
            wipe_summary(&listed, true),
            [
                "  --wipe: the disks of 8c:ec:4b:54:51:92, 8c:ec:4b:55:2b:c4 are wiped without asking, unless one holds a node's data",
                "  any other machine whose disk isn't blank, and any node, asks here first: answer y to wipe it",
            ]
        );
        assert_eq!(
            wipe_summary(&listed, false)[1],
            "  no terminal to ask on: any other machine whose disk isn't blank, and any node, keeps its disk"
        );
        assert_eq!(
            wipe_summary(&[], true),
            ["  a machine whose disk isn't blank asks here first: answer y to wipe it"]
        );
        assert_eq!(
            wipe_summary(&[], false),
            ["  no terminal to ask on: a machine whose disk isn't blank keeps its disk"]
        );
    }

    fn options_for(directory: &Path, reinstall: bool, reinstall_again: bool) -> NetbootOptions {
        NetbootOptions {
            directory: directory.to_path_buf(),
            interface: super::super::InterfaceChoice::DefaultRoute,
            http_port: 8080,
            allowed: vec![],
            duration: Duration::from_secs(3600),
            keys: vec![],
            reinstall,
            reinstall_again,
            wipe: vec![],
            ipxe: IpxeBuild::Snp,
            dhcp: DhcpSetup::Router,
            stream_logs: None,
        }
    }

    /// #2885: a `--reinstall` run says at start which machines it holds
    /// back, why, and how to install them anyway.
    #[test]
    fn the_summary_names_the_machines_a_reinstall_run_holds_back() {
        use crate::relish::netboot::installed::BootClient;
        let dir = tempfile::tempdir().unwrap();
        let now = 1_790_000_000;
        let mut record = InstalledRecord::load(&dir.path().join(RECORD_FILE)).unwrap();
        let recent = BootClient::from_query(Some("8c:ec:4b:54:51:92"), None, None);
        let long_ago = BootClient::from_query(Some("8c:ec:4b:55:2b:c4"), None, None);
        let plain = BootClient::from_query(Some("8c:ec:4b:54:7d:8b"), None, None);
        record
            .remember_reinstall(&recent, now - 3 * 3600 - 300)
            .unwrap();
        record
            .remember_reinstall(&long_ago, now - 25 * 3600)
            .unwrap();
        record.remember(&plain, now - 60).unwrap();
        let file = dir.path().join(RECORD_FILE);

        let lines = reinstall_summary(&options_for(dir.path(), true, false), &record, now);
        assert_eq!(
            lines,
            [
                "  --reinstall: machines that installed already install again, once each"
                    .to_string(),
                format!(
                    "  held back: 8c:ec:4b:54:51:92 (3 h 5 min ago) get exit, since a --reinstall run installed them in the last 24 h (listed in {}); --reinstall-again to install them again",
                    file.display()
                ),
            ]
        );
        let again = reinstall_summary(&options_for(dir.path(), true, true), &record, now);
        assert_eq!(
            again[1],
            "  --reinstall-again: 8c:ec:4b:54:51:92 (3 h 5 min ago) install again too, though a --reinstall run installed them in the last 24 h"
        );
        let plain_run = reinstall_summary(&options_for(dir.path(), false, false), &record, now);
        assert_eq!(
            plain_run,
            [format!(
                "  3 machine(s) installed already get exit (listed in {}; --reinstall to ignore it)",
                file.display()
            )]
        );
        let empty = InstalledRecord::load(&dir.path().join("none.json")).unwrap();
        assert_eq!(
            reinstall_summary(&options_for(dir.path(), true, false), &empty, now),
            ["  --reinstall: machines that installed already install again, once each"]
        );
    }

    /// A server that dies is a failure of the whole run, so `relish
    /// netboot` exits non-zero and a script or a test notices.
    #[test]
    fn a_server_that_stops_or_fails_is_an_error() {
        let failure = failed("TFTP", Err(std::io::Error::other("socket closed")));
        assert_eq!(failure.to_string(), "the TFTP server failed: socket closed");
        assert!(matches!(failure, NetbootError::ServerStopped { .. }));
        let stopped = failed::<std::io::Error>("HTTP", Ok(()));
        assert_eq!(stopped.to_string(), "the HTTP server stopped");
    }

    fn arm64_release(files: &[(String, Vec<u8>)]) -> (tempfile::TempDir, Artefacts) {
        let dir = tempfile::tempdir().unwrap();
        let (_, key) = fixture::write(dir.path(), "aarch64", &fixture::borrowed(files));
        let artefacts = artefacts::load(dir.path(), &[key], |_| {}).unwrap();
        (dir, artefacts)
    }

    #[test]
    fn tftp_serves_the_snp_ipxe_under_both_names_and_the_chain_script() {
        let (dir, artefacts) = arm64_release(&fixture::release("arm64"));
        let files = tftp_files(
            &artefacts,
            IpxeBuild::Snp,
            dir.path(),
            Ipv4Addr::new(10, 0, 0, 5),
            8081,
        )
        .unwrap();
        let mut names: Vec<&String> = files.keys().collect();
        names.sort();
        assert_eq!(names, ["boot.ipxe", "ipxe-arm64.efi", "ipxe-snp-arm64.efi"]);
        let snp = &artefacts.architectures[&Arch::Arm64].ipxe;
        assert_eq!(&files["ipxe-arm64.efi"], snp);
        let script = String::from_utf8(files["boot.ipxe"].to_vec()).unwrap();
        assert!(
            script.contains("http://10.0.0.5:8081/boot.ipxe?"),
            "{script}"
        );
    }

    #[test]
    fn ipxe_full_serves_the_full_driver_build_under_the_name_dhcp_gives() {
        let (dir, artefacts) = arm64_release(&fixture::release("arm64"));
        let server = Ipv4Addr::new(10, 0, 0, 5);
        let files = tftp_files(&artefacts, IpxeBuild::Full, dir.path(), server, 8081).unwrap();
        assert_eq!(&files["ipxe-arm64.efi"][..], b"ipxe with drivers");
        let snp = &artefacts.architectures[&Arch::Arm64].ipxe;
        assert_eq!(&files["ipxe-snp-arm64.efi"], snp);
    }

    #[test]
    fn ipxe_full_is_refused_when_the_release_lacks_it() {
        let files: Vec<_> = fixture::release("arm64")
            .into_iter()
            .filter(|(name, _)| name != "ipxe-arm64.efi")
            .collect();
        let (dir, artefacts) = arm64_release(&files);
        let server = Ipv4Addr::new(10, 0, 0, 5);
        let error = tftp_files(&artefacts, IpxeBuild::Full, dir.path(), server, 8081).unwrap_err();
        let NetbootError::IpxeMissing { ref file } = error else {
            panic!("{error}");
        };
        assert_eq!(file, &dir.path().join("aarch64/netboot/ipxe-arm64.efi"));
        assert!(error.to_string().contains("--ipxe snp"), "{error}");
        assert!(tftp_files(&artefacts, IpxeBuild::Snp, dir.path(), server, 8081).is_ok());
    }

    const ROUTER: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 1);
    const OWN: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 2);
    const OTHER_PROXY: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 3);

    /// A home router's DHCP server: an address and nothing about booting.
    fn router_offer(request: &Message) -> Message {
        let mut offer = Message::default();
        offer
            .set_opcode(Opcode::BootReply)
            .set_xid(request.xid())
            .set_yiaddr(Ipv4Addr::new(10, 77, 0, 150))
            .set_chaddr(request.chaddr());
        offer
            .opts_mut()
            .insert(DhcpOption::MessageType(MessageType::Offer));
        offer
            .opts_mut()
            .insert(DhcpOption::ServerIdentifier(ROUTER));
        offer
    }

    /// The lab Mac's dnsmasq: an address from this machine, with option 60
    /// `PXEClient` sending PXE clients to its UDP 4011.
    fn local_dhcp_offer(request: &Message) -> Message {
        let mut offer = router_offer(request);
        offer.opts_mut().insert(DhcpOption::ServerIdentifier(OWN));
        offer
            .opts_mut()
            .insert(DhcpOption::ClassIdentifier(b"PXEClient".to_vec()));
        offer
    }

    fn served_by(address: Ipv4Addr, pxe_client: bool) -> Network {
        Network::AddressServers(vec![AddressServer {
            address,
            pxe_client,
        }])
    }

    /// A ProxyDHCP at `server`: a boot file and no address.
    fn proxy_offer(request: &Message, server: Ipv4Addr) -> Message {
        let context = DhcpContext {
            server,
            http_port: 8080,
            architectures: [Arch::X86_64].into(),
            allowed: Vec::new(),
        };
        dhcp::answer(request, dhcp::ListenPort::Dhcp, &context)
            .unwrap()
            .reply
    }

    /// A DHCP server on loopback that answers the first request it gets
    /// with whatever `replies` makes of it.
    async fn fake_lan(replies: impl Fn(&Message) -> Vec<Message> + Send + 'static) -> SocketAddrV4 {
        let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V4(address) = server.local_addr().unwrap() else {
            unreachable!()
        };
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 1500];
            let (len, from) = server.recv_from(&mut buffer).await.unwrap();
            let request = dhcp::decode(&buffer[..len]).unwrap();
            for reply in replies(&request) {
                let bytes = dhcp::encode(&reply).unwrap();
                server.send_to(&bytes, from).await.unwrap();
            }
        });
        address
    }

    async fn probe_on_loopback(
        replies: impl Fn(&Message) -> Vec<Message> + Send + 'static,
    ) -> Network {
        let lan = fake_lan(replies).await;
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        // The probe listens for the whole window, so a reply after it is
        // lost: 300 ms was close for a busy host's fake LAN (#2955).
        probe(&socket, lan, OWN, Duration::from_secs(2))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_probe_finds_the_router_handing_out_addresses() {
        let network = probe_on_loopback(|request| vec![router_offer(request)]).await;
        assert_eq!(network, served_by(ROUTER, false));
    }

    #[tokio::test]
    async fn the_probe_finds_this_machines_dhcp_server_and_its_pxeclient_option() {
        let network = probe_on_loopback(|request| vec![local_dhcp_offer(request)]).await;
        assert_eq!(network, served_by(OWN, true));
    }

    #[tokio::test]
    async fn the_probe_lists_every_dhcp_server_once() {
        let network = probe_on_loopback(|request| {
            vec![
                local_dhcp_offer(request),
                router_offer(request),
                router_offer(request),
            ]
        })
        .await;
        let both = Network::AddressServers(vec![
            AddressServer {
                address: OWN,
                pxe_client: true,
            },
            AddressServer {
                address: ROUTER,
                pxe_client: false,
            },
        ]);
        assert_eq!(network, both);
    }

    #[tokio::test]
    async fn the_probe_finds_another_boot_server_even_beside_a_router() {
        let network = probe_on_loopback(|request| {
            vec![router_offer(request), proxy_offer(request, OTHER_PROXY)]
        })
        .await;
        assert_eq!(network, Network::BootServer(OTHER_PROXY));
    }

    #[tokio::test]
    async fn the_probe_hears_nothing_on_a_silent_link() {
        assert_eq!(probe_on_loopback(|_| Vec::new()).await, Network::Silent);
    }

    #[tokio::test]
    async fn the_probe_ignores_offers_for_someone_else_and_from_ourselves() {
        let network = probe_on_loopback(|request| {
            let mut stranger = router_offer(request);
            stranger.set_xid(request.xid().wrapping_add(1));
            vec![stranger, proxy_offer(request, OWN)]
        })
        .await;
        assert_eq!(network, Network::Silent);
    }

    fn en7() -> Interface {
        Interface {
            name: "en7".into(),
            address: OWN,
            loopback: false,
        }
    }

    #[test]
    fn what_the_probe_found_decides_whether_to_start() {
        let Ok(Report::Fine(line)) = verdict(served_by(ROUTER, false), &en7()) else {
            panic!("a router should be fine");
        };
        assert!(
            line.contains("10.77.0.1 hands out addresses on en7"),
            "{line}"
        );

        let Ok(Report::Warning(line)) = verdict(Network::Silent, &en7()) else {
            panic!("silence should warn");
        };
        assert!(line.contains("warning"), "{line}");
        assert!(
            line.contains("nothing hands out addresses on en7"),
            "{line}"
        );
        assert!(line.contains("Is your router up"), "{line}");

        assert!(matches!(
            verdict(Network::BootServer(OTHER_PROXY), &en7()),
            Err(NetbootError::CompetingServer { server }) if server == OTHER_PROXY
        ));
    }

    #[test]
    fn beside_its_own_dhcp_server_relish_wants_option_60_and_no_other_dhcp_server() {
        let Ok(Report::Fine(line)) = verdict_beside_local_dhcp(served_by(OWN, true), &en7(), true)
        else {
            panic!("this machine's dnsmasq with option 60 should be fine");
        };
        assert!(line.contains("sends PXE clients to UDP 4011"), "{line}");

        let Ok(Report::Warning(line)) =
            verdict_beside_local_dhcp(served_by(OWN, false), &en7(), true)
        else {
            panic!("a local DHCP server without option 60 should warn");
        };
        assert!(line.contains("without option 60 PXEClient"), "{line}");
        assert!(
            line.contains("dhcp-option-force=tag:pxe,60,PXEClient"),
            "{line}"
        );

        let both = Network::AddressServers(vec![
            AddressServer {
                address: OWN,
                pxe_client: true,
            },
            AddressServer {
                address: ROUTER,
                pxe_client: false,
            },
        ]);
        let error = verdict_beside_local_dhcp(both, &en7(), true).unwrap_err();
        assert!(
            matches!(&error, NetbootError::AnotherDhcpServer { server, interface }
                if *server == ROUTER && interface == "en7"),
            "{error}"
        );
        assert!(
            error.to_string().contains("Drop --mode-dhcp-proxy"),
            "{error}"
        );

        assert!(matches!(
            verdict_beside_local_dhcp(Network::BootServer(OTHER_PROXY), &en7(), true),
            Err(NetbootError::CompetingServer { server }) if server == OTHER_PROXY
        ));
    }

    #[test]
    fn beside_its_own_dhcp_server_silence_is_fine_only_if_something_holds_port_67() {
        let Ok(Report::Fine(line)) = verdict_beside_local_dhcp(Network::Silent, &en7(), true)
        else {
            panic!("a held UDP 67 should be fine");
        };
        assert!(line.contains("answering PXE on UDP 4011 only"), "{line}");

        let Ok(Report::Warning(line)) = verdict_beside_local_dhcp(Network::Silent, &en7(), false)
        else {
            panic!("nothing on UDP 67 should warn");
        };
        assert!(
            line.contains("nothing on this machine holds UDP 67"),
            "{line}"
        );
    }

    #[test]
    fn durations_print_in_their_largest_whole_unit() {
        assert_eq!(describe_duration(Duration::from_secs(3600)), "1h");
        assert_eq!(describe_duration(Duration::from_secs(5400)), "90m");
        assert_eq!(describe_duration(Duration::from_secs(172_800)), "2d");
        assert_eq!(describe_duration(Duration::from_secs(61)), "61s");
    }

    #[test]
    fn a_probe_that_cannot_run_warns_and_serves_rather_than_refusing() {
        // A host's own DHCP client often holds UDP 68 alone, so the probe
        // can't listen; refusing then would stop netboot on an ordinary
        // laptop (#1893 W4, decided in the PR that adds this test).
        for error in [
            NetbootError::PortInUse {
                what: "the DHCP probe",
                port: dhcp::DHCP_CLIENT_PORT,
                hint: "",
            },
            NetbootError::io(
                "probing the network",
                std::io::Error::from(std::io::ErrorKind::NetworkUnreachable),
            ),
        ] {
            let shown = error.to_string();
            let Ok(Report::Warning(line)) = when_the_probe_cannot_run(error) else {
                panic!("{shown}: not a warning");
            };
            assert!(
                line.starts_with("relish netboot: warning: can't check the network ("),
                "{line}"
            );
            assert!(line.contains(&shown), "{line}");
            assert!(
                line.contains("make sure no other netboot server runs on it"),
                "{line}"
            );
        }
    }

    #[test]
    fn a_probe_that_needs_root_still_refuses() {
        assert!(matches!(
            when_the_probe_cannot_run(NetbootError::NeedsRoot),
            Err(NetbootError::NeedsRoot)
        ));
    }
}
