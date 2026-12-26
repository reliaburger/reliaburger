//! The HTTP half: boot scripts, the installer and the disk image.
//!
//! iPXE fetches `/boot.ipxe?mac=…&uuid=…&arch=…` and gets the install
//! script or `exit 1` ([`super::installed`]). The install script fetches
//! `/<buildarch>/installer.efi`, and the installer then fetches the disk
//! image and its signed `SHA256SUMS` from the same directory. Only files
//! [`super::artefacts::load`] checked are served, and only while they're
//! unchanged on disk. `<buildarch>` is iPXE's name: `arm64` is served from
//! the `aarch64/` directory.
//!
//! An installer that finds a used disk reports it with `POST /disk` and
//! polls `GET /disk/<ticket>` for the operator's decision ([`super::wipe`]).
//! Once the image is written and checked, it says so with `POST
//! /installed`, and only then is the machine recorded as installed. Both
//! reports carry the install ticket its install script was given
//! ([`InstallTickets`]); a report without that machine's ticket is refused.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::io::ReaderStream;

use super::artefacts::Artefacts;
use super::installed::{
    BootClient, BootDecision, DECLINED_SCRIPT, EXIT_SCRIPT, InstallTickets, InstalledRecord,
    NOT_ALLOWED_SCRIPT, REINSTALL_HOLD, Reinstall, decide, install_script,
};
use super::netlog::SharedPeers;
use super::wipe::{
    self, Answer, DiskReport, DiskSession, MAX_REPORT_BYTES, Question, WipeDecision,
};
use super::{Arch, Log, MacAddress};

/// What the HTTP handlers share.
pub struct HttpState {
    /// The checked files.
    pub artefacts: Arc<Artefacts>,
    /// This server's address, written into the install script.
    pub server: Ipv4Addr,
    /// This server's HTTP port, written into the install script.
    pub port: u16,
    /// Machines that installed already.
    pub installed: Mutex<InstalledRecord>,
    /// When not empty, only these machines may install.
    pub allowed: Vec<MacAddress>,
    /// Install again even on machines in the record, once each per run.
    pub reinstall: bool,
    /// With `reinstall`, install again even on machines an earlier
    /// `--reinstall` run installed within [`REINSTALL_HOLD`]
    /// (`--reinstall-again`).
    pub reinstall_again: bool,
    /// Machines that installed this run under `--reinstall`.
    pub reinstalled: Mutex<Vec<BootClient>>,
    /// Machines whose used disk may be wiped without asking (`--wipe`).
    pub wipe: Vec<MacAddress>,
    /// Where questions for the operator go; `None` when stdin isn't a
    /// terminal, so only `--wipe` machines are wiped.
    pub operator: Option<mpsc::UnboundedSender<Question>>,
    /// How long a question waits for the operator.
    pub question_timeout: Duration,
    /// The disk questions asked this session, and their answers.
    pub disks: Mutex<DiskSession>,
    /// The install tickets issued this session.
    pub installs: Mutex<InstallTickets>,
    /// Where the installer sends boot logs (`--stream-logs`), if anywhere.
    pub netlog: Option<SocketAddrV4>,
    /// The machines the DHCP servers answered, and the address each asked
    /// from: only that address gets the machine's install ticket.
    pub peers: SharedPeers,
    /// Where request lines go.
    pub log: Log,
}

/// The query iPXE adds to its requests.
#[derive(Debug, Default, Deserialize)]
pub struct BootQuery {
    /// `${netX/mac}`.
    pub mac: Option<String>,
    /// `${uuid}`.
    pub uuid: Option<String>,
    /// `${buildarch}`.
    pub arch: Option<String>,
    /// The install ticket, on the installer's reports.
    pub ticket: Option<String>,
}

impl BootQuery {
    fn client(&self) -> BootClient {
        BootClient::from_query(
            self.mac.as_deref(),
            self.uuid.as_deref(),
            self.arch.as_deref(),
        )
    }
}

/// The HTTP routes.
pub fn router(state: Arc<HttpState>) -> Router {
    Router::new()
        .route("/boot.ipxe", get(boot_script))
        .route("/disk", post(report_disk))
        .route("/installed", post(report_installed))
        .route("/disk/{ticket}", get(disk_decision))
        .route("/{arch}/{file}", get(artefact))
        .with_state(state)
}

/// The routes as a service that knows each connection's peer address,
/// which [`boot_script`] needs: serve it with `axum::serve`.
pub fn service(
    state: Arc<HttpState>,
) -> axum::extract::connect_info::IntoMakeServiceWithConnectInfo<Router, SocketAddr> {
    router(state).into_make_service_with_connect_info::<SocketAddr>()
}

