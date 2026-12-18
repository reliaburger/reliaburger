//! Pebble, Let's Encrypt's test ACME CA, run as a child process (#1667).
//!
//! `scripts/pebble/fetch.sh` downloads the pinned binaries;
//! `RELIABURGER_PEBBLE_DIR` names the directory that holds them. Each
//! [`Pebble`] gets its own ports, its own directory certificate (a fresh
//! root, which is what a test trusts as "Pebble's root"), and its own
//! `pebble-challtestsrv`, which answers every DNS name with 127.0.0.1 so the
//! CA's HTTP-01 validation reaches the ingress under test.
//!
//! Dropping a `Pebble` kills both children by their handles.
//!
//! Its ports come from the leased test range in `bun_process.rs`, so a test
//! binary that includes this module also includes that one as
//! `mod bun_process`.

// Each test binary that includes this uses part of it.
#![allow(dead_code)]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use super::bun_process::{PortBlockReservation, reserve_port_block_lease};

/// The environment variable naming the directory with `pebble` and
/// `pebble-challtestsrv`.
pub const PEBBLE_DIR_ENV: &str = "RELIABURGER_PEBBLE_DIR";

/// How Pebble is configured for one test.
pub struct PebbleOptions {
    /// The port Pebble's validation authority connects to for HTTP-01: the
    /// ingress's plain listener.
    pub http_port: u16,
    /// How long the certificates it issues last.
    pub validity: Duration,
}

/// A running Pebble and its DNS server.
pub struct Pebble {
    /// The ACME directory URL.
    pub directory: String,
    /// The root that signed the directory's TLS certificate, as PEM.
    pub directory_root_pem: String,
    /// Pebble's management API, which serves its issuing roots.
    pub management: String,
    /// Where both children write their output.
    pub log_dir: PathBuf,
    pebble: Child,
    dns: Child,
    _work: tempfile::TempDir,
    // Held until both children are gone, so no other test leases a port
    // they bind.
    _lease: Option<PortBlockReservation>,
}

/// A free loopback port from the kernel. Another process can take it before
/// the caller binds it; Pebble's own ports come from [`PebblePorts::fresh`]
/// instead (#3026).
pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The directory with the Pebble binaries, or `None` when the test should
/// say how to get them.
pub fn pebble_dir() -> Option<PathBuf> {
    std::env::var_os(PEBBLE_DIR_ENV).map(PathBuf::from)
}

/// The loopback ports one start of Pebble and its DNS server binds.
#[derive(Debug)]
pub struct PebblePorts {
    /// The ACME directory's listener.
    pub listen: u16,
    /// Pebble's management API.
    pub management: u16,
    /// challtestsrv's DNS server.
    pub dns: u16,
    /// challtestsrv's management API.
    pub dns_management: u16,
    /// The TLS-ALPN-01 port Pebble validates against (it connects, never
    /// binds, but it must not clash with anything).
    pub tls: u16,
    /// The lease on the block the ports came from, which the started
    /// [`Pebble`] holds for its lifetime.
    pub lease: Option<PortBlockReservation>,
}

/// How many ports [`PebblePorts::fresh`] leases.
const PORT_COUNT: u16 = 5;

impl PebblePorts {
    /// Five loopback ports from the leased test range (#3026). The lease
    /// checks each is free for TCP and UDP (challtestsrv serves DNS on
    /// both), and no other test process leases them while it's held. A
    /// process outside the test suite can still take one, which
    /// [`Pebble::start_with_ports`] retries.
    pub fn fresh() -> PebblePorts {
        let lease = reserve_port_block_lease(PORT_COUNT);
        let base = lease.base;
        PebblePorts {
            listen: base,
            management: base + 1,
            dns: base + 2,
            dns_management: base + 3,
            tls: base + 4,
            lease: Some(lease),
        }
    }
}

/// How many times [`Pebble::start`] picks fresh ports after a child lost
/// one, before it gives up.
const START_ATTEMPTS: usize = 3;

