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

// Each test binary that includes this uses part of it.
#![allow(dead_code)]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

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
}

/// A free loopback port. Another process could take it before the caller
/// binds it; the tests run in their own binary, so that's rare.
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

impl Pebble {
    /// Start Pebble and its DNS server from the binaries in `bin`, and wait
    /// until the directory answers.
    pub async fn start(bin: &Path, options: PebbleOptions) -> Pebble {
        let work = tempfile::tempdir().unwrap();
        let (root_pem, cert_pem, key_pem) = directory_certificate();
        std::fs::write(work.path().join("root.pem"), &root_pem).unwrap();
        std::fs::write(work.path().join("cert.pem"), &cert_pem).unwrap();
        std::fs::write(work.path().join("key.pem"), &key_pem).unwrap();

        let dns_port = free_port();
        let dns_management_port = free_port();
        let listen_port = free_port();
        let management_port = free_port();
        let config = serde_json::json!({
            "pebble": {
                "listenAddress": format!("127.0.0.1:{listen_port}"),
                "managementListenAddress": format!("127.0.0.1:{management_port}"),
                "certificate": work.path().join("cert.pem"),
                "privateKey": work.path().join("key.pem"),
                "httpPort": options.http_port,
                "tlsPort": free_port(),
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

        let started = Pebble {
            directory: format!("https://127.0.0.1:{listen_port}/dir"),
            directory_root_pem: root_pem,
            management: format!("https://127.0.0.1:{management_port}"),
            log_dir,
            pebble,
            dns,
            _work: work,
        };
        started.wait_for_directory().await;
        started
    }

    /// A client that trusts the directory's root.
    pub fn client(&self) -> reqwest::Client {
        let _ = rustls::crypto::ring::default_provider().install_default();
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

    async fn wait_for_directory(&self) {
        let client = self.client();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let last = match client.get(&self.directory).send().await {
                Ok(response) if response.status().is_success() => return,
                Ok(response) => format!(
                    "status {}: {}",
                    response.status(),
                    response.text().await.unwrap_or_default()
                ),
                Err(error) => format!("{error:?}"),
            };
            assert!(
                tokio::time::Instant::now() < deadline,
                "Pebble's directory never answered ({last}); logs:\n{}",
                self.logs()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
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