async fn boot_script(
    State(state): State<Arc<HttpState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(query): Query<BootQuery>,
) -> Response {
    let client = query.client();
    let declined = state.disks.lock().await.is_declined(&client);
    // `--reinstall` installs each machine once per run, not on every boot
    // of a machine whose firmware tries the network first.
    let this_run = state
        .reinstalled
        .lock()
        .await
        .iter()
        .any(|machine| machine.same_machine(&client));
    // And not again in a run restarted soon after one that installed it,
    // unless it's `--reinstall-again` (#2885).
    let now = unix_now();
    let reinstall = match (state.reinstall, this_run, state.reinstall_again) {
        (false, _, _) | (true, true, _) => Reinstall::Off,
        (true, false, false) => Reinstall::HoldRecent { now },
        (true, false, true) => Reinstall::All,
    };
    let decision = {
        let record = state.installed.lock().await;
        decide(&client, &record, &state.allowed, reinstall, declined)
    };
    let (script, what) = match decision {
        BootDecision::Install => {
            // A machine that says who it is, asking from the address its
            // DHCP request came from, gets an install ticket for its
            // reports. Anyone else gets the script without one, and is
            // never recorded: naming a MAC isn't enough to speak for it.
            let named = client.mac.is_some() || client.uuid.is_some();
            let asked_from = client.mac.and_then(|mac| {
                state
                    .peers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .asked_from(mac)
            });
            let booted_here = asked_from.is_some_and(|address| IpAddr::V4(address) == peer.ip());
            if named && !booted_here {
                (state.log)(format!(
                    "http: {client}: boot.ipxe from {}, not the address its DHCP request came from ({}): no install ticket",
                    peer.ip(),
                    asked_from.map_or("none seen".to_string(), |a| a.to_string()),
                ));
            }
            let named = named && booted_here;
            let ticket = if named {
                state
                    .installs
                    .lock()
                    .await
                    .issue(&client, std::time::Instant::now())
            } else {
                None
            };
            if named && ticket.is_none() {
                (
                    EXIT_SCRIPT.to_string(),
                    "exit (too many installs waiting; it asks again on its next boot)".to_string(),
                )
            } else {
                (
                    install_script(
                        state.server,
                        state.port,
                        &client,
                        reinstall != Reinstall::Off,
                        ticket.as_deref(),
                        state.netlog,
                    ),
                    "install".to_string(),
                )
            }
        }
        // Under `--reinstall`, a machine only gets here once it has
        // installed in this run, so the hint to pass the flag would be wrong
        // (#2624).
        BootDecision::AlreadyInstalled if state.reinstall => (
            EXIT_SCRIPT.to_string(),
            "exit (reinstalled already in this run)".to_string(),
        ),
        BootDecision::AlreadyInstalled => (
            EXIT_SCRIPT.to_string(),
            "exit (installed already; --reinstall to install again)".to_string(),
        ),
        BootDecision::NotAllowed => (
            NOT_ALLOWED_SCRIPT.to_string(),
            "exit (not on the --mac list)".to_string(),
        ),
        BootDecision::Declined => (
            DECLINED_SCRIPT.to_string(),
            "exit (you kept its disk this session)".to_string(),
        ),
        BootDecision::ReinstalledRecently { at } => (
            EXIT_SCRIPT.to_string(),
            format!(
                "exit (a --reinstall run installed it {} ago, within the last {} h; --reinstall-again to install it again)",
                describe_age(now.saturating_sub(at)),
                REINSTALL_HOLD.as_secs() / 3600,
            ),
        ),
    };
    let arch = client.arch.map_or("unknown architecture", Arch::ipxe_name);
    (state.log)(format!("http: {client} ({arch}): boot.ipxe, {what}"));
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        script,
    )
        .into_response()
}

/// `POST /disk?mac=…&uuid=…`: the installer reports a disk that isn't
/// blank. The answer is a ticket to poll, never a decision: deciding is
/// left to [`settle_disk`], which only the operator or `--wipe` can steer.
async fn report_disk(
    State(state): State<Arc<HttpState>>,
    Query(query): Query<BootQuery>,
    body: Bytes,
) -> Response {
    let client = query.client();
    if client.mac.is_none() && client.uuid.is_none() {
        return (StatusCode::BAD_REQUEST, "say which machine: ?mac=…\n").into_response();
    }
    if !state.allowed.is_empty() && !client.mac.is_some_and(|mac| state.allowed.contains(&mac)) {
        (state.log)(format!(
            "http: {client}: disk report refused (not on the --mac list)"
        ));
        return (StatusCode::FORBIDDEN, "not on the --mac list\n").into_response();
    }
    let report = if body.len() > MAX_REPORT_BYTES {
        Err("the report is too big".to_string())
    } else {
        DiskReport::parse(&String::from_utf8_lossy(&body)).map_err(|e| e.to_string())
    };
    let report = match report {
        Ok(report) => report,
        Err(error) => {
            (state.log)(format!("http: {client}: bad disk report: {error}"));
            return (StatusCode::BAD_REQUEST, format!("{error}\n")).into_response();
        }
    };
    // Only the installer relish sent this machine, once: anyone else on
    // the LAN can name its MAC, but only the address that machine's DHCP
    // request came from was given its install ticket.
    let first = match query.ticket.as_deref() {
        Some(ticket) => {
            state
                .installs
                .lock()
                .await
                .report_disk(ticket, &client, std::time::Instant::now())
        }
        None => false,
    };
    if !first {
        (state.log)(format!(
            "http: {client}: disk report refused (no install ticket of its own, or reported already)"
        ));
        return (
            StatusCode::FORBIDDEN,
            "no install ticket for this machine\n",
        )
            .into_response();
    }
    let ticket = state.disks.lock().await.open();
    tokio::spawn(settle_disk(state.clone(), ticket.clone(), client, report));
    (StatusCode::ACCEPTED, format!("{ticket}\n")).into_response()
}

/// `POST /installed?mac=…&uuid=…&ticket=…`: the installer wrote the image,
/// checked its hash and made the boot entry. Only now is the machine
/// recorded, so one whose install failed is offered the installer again
/// instead of being sent to a blank disk.
async fn report_installed(
    State(state): State<Arc<HttpState>>,
    Query(query): Query<BootQuery>,
) -> Response {
    let client = query.client();
    let valid = match query.ticket.as_deref() {
        Some(ticket) => {
            state
                .installs
                .lock()
                .await
                .complete(ticket, &client, std::time::Instant::now())
        }
        None => false,
    };
    if !valid {
        (state.log)(format!(
            "http: {client}: installed report refused (no install ticket of its own)"
        ));
        return (
            StatusCode::FORBIDDEN,
            "no install ticket for this machine\n",
        )
            .into_response();
    }
    remember(state, client).await;
    (StatusCode::OK, "ok\n").into_response()
}

/// Decide what happens to a reported disk: at once for a blank disk, a
/// `--wipe` machine (unless its disk holds a node's data) or one declined
/// already this session; otherwise ask the operator, if there's a
/// terminal to ask on.
async fn settle_disk(
    state: Arc<HttpState>,
    ticket: String,
    client: BootClient,
    report: DiskReport,
) {
    let summary = report.summary();
    let already_declined = state.disks.lock().await.is_declined(&client);
    let (decision, why) = if already_declined {
        (WipeDecision::Decline, "declined earlier this session")
    } else if let Some(decision) = wipe::without_asking(&report, client.mac, &state.wipe) {
        let why = match decision {
            WipeDecision::WipeAndInstall => "--wipe lists it",
            _ => "nothing on it",
        };
        (decision, why)
    } else if let Some(operator) = &state.operator {
        let (reply, answer) = oneshot::channel();
        let question = Question {
            machine: client.to_string(),
            summary: summary.clone(),
            deadline: Instant::now() + state.question_timeout,
            reply,
        };
        let answer = if operator.send(question).is_ok() {
            answer.await.unwrap_or(Answer::NoAnswer)
        } else {
            Answer::NoAnswer
        };
        let why = match answer {
            Answer::Yes => "you said yes",
            Answer::No => "you said no",
            Answer::NoAnswer | Answer::NoTerminal => "no answer in time",
        };
        (wipe::decide(&report, client.mac, &state.wipe, answer), why)
    } else {
        let decision = wipe::decide(&report, client.mac, &state.wipe, Answer::NoTerminal);
        let why = if report.holds_node() {
            "it holds a node's data, and there's no terminal to ask on"
        } else {
            "no terminal to ask on, and --wipe doesn't list it"
        };
        (decision, why)
    };
    let what = match decision {
        WipeDecision::Install => "installing",
        WipeDecision::WipeAndInstall => "wiping it and installing",
        WipeDecision::Decline => "leaving it alone",
    };
    (state.log)(format!("http: {client}: disk {summary}: {what} ({why})"));
    if decision == WipeDecision::Decline {
        // It installed nothing: make sure no record sends it to its old
        // disk, so a later session asks again.
        if let Err(e) = state.installed.lock().await.forget(&client) {
            (state.log)(format!("http: couldn't forget {client}: {e}"));
        }
    }
    state.disks.lock().await.settle(&ticket, &client, decision);
}