impl Pebble {
    /// Start Pebble and its DNS server from the binaries in `bin`, and wait
    /// until the directory answers.
    pub async fn start(bin: &Path, options: PebbleOptions) -> Pebble {
        Pebble::start_with_ports(bin, options, PebblePorts::fresh).await
    }

    /// Like [`Pebble::start`], with each attempt's ports from `ports`. When
    /// a child exits before the directory answers, or reports `address
    /// already in use`, a process outside the lease scheme took one of its
    /// ports: both children are killed, the lease is dropped, and the next
    /// attempt starts on the next ports (#3026).
    pub async fn start_with_ports(
        bin: &Path,
        options: PebbleOptions,
        mut ports: impl FnMut() -> PebblePorts,
    ) -> Pebble {
        let mut lost = Vec::new();
        for _ in 0..START_ATTEMPTS {
            let mut started = Pebble::spawn(bin, &options, ports());
            match started.wait_for_directory().await {
                Ok(()) => return started,
                // Dropping `started` kills and reaps both children.
                Err(logs) => lost.push(logs),
            }
        }
        panic!(
            "Pebble lost its ports on all {START_ATTEMPTS} attempts; logs:\n{}",
            lost.join("\n=== next attempt\n")
        );
    }

    fn spawn(bin: &Path, options: &PebbleOptions, ports: PebblePorts) -> Pebble {
        let work = tempfile::tempdir().unwrap();
        let (root_pem, cert_pem, key_pem) = directory_certificate();
        std::fs::write(work.path().join("root.pem"), &root_pem).unwrap();
        std::fs::write(work.path().join("cert.pem"), &cert_pem).unwrap();
        std::fs::write(work.path().join("key.pem"), &key_pem).unwrap();

        let PebblePorts {
            listen: listen_port,
            management: management_port,
            dns: dns_port,
            dns_management: dns_management_port,
            tls: tls_port,
            lease,
        } = ports;
        let config = serde_json::json!({
            "pebble": {
                "listenAddress": format!("127.0.0.1:{listen_port}"),
                "managementListenAddress": format!("127.0.0.1:{management_port}"),
                "certificate": work.path().join("cert.pem"),
                "privateKey": work.path().join("key.pem"),
                "httpPort": options.http_port,
                "tlsPort": tls_port,
                "ocspResponderURL": "",
                "externalAccountBindingRequired": false,
                "retryAfter": { "authz": 1, "order": 1 },
                "keyAlgorithm": "ecdsa",
                "profiles": {
                    "default": {
                        "description": "the test's lifetime",
                        "validityPeriod": options.validity.as_secs(),
                    }
                }
            }
        });
        let config_path = work.path().join("pebble-config.json");
        std::fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

        let log_dir = work.path().to_path_buf();
        let log = |name: &str| std::fs::File::create(log_dir.join(name)).unwrap();
        let dns = Command::new(bin.join("pebble-challtestsrv"))
            .args([
                "-dnsserver",
                &format!("127.0.0.1:{dns_port}"),
                "-management",
                &format!("127.0.0.1:{dns_management_port}"),
                "-defaultIPv4",
                "127.0.0.1",
                "-defaultIPv6",
                "",
                "-http01",
                "",
                "-https01",
                "",
                "-tlsalpn01",
                "",
                "-doh",
                "",
            ])
            .stdout(log("challtestsrv.log"))
            .stderr(log("challtestsrv.err.log"))
            .stdin(Stdio::null())
            .spawn()
            .expect("start pebble-challtestsrv");
        let pebble = Command::new(bin.join("pebble"))
            .arg("-config")
            .arg(&config_path)
            .arg("-dnsserver")
            .arg(format!("127.0.0.1:{dns_port}"))
            // No random validation delay, and no injected bad nonces: retries
            // are 0 in this suite, so the CA must behave deterministically.
            .env("PEBBLE_VA_NOSLEEP", "1")
            .env("PEBBLE_WFE_NONCEREJECT", "0")
            .stdout(log("pebble.log"))
            .stderr(log("pebble.err.log"))
            .stdin(Stdio::null())
            .spawn()
            .expect("start pebble");

        Pebble {
            directory: format!("https://127.0.0.1:{listen_port}/dir"),
            directory_root_pem: root_pem,
            management: format!("https://127.0.0.1:{management_port}"),
            log_dir,
            pebble,
            dns,
            _work: work,
            _lease: lease,
        }
    }