/// `GET /disk/<ticket>`: `wait` until there's a decision, then `install`,
/// `wipe` or `decline`. Read-only: nothing a machine sends here counts.
async fn disk_decision(
    State(state): State<Arc<HttpState>>,
    Path(ticket): Path<String>,
) -> Response {
    let word = match state.disks.lock().await.decision(&ticket) {
        None => return (StatusCode::NOT_FOUND, "no such ticket\n").into_response(),
        Some(None) => "wait",
        Some(Some(decision)) => decision.word(),
    };
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("{word}\n"),
    )
        .into_response()
}

async fn artefact(
    State(state): State<Arc<HttpState>>,
    Path((arch, file)): Path<(String, String)>,
    Query(query): Query<BootQuery>,
) -> Response {
    let Some(release) =
        Arch::from_ipxe_name(&arch).and_then(|arch| state.artefacts.architectures.get(&arch))
    else {
        return (StatusCode::NOT_FOUND, "not served here\n").into_response();
    };
    let client = query.client();
    // iPXE names the machine; the installer's own downloads (the image and
    // its sums) don't, so they're logged by file alone.
    let log_request = || {
        (state.log)(match client.mac {
            Some(_) => format!("http: {client}: {arch}/{file}"),
            None => format!("http: {arch}/{file}"),
        })
    };
    if file == "installer.efi" {
        // From memory: the bytes `artefacts::load` hashed.
        log_request();
        let bytes = Bytes::from_owner(release.installer.clone());
        return (
            [
                (header::CONTENT_TYPE, content_type(&file).to_string()),
                (header::CONTENT_LENGTH, bytes.len().to_string()),
            ],
            bytes,
        )
            .into_response();
    }
    let Some(served) = release.files.get(&file) else {
        return (StatusCode::NOT_FOUND, "not served here\n").into_response();
    };
    // The disk image is too big to hold, and the installer checks its
    // hash against the signed sums before it's ever booted. Still, a file
    // replaced since the check isn't served.
    if !served.unchanged() {
        (state.log)(format!(
            "http: refusing {}: it changed after relish netboot checked it; restart to check it again",
            served.path.display()
        ));
        return (StatusCode::CONFLICT, "changed since it was checked\n").into_response();
    }
    let opened = match tokio::fs::File::open(&served.path).await {
        Ok(opened) => opened,
        Err(e) => {
            (state.log)(format!("http: {}: {e}", served.path.display()));
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    log_request();
    (
        [
            (header::CONTENT_TYPE, content_type(&file).to_string()),
            (header::CONTENT_LENGTH, served.size.to_string()),
        ],
        Body::from_stream(ReaderStream::new(opened)),
    )
        .into_response()
}

fn content_type(file: &str) -> &'static str {
    if file.ends_with(".efi") {
        "application/efi"
    } else if file.ends_with(".ipxe") || file.ends_with(".SHA256SUMS") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

/// Seconds since the Unix epoch, or 0 for a clock set before it.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `seconds` as `12 min` or `3 h 5 min`, for a log line.
pub(super) fn describe_age(seconds: u64) -> String {
    let minutes = seconds / 60;
    match minutes / 60 {
        0 => format!("{minutes} min"),
        hours => format!("{hours} h {} min", minutes % 60),
    }
}

async fn remember(state: Arc<HttpState>, client: BootClient) {
    let now = unix_now();
    // A `--reinstall` run writes the time into the record as well, so a
    // run restarted after this one holds the machine back (#2885).
    let result = if state.reinstall {
        let mut reinstalled = state.reinstalled.lock().await;
        if !reinstalled
            .iter()
            .any(|machine| machine.same_machine(&client))
        {
            reinstalled.push(client.clone());
        }
        state
            .installed
            .lock()
            .await
            .remember_reinstall(&client, now)
    } else {
        state.installed.lock().await.remember(&client, now)
    };
    match result {
        Ok(true) if state.reinstall => (state.log)(format!(
            "http: {client} installed; it gets exit for the rest of this run"
        )),
        Ok(true) => (state.log)(format!(
            "http: {client} installed; it gets exit from now on (--reinstall to install again)"
        )),
        Ok(false) if state.reinstall => (state.log)(format!(
            "http: {client} installed again; it gets exit for the rest of this run"
        )),
        Ok(false) => {}
        Err(e) => (state.log)(format!("http: couldn't remember {client}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::super::artefacts::{self, fixture};
    use super::super::installed::RECORD_FILE;
    use super::super::netlog;
    use super::*;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const MAC: &str = "52:54:00:12:34:56";

    struct Fixture {
        dir: tempfile::TempDir,
        state: Arc<HttpState>,
        lines: Arc<std::sync::Mutex<Vec<String>>>,
    }

    fn fixture_with(allowed: Vec<MacAddress>, reinstall: bool) -> Fixture {
        fixture_asking(allowed, reinstall, vec![], None, Duration::from_secs(30))
    }

    fn fixture_asking(
        allowed: Vec<MacAddress>,
        reinstall: bool,
        wipe: Vec<MacAddress>,
        operator: Option<mpsc::UnboundedSender<Question>>,
        question_timeout: Duration,
    ) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let (pkcs8, key) = crate::upgrade::signing::generate_keypair().unwrap();
        fixture::write_signed(
            dir.path(),
            "x86_64",
            &fixture::borrowed(&fixture::release("x86_64")),
            &pkcs8,
        );
        fixture::write_signed(
            dir.path(),
            "aarch64",
            &fixture::borrowed(&fixture::release("arm64")),
            &pkcs8,
        );
        let artefacts = artefacts::load(dir.path(), &[key], |_| {}).unwrap();
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = lines.clone();
        let state = Arc::new(HttpState {
            artefacts: Arc::new(artefacts),
            server: Ipv4Addr::new(192, 168, 1, 20),
            port: 8080,
            installed: Mutex::new(InstalledRecord::load(&dir.path().join(RECORD_FILE)).unwrap()),
            allowed,
            reinstall,
            reinstall_again: false,
            reinstalled: Mutex::new(Vec::new()),
            wipe,
            operator,
            question_timeout,
            disks: Mutex::new(DiskSession::default()),
            installs: Mutex::new(InstallTickets::default()),
            netlog: None,
            peers: SharedPeers::default(),
            log: Arc::new(move |line| sink.lock().unwrap().push(line)),
        });
        // Each machine the tests boot asked for its address over DHCP first.
        for mac in [
            MAC,
            "52:54:00:00:00:01",
            "52:54:00:00:00:02",
            "52:54:00:00:00:03",
        ] {
            netlog::learn(&state.peers, address_of(mac), mac.parse().unwrap());
        }
        Fixture { dir, state, lines }
    }

    /// The address the fixture's DHCP gave `mac`: 192.168.1.<its last byte>.
    fn address_of(mac: &str) -> Ipv4Addr {
        Ipv4Addr::new(192, 168, 1, u8::from_str_radix(&mac[15..], 16).unwrap())
    }

    /// Where a request for `uri` comes from: the machine its `mac=` names,
    /// at the address its DHCP request came from.
    fn requester(uri: &str) -> std::net::SocketAddr {
        let address = uri
            .split_once("mac=")
            .map_or(Ipv4Addr::new(192, 168, 1, 99), |(_, rest)| {
                address_of(&rest[..17])
            });
        std::net::SocketAddr::from((address, 50_000))
    }

    async fn get_path(
        state: &Arc<HttpState>,
        uri: &str,
    ) -> (StatusCode, Option<String>, Option<String>, Vec<u8>) {
        get_from(state, uri, requester(uri)).await
    }

    /// GET `uri` over a connection from `from`.
    async fn get_from(
        state: &Arc<HttpState>,
        uri: &str,
        from: std::net::SocketAddr,
    ) -> (StatusCode, Option<String>, Option<String>, Vec<u8>) {
        let mut request = Request::get(uri).body(Body::empty()).unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(from));
        let response = router(state.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let header = |name| {
            response
                .headers()
                .get(name)
                .map(|v: &axum::http::HeaderValue| v.to_str().unwrap().to_string())
        };
        let content_type = header(header::CONTENT_TYPE);
        let length = header(header::CONTENT_LENGTH);
        let body = response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, content_type, length, body)
    }

    /// iPXE's request for `mac`'s boot script. Each machine has a UUID of
    /// its own, since a UUID names a machine as surely as its MAC.
    fn boot_uri(mac: &str) -> String {
        let uuid = if mac == MAC {
            "4c4c4544-0042-3510-8051-b4c04f4b4e32".to_string()
        } else {
            format!("4c4c4544-0042-3510-8051-b4c04f4b4e{}", &mac[15..])
        };
        format!("/boot.ipxe?mac={mac}&uuid={uuid}&arch=x86_64")
    }

    /// Ask for `mac`'s boot script, as iPXE does, and return the install
    /// ticket on its command line.
    async fn install_ticket(state: &Arc<HttpState>, mac: &str) -> String {
        let (_, _, _, script) = get_path(state, &boot_uri(mac)).await;
        let script = String::from_utf8(script).unwrap();
        let start = script.find("&ticket=").expect("an install ticket") + "&ticket=".len();
        script[start..]
            .chars()
            .take_while(char::is_ascii_hexdigit)
            .collect()
    }

    async fn installed(state: &Arc<HttpState>, query: &str) -> StatusCode {
        let request = Request::post(format!("/installed?{query}"))
            .body(Body::empty())
            .unwrap();
        send(state, request).await.0
    }

    #[tokio::test]
    async fn the_installer_is_served_as_efi_with_its_length_under_both_arch_names() {
        let f = fixture_with(vec![], false);
        let (status, content_type, length, body) =
            get_path(&f.state, "/x86_64/installer.efi").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type.as_deref(), Some("application/efi"));
        assert_eq!(length.as_deref(), Some("9"));
        assert_eq!(body, b"installer");
        let (status, ..) = get_path(&f.state, "/arm64/installer.efi").await;
        assert_eq!(status, StatusCode::OK);
        let (status, ..) = get_path(&f.state, "/aarch64/installer.efi").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_disk_image_sums_and_signature_are_served_but_nothing_else() {
        let f = fixture_with(vec![], false);
        let version = fixture::VERSION;
        for file in [
            format!("reliaburger-os_{version}.raw.zst"),
            format!("reliaburger-os_{version}.SHA256SUMS"),
            format!("reliaburger-os_{version}.SHA256SUMS.sig"),
            "ipxe-snp-x86_64.efi".to_string(),
        ] {
            let (status, ..) = get_path(&f.state, &format!("/x86_64/{file}")).await;
            assert_eq!(status, StatusCode::OK, "{file}");
        }
        std::fs::write(f.dir.path().join("x86_64/secret.txt"), b"no").unwrap();
        for path in [
            "/x86_64/secret.txt",
            "/x86_64/netboot",
            "/x86_64/..%2Fx86_64%2Fsecret.txt",
            "/x86_64/netboot-installed.json",
            "/i386/installer.efi",
            "/x86_64",
        ] {
            let (status, ..) = get_path(&f.state, path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn a_file_replaced_after_the_check_is_not_served() {
        let f = fixture_with(vec![], false);
        std::fs::write(
            f.dir.path().join(format!(
                "x86_64/reliaburger-os_{}.raw.zst",
                fixture::VERSION
            )),
            b"swapped in later",
        )
        .unwrap();
        let (status, ..) = get_path(
            &f.state,
            &format!("/x86_64/reliaburger-os_{}.raw.zst", fixture::VERSION),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    /// A machine counts as installed when its installer says it installed,
    /// with its ticket: not when it fetched the installer. One whose
    /// install failed must get the install script again, not be sent to a
    /// blank disk.
    #[tokio::test]
    async fn a_new_machine_gets_the_install_script_then_exit_once_it_reports_it_installed() {
        let f = fixture_with(vec![], false);
        let (status, _, _, script) = get_path(&f.state, &boot_uri(MAC)).await;
        assert_eq!(status, StatusCode::OK);
        let script = String::from_utf8(script).unwrap();
        assert!(script.contains("set base http://192.168.1.20:8080/${buildarch}"));
        assert!(script.contains(
            "${base}/installer.efi?mac=52:54:00:12:34:56&uuid=4c4c4544-0042-3510-8051-b4c04f4b4e32 "
        ));
        assert!(script.contains(" reliaburger.done=http://192.168.1.20:8080/installed?mac=52:54:00:12:34:56&uuid=4c4c4544-0042-3510-8051-b4c04f4b4e32&ticket="), "{script}");

        let (status, ..) = get_path(
            &f.state,
            "/x86_64/installer.efi?mac=52:54:00:12:34:56&uuid=4c4c4544-0042-3510-8051-b4c04f4b4e32",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // Fetched, not installed: a failed install gets the script again.
        let (_, _, _, again) = get_path(&f.state, &boot_uri(MAC)).await;
        assert_ne!(again, EXIT_SCRIPT.as_bytes());
        assert!(!f.dir.path().join(RECORD_FILE).exists());

        let ticket = install_ticket(&f.state, MAC).await;
        assert_eq!(
            installed(&f.state, &format!("mac={MAC}&ticket={ticket}")).await,
            StatusCode::OK
        );
        let (_, _, _, script) = get_path(&f.state, &boot_uri(MAC)).await;
        assert_eq!(script, EXIT_SCRIPT.as_bytes());
        let record = std::fs::read_to_string(f.dir.path().join(RECORD_FILE)).unwrap();
        assert!(record.contains(MAC), "{record}");
        let lines = f.lines.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("installed; it gets exit from now on")),
            "{lines:?}"
        );
    }

    /// Anyone on the LAN can ask for a boot script naming any MAC. Only
    /// the address that MAC's DHCP request came from gets a ticket in it;
    /// anyone else gets the install script without one, as a machine that
    /// doesn't say who it is does.
    #[tokio::test]
    async fn a_ticket_is_only_issued_to_the_address_that_booted_the_machine() {
        let f = fixture_with(vec![], false);
        netlog::learn(
            &f.state.peers,
            Ipv4Addr::new(192, 168, 1, 51),
            MAC.parse().unwrap(),
        );
        let stranger = std::net::SocketAddr::from(([192, 168, 1, 99], 50_000));
        let (status, _, _, script) = get_from(&f.state, &boot_uri(MAC), stranger).await;
        assert_eq!(status, StatusCode::OK);
        let script = String::from_utf8(script).unwrap();
        assert!(script.contains("installer.efi"), "{script}");
        assert!(!script.contains("&ticket="), "{script}");

        let machine = std::net::SocketAddr::from(([192, 168, 1, 51], 50_000));
        let (_, _, _, script) = get_from(&f.state, &boot_uri(MAC), machine).await;
        assert!(String::from_utf8(script).unwrap().contains("&ticket="));
    }

    #[tokio::test]
    async fn a_new_ticket_for_a_machine_cancels_its_older_one() {
        let f = fixture_with(vec![], false);
        let first = install_ticket(&f.state, MAC).await;
        let second = install_ticket(&f.state, MAC).await;
        assert_eq!(
            installed(&f.state, &format!("mac={MAC}&ticket={first}")).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            installed(&f.state, &format!("mac={MAC}&ticket={second}")).await,
            StatusCode::OK
        );
    }

    /// Anyone on the LAN can name a MAC; only the machine that was sent the
    /// install script knows its ticket.
    #[tokio::test]
    async fn an_installed_report_needs_the_machines_own_ticket() {
        let f = fixture_with(vec![], false);
        let ticket = install_ticket(&f.state, MAC).await;
        let other = install_ticket(&f.state, "52:54:00:00:00:02").await;
        for query in [
            format!("mac={MAC}"),
            format!("mac={MAC}&ticket=0123456789abcdef0123456789abcdef"),
            format!("mac={MAC}&ticket={other}"),
            format!("mac=52:54:00:00:00:03&ticket={ticket}"),
        ] {
            assert_eq!(
                installed(&f.state, &query).await,
                StatusCode::FORBIDDEN,
                "{query}"
            );
        }
        assert!(!f.dir.path().join(RECORD_FILE).exists());
        assert_eq!(
            installed(&f.state, &format!("mac={MAC}&ticket={ticket}")).await,
            StatusCode::OK
        );
        // A ticket is good once.
        assert_eq!(
            installed(&f.state, &format!("mac={MAC}&ticket={ticket}")).await,
            StatusCode::FORBIDDEN
        );
    }

    /// relish hashes the installer, the trust anchor that checks the disk
    /// image, and then sends exactly those bytes, whatever happens on disk.
    #[tokio::test]
    async fn the_installer_is_sent_from_the_bytes_that_were_checked() {
        let f = fixture_with(vec![], false);
        let path = f.dir.path().join(format!(
            "x86_64/reliaburger-os-installer_{}.efi",
            fixture::VERSION
        ));
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        // Same size, same modification time, different bytes.
        std::fs::write(&path, b"INSTALLER").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let (status, _, length, body) = get_path(&f.state, "/x86_64/installer.efi").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(length.as_deref(), Some("9"));
        assert_eq!(body, b"installer");
    }

    #[tokio::test]
    async fn a_download_that_names_no_machine_is_logged_by_file_alone() {
        let f = fixture_with(vec![], false);
        let image = format!("/x86_64/reliaburger-os_{}.raw.zst", fixture::VERSION);
        let (status, ..) = get_path(&f.state, &image).await;
        assert_eq!(status, StatusCode::OK);
        let lines = f.lines.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l == &format!("http: x86_64{}", &image[7..])),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("unknown MAC")),
            "{lines:?}"
        );
    }

    /// Over a real connection, as iPXE fetches it: the whole installer
    /// arrives, and fetching it marks nothing.
    #[tokio::test]
    async fn downloading_the_installer_over_tcp_marks_nothing() {
        let f = fixture_with(vec![], false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = router(f.state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let response = reqwest::get(format!("http://{address}/x86_64/installer.efi?mac={MAC}"))
            .await
            .unwrap();
        assert!(response.status().is_success());
        assert_eq!(&response.bytes().await.unwrap()[..], b"installer");
        assert!(!f.dir.path().join(RECORD_FILE).exists());
    }

    #[tokio::test]
    async fn fetching_other_files_does_not_mark_a_machine_installed() {
        let f = fixture_with(vec![], false);
        get_path(&f.state, &format!("/x86_64/ipxe-snp-x86_64.efi?mac={MAC}")).await;
        let (_, _, _, script) = get_path(&f.state, &boot_uri(MAC)).await;
        assert_ne!(script, EXIT_SCRIPT.as_bytes());
    }

    #[tokio::test]
    async fn reinstall_serves_the_install_script_to_installed_machines() {
        let f = fixture_with(vec![], true);
        let earlier_run = BootClient::from_query(Some(MAC), None, None);
        f.state
            .installed
            .lock()
            .await
            .remember(&earlier_run, 1)
            .unwrap();
        let (_, _, _, script) = get_path(&f.state, &boot_uri(MAC)).await;
        let script = String::from_utf8(script).unwrap();
        assert!(script.contains("installer.efi"), "{script}");
        assert!(script.contains(" reliaburger.reinstall=1 "), "{script}");
    }

    /// A machine whose firmware tries the network first would otherwise
    /// reinstall on every boot: `--reinstall` installs each machine once.
    #[tokio::test]
    async fn reinstall_installs_each_machine_once_per_run() {
        let f = fixture_with(vec![], true);
        let earlier_run = BootClient::from_query(Some(MAC), None, None);
        f.state
            .installed
            .lock()
            .await
            .remember(&earlier_run, 1)
            .unwrap();
        let ticket = install_ticket(&f.state, MAC).await;
        assert_eq!(
            installed(&f.state, &format!("mac={MAC}&ticket={ticket}")).await,
            StatusCode::OK
        );
        let (_, _, _, script) = get_path(&f.state, &boot_uri(MAC)).await;
        assert_eq!(script, EXIT_SCRIPT.as_bytes());
        let lines = f.lines.lock().unwrap().join("\n");
        assert!(
            lines.contains("installed again; it gets exit for the rest of this run"),
            "{lines}"
        );
        // #2624: `--reinstall` is what's running, so the exit line can't
        // tell the reader to pass it.
        assert!(
            lines.contains("exit (reinstalled already in this run)"),
            "{lines}"
        );
        assert!(!lines.contains("--reinstall to install again"), "{lines}");
    }

    /// #2624: a machine new to the record, installed under `--reinstall`,
    /// gets the same wording as one installed again.
    #[tokio::test]
    async fn reinstall_logs_a_first_install_as_this_run_only() {
        let f = fixture_with(vec![], true);
        let ticket = install_ticket(&f.state, MAC).await;
        assert_eq!(
            installed(&f.state, &format!("mac={MAC}&ticket={ticket}")).await,
            StatusCode::OK
        );
        let (_, _, _, script) = get_path(&f.state, &boot_uri(MAC)).await;
        assert_eq!(script, EXIT_SCRIPT.as_bytes());
        let lines = f.lines.lock().unwrap().join("\n");
        assert!(
            lines.contains("installed; it gets exit for the rest of this run"),
            "{lines}"
        );
        assert!(
            lines.contains("exit (reinstalled already in this run)"),
            "{lines}"
        );
        assert!(!lines.contains("--reinstall to install again"), "{lines}");
    }

    /// The 5 December wipe (#2885): a `--reinstall --wipe` run installed a
    /// machine, stopped, and the same command started again. The new run
    /// reads the record and gives that machine exit, and says how to
    /// install it again.
    #[tokio::test]
    async fn a_restarted_reinstall_run_gives_exit_to_a_machine_the_last_one_installed() {
        let first = fixture_with(vec![], true);
        let ticket = install_ticket(&first.state, MAC).await;
        assert_eq!(
            installed(&first.state, &format!("mac={MAC}&ticket={ticket}")).await,
            StatusCode::OK
        );

        let restarted = fixture_with(vec![], true);
        *restarted.state.installed.lock().await =
            InstalledRecord::load(&first.dir.path().join(RECORD_FILE)).unwrap();
        let (_, _, _, script) = get_path(&restarted.state, &boot_uri(MAC)).await;
        assert_eq!(script, EXIT_SCRIPT.as_bytes());
        let lines = restarted.lines.lock().unwrap().join("\n");
        assert!(
            lines.contains(
                "exit (a --reinstall run installed it 0 min ago, within the last 24 h; --reinstall-again to install it again)"
            ),
            "{lines}"
        );

        // A machine that run didn't install still installs.
        let (_, _, _, other) = get_path(&restarted.state, &boot_uri("52:54:00:00:00:01")).await;
        assert!(String::from_utf8(other).unwrap().contains("installer.efi"));
    }

    /// `--reinstall-again` installs over a machine a recent `--reinstall`
    /// run installed, once in this run, as `--reinstall` does.
    #[tokio::test]
    async fn reinstall_again_installs_a_recently_reinstalled_machine_once() {
        let mut f = fixture_with(vec![], true);
        Arc::get_mut(&mut f.state).unwrap().reinstall_again = true;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        f.state
            .installed
            .lock()
            .await
            .remember_reinstall(&BootClient::from_query(Some(MAC), None, None), now - 60)
            .unwrap();
        let ticket = install_ticket(&f.state, MAC).await;
        assert_eq!(
            installed(&f.state, &format!("mac={MAC}&ticket={ticket}")).await,
            StatusCode::OK
        );
        let (_, _, _, script) = get_path(&f.state, &boot_uri(MAC)).await;
        assert_eq!(script, EXIT_SCRIPT.as_bytes());
        let lines = f.lines.lock().unwrap().join("\n");
        assert!(
            lines.contains("exit (reinstalled already in this run)"),
            "{lines}"
        );
        let reinstalled_at = f.state.installed.lock().await.machines()[0].reinstalled_at;
        assert!(
            reinstalled_at.is_some_and(|at| at >= now),
            "{reinstalled_at:?}"
        );
    }

    /// Without `--reinstall`, the hint to pass it stays.
    #[tokio::test]
    async fn without_reinstall_an_installed_machine_is_told_how_to_install_again() {
        let f = fixture_with(vec![], false);
        let ticket = install_ticket(&f.state, MAC).await;
        assert_eq!(
            installed(&f.state, &format!("mac={MAC}&ticket={ticket}")).await,
            StatusCode::OK
        );
        let (_, _, _, script) = get_path(&f.state, &boot_uri(MAC)).await;
        assert_eq!(script, EXIT_SCRIPT.as_bytes());
        let lines = f.lines.lock().unwrap().join("\n");
        assert!(
            lines.contains("exit (installed already; --reinstall to install again)"),
            "{lines}"
        );
    }

    #[tokio::test]
    async fn without_reinstall_the_install_script_keeps_reliaburger_on_disk() {
        let f = fixture_with(vec![], false);
        let (_, _, _, script) = get_path(&f.state, &boot_uri(MAC)).await;
        let script = String::from_utf8(script).unwrap();
        assert!(script.contains("installer.efi"), "{script}");
        assert!(!script.contains("reliaburger.reinstall"), "{script}");
    }

    #[tokio::test]
    async fn a_machine_off_the_mac_list_gets_exit() {
        let f = fixture_with(vec![MAC.parse().unwrap()], false);
        let (_, _, _, script) = get_path(&f.state, &boot_uri("52:54:00:00:00:01")).await;
        assert_eq!(script, NOT_ALLOWED_SCRIPT.as_bytes());
        let (_, _, _, script) = get_path(&f.state, &boot_uri(MAC)).await;
        assert!(String::from_utf8(script).unwrap().contains("installer.efi"));
    }

    const USED: &str = concat!(
        r#"NAME="/dev/vda" TYPE="disk" SIZE="8589934592" PTTYPE="gpt" FSTYPE="" LABEL="" PARTLABEL="""#,
        "\n",
        r#"NAME="/dev/vda1" TYPE="part" SIZE="1048576" PTTYPE="gpt" FSTYPE="ext4" LABEL="ThinOS" PARTLABEL="""#,
        "\n",
    );
    const BLANK: &str = r#"NAME="/dev/vda" TYPE="disk" SIZE="8589934592" PTTYPE="" FSTYPE="" LABEL="" PARTLABEL="""#;

    async fn send(state: &Arc<HttpState>, request: Request<Body>) -> (StatusCode, String) {
        let response = router(state.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn report(state: &Arc<HttpState>, query: &str, body: &str) -> (StatusCode, String) {
        let request = Request::post(format!("/disk?{query}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        send(state, request).await
    }

    async fn verdict(state: &Arc<HttpState>, ticket: &str) -> (StatusCode, String) {
        let request = Request::get(format!("/disk/{}", ticket.trim()))
            .body(Body::empty())
            .unwrap();
        send(state, request).await
    }

    /// Poll as the installer does until the answer isn't `wait`.
    async fn settled(state: &Arc<HttpState>, ticket: &str) -> String {
        for _ in 0..500 {
            let (status, word) = verdict(state, ticket).await;
            assert_eq!(status, StatusCode::OK);
            if word != "wait\n" {
                return word;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no decision for ticket {ticket}");
    }

    type Prompts = Arc<std::sync::Mutex<Vec<String>>>;

    /// An operator at the terminal: questions are printed to the returned
    /// prompts, and whatever is sent on the returned channel is typed.
    fn operator() -> (
        mpsc::UnboundedSender<Question>,
        mpsc::UnboundedSender<String>,
        Prompts,
    ) {
        let (ask, questions) = mpsc::unbounded_channel();
        let (type_line, lines) = mpsc::unbounded_channel();
        let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = prompts.clone();
        tokio::spawn(crate::relish::netboot::wipe::ask_operator(
            questions,
            lines,
            std::time::Duration::ZERO,
            move |line| sink.lock().unwrap().push(line),
        ));
        (ask, type_line, prompts)
    }

    async fn wait_for_prompt(prompts: &Prompts) -> String {
        loop {
            if let Some(prompt) = prompts.lock().unwrap().first() {
                return prompt.clone();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The whole exchange over a real connection, as the installer's curl
    /// does it: report, poll while the operator reads the question, see
    /// the yes arrive.
    #[tokio::test]
    async fn a_used_disk_is_reported_and_wiped_after_the_operators_yes_over_tcp() {
        let (ask, type_line, prompts) = operator();
        let f = fixture_asking(vec![], false, vec![], Some(ask), Duration::from_secs(30));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = router(f.state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = reqwest::Client::new();

        let install = install_ticket(&f.state, MAC).await;
        let response = client
            .post(format!("http://{address}/disk?mac={MAC}&ticket={install}"))
            .body(USED)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let ticket = response.text().await.unwrap().trim().to_string();
        let poll = || async {
            client
                .get(format!("http://{address}/disk/{ticket}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        };
        assert_eq!(poll().await, "wait\n");
        let prompt = wait_for_prompt(&prompts).await;
        assert!(
            prompt.starts_with(&format!(
                "{MAC}: /dev/vda, 8.6 GB, gpt, 1 partition: ext4 \"ThinOS\""
            )),
            "{prompt}"
        );
        assert!(prompt.ends_with("wipe? [y/N]"), "{prompt}");
        type_line.send("yes".to_string()).unwrap();
        let mut word = poll().await;
        for _ in 0..500 {
            if word != "wait\n" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            word = poll().await;
        }
        assert_eq!(word, "wipe\n");
        let lines = f.lines.lock().unwrap();
        assert!(lines.iter().any(|l| l.contains("wiping")), "{lines:?}");
    }

    #[tokio::test]
    async fn a_no_leaves_the_disk_and_the_machine_gets_exit_for_the_rest_of_the_session() {
        let (ask, type_line, prompts) = operator();
        let f = fixture_asking(vec![], false, vec![], Some(ask), Duration::from_secs(30));
        let install = install_ticket(&f.state, MAC).await;
        get_path(&f.state, &format!("/x86_64/installer.efi?mac={MAC}")).await;
        let query = format!("mac={MAC}&ticket={install}");
        let (status, ticket) = report(&f.state, &query, USED).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        wait_for_prompt(&prompts).await;
        type_line.send("n".to_string()).unwrap();
        assert_eq!(settled(&f.state, &ticket).await, "decline\n");
        assert!(!f.dir.path().join(RECORD_FILE).exists());
        let (_, _, _, script) = get_path(&f.state, &boot_uri(MAC)).await;
        assert_eq!(script, DECLINED_SCRIPT.as_bytes());
        // Reporting again with the same ticket is refused, and asks nothing.
        let (status, _) = report(&f.state, &query, USED).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(prompts.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn no_answer_in_time_declines() {
        let (ask, _type_line, _prompts) = operator();
        let f = fixture_asking(vec![], false, vec![], Some(ask), Duration::from_millis(50));
        let install = install_ticket(&f.state, MAC).await;
        let (_, ticket) = report(&f.state, &format!("mac={MAC}&ticket={install}"), USED).await;
        assert_eq!(settled(&f.state, &ticket).await, "decline\n");
    }

    #[tokio::test]
    async fn a_listed_machine_is_wiped_without_a_question() {
        let (ask, _type_line, prompts) = operator();
        let f = fixture_asking(
            vec![],
            false,
            vec![MAC.parse().unwrap()],
            Some(ask),
            Duration::from_secs(30),
        );
        let install = install_ticket(&f.state, MAC).await;
        let (_, ticket) = report(&f.state, &format!("mac={MAC}&ticket={install}"), USED).await;
        assert_eq!(settled(&f.state, &ticket).await, "wipe\n");
        assert!(prompts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn without_a_terminal_only_listed_machines_are_wiped() {
        let f = fixture_asking(
            vec![],
            false,
            vec!["52:54:00:00:00:09".parse().unwrap()],
            None,
            Duration::from_secs(30),
        );
        let install = install_ticket(&f.state, MAC).await;
        let (_, ticket) = report(&f.state, &format!("mac={MAC}&ticket={install}"), USED).await;
        assert_eq!(settled(&f.state, &ticket).await, "decline\n");
        let lines = f.lines.lock().unwrap();
        assert!(lines.iter().any(|l| l.contains("--wipe")), "{lines:?}");
    }

    /// An installed, claimed node: its data volume carries the node label.
    const NODE: &str = concat!(
        r#"NAME="/dev/vda" TYPE="disk" SIZE="8589934592" PTTYPE="gpt" FSTYPE="" LABEL="" PARTLABEL="""#,
        "\n",
        r#"NAME="/dev/vda4" TYPE="part" SIZE="4000000000" PTTYPE="gpt" FSTYPE="btrfs" LABEL="reliaburger-node" PARTLABEL="reliaburger-data""#,
        "\n",
    );

    /// #2885: `--wipe` listed the machine, but its disk holds a node, so
    /// the operator is asked anyway, and only their yes wipes it.
    #[tokio::test]
    async fn a_listed_machine_holding_a_node_is_asked_first() {
        let (ask, type_line, prompts) = operator();
        let f = fixture_asking(
            vec![],
            false,
            vec![MAC.parse().unwrap()],
            Some(ask),
            Duration::from_secs(30),
        );
        let install = install_ticket(&f.state, MAC).await;
        let (_, ticket) = report(&f.state, &format!("mac={MAC}&ticket={install}"), NODE).await;
        let prompt = wait_for_prompt(&prompts).await;
        assert!(
            prompt.contains("it holds a Reliaburger node's data"),
            "{prompt}"
        );
        assert!(prompt.ends_with("wipe? [y/N]"), "{prompt}");
        assert_eq!(verdict(&f.state, &ticket).await.1, "wait\n");
        type_line.send("y".to_string()).unwrap();
        assert_eq!(settled(&f.state, &ticket).await, "wipe\n");
    }

    /// The 5 December run had a terminal; a run without one must not wipe
    /// a node either, whatever `--wipe` lists.
    #[tokio::test]
    async fn without_a_terminal_a_listed_node_keeps_its_disk() {
        let f = fixture_asking(
            vec![],
            false,
            vec![MAC.parse().unwrap()],
            None,
            Duration::from_secs(30),
        );
        let install = install_ticket(&f.state, MAC).await;
        let (_, ticket) = report(&f.state, &format!("mac={MAC}&ticket={install}"), NODE).await;
        assert_eq!(settled(&f.state, &ticket).await, "decline\n");
        let lines = f.lines.lock().unwrap();
        assert!(
            lines.iter().any(|l| l.contains(
                "leaving it alone (it holds a node's data, and there's no terminal to ask on)"
            )),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn a_blank_disk_installs_without_a_question() {
        let f = fixture_with(vec![], false);
        let install = install_ticket(&f.state, MAC).await;
        let (_, ticket) = report(&f.state, &format!("mac={MAC}&ticket={install}"), BLANK).await;
        assert_eq!(settled(&f.state, &ticket).await, "install\n");
    }

    /// Nothing a machine sends can decide: the report endpoint takes only
    /// lsblk output, and the decision endpoint only reads.
    #[tokio::test]
    async fn a_machine_cannot_answer_its_own_question() {
        let f = fixture_asking(
            vec![MAC.parse().unwrap()],
            false,
            vec![],
            None,
            Duration::from_secs(30),
        );
        let install = install_ticket(&f.state, MAC).await;
        let (status, ticket) = report(&f.state, &format!("mac={MAC}&ticket={install}"), USED).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            let request = Request::builder()
                .method(method)
                .uri(format!("/disk/{}", ticket.trim()))
                .body(Body::from("wipe"))
                .unwrap();
            let (status, _) = send(&f.state, request).await;
            assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method}");
        }
        assert_eq!(settled(&f.state, &ticket).await, "decline\n");
        // A report that's a decision, not a disk, is refused.
        let (status, _) = report(&f.state, &format!("mac={MAC}&ticket={install}"), "wipe\n").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // So is a disk report without this machine's install ticket.
        let (status, _) = report(&f.state, &format!("mac={MAC}"), USED).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // So is a report nobody can be asked about, or from a machine the
        // --mac list leaves out, or one too big to be lsblk's.
        let (status, _) = report(&f.state, "", USED).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = report(&f.state, "mac=52:54:00:00:00:01", USED).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = report(&f.state, &format!("mac={MAC}"), &"x".repeat(70_000)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = verdict(&f.state, "0123456789abcdef").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