    /// A client that trusts the directory's root.
    pub fn client(&self) -> reqwest::Client {
        let _ = reliaburger::tls_provider::ring().install_default();
        reqwest::Client::builder()
            .tls_certs_only([
                reqwest::Certificate::from_pem(self.directory_root_pem.as_bytes()).unwrap(),
            ])
            .timeout(Duration::from_secs(10))
            // ACME servers refuse a request with no User-Agent (RFC 8555 §6.1).
            .user_agent("reliaburger-tests")
            .build()
            .unwrap()
    }

    /// Wait until the directory answers. `Err` carries the logs when a
    /// child lost a port: it exited, or says `address already in use`. A
    /// directory that stays silent for 20 s with both children up panics.
    async fn wait_for_directory(&mut self) -> Result<(), String> {
        let client = self.client();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            // A short per-request timeout: when another process holds the
            // directory's port, the request can hang rather than fail.
            let request = client.get(&self.directory).timeout(Duration::from_secs(2));
            let last = match request.send().await {
                Ok(response) if response.status().is_success() => {
                    // challtestsrv's DNS bind can fail while Pebble serves.
                    if self.lost_a_port() {
                        return Err(self.logs());
                    }
                    return Ok(());
                }
                Ok(response) => format!(
                    "status {}: {}",
                    response.status(),
                    response.text().await.unwrap_or_default()
                ),
                Err(error) => format!("{error:?}"),
            };
            if self.lost_a_port() {
                return Err(self.logs());
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Pebble's directory never answered ({last}); logs:\n{}",
                self.logs()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Whether either child has exited or failed to bind one of its ports.
    fn lost_a_port(&mut self) -> bool {
        let exited = |child: &mut Child| !matches!(child.try_wait(), Ok(None));
        if exited(&mut self.pebble) || exited(&mut self.dns) {
            return true;
        }
        [
            "pebble.err.log",
            "challtestsrv.err.log",
            "pebble.log",
            "challtestsrv.log",
        ]
        .iter()
        .any(|name| {
            std::fs::read_to_string(self.log_dir.join(name))
                .is_ok_and(|text| text.contains("address already in use"))
        })
    }

    /// The root Pebble issues certificates under, as PEM. A client that
    /// trusts it trusts what the cluster was issued.
    pub async fn issuing_root_pem(&self) -> String {
        self.client()
            .get(format!("{}/roots/0", self.management))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    }

    /// Both children's output, for a failure message.
    pub fn logs(&self) -> String {
        ["pebble.log", "pebble.err.log", "challtestsrv.err.log"]
            .iter()
            .map(|name| {
                let text = std::fs::read_to_string(self.log_dir.join(name)).unwrap_or_default();
                format!("--- {name}\n{text}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Drop for Pebble {
    fn drop(&mut self) {
        let _ = self.pebble.kill();
        let _ = self.dns.kill();
        let _ = self.pebble.wait();
        let _ = self.dns.wait();
    }
}

/// A fresh root, and a leaf it signed for `localhost` and 127.0.0.1, all PEM:
/// what Pebble's directory serves, and what a test trusts.
fn directory_certificate() -> (String, String, String) {
    let root_key = rcgen::KeyPair::generate().unwrap();
    let mut root_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    root_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    root_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "reliaburger test Pebble root");
    let root = root_params.self_signed(&root_key).unwrap();
    let issuer = rcgen::Issuer::from_params(&root_params, &root_key);

    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let mut leaf_params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    leaf_params
        .subject_alt_names
        .push(rcgen::SanType::IpAddress("127.0.0.1".parse().unwrap()));
    let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
    (root.pem(), leaf.pem(), leaf_key.serialize_pem())
}
