/// Types and configuration for the Wrapper ingress proxy.
use std::net::SocketAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Errors from Wrapper operations.
#[derive(Debug, thiserror::Error)]
pub enum WrapperError {
    #[error("failed to bind ingress listener on {addr}: {reason}")]
    BindFailed { addr: SocketAddr, reason: String },

    #[error("proxy request failed: {0}")]
    ProxyFailed(String),

    #[error("WebSocket upgrade failed: {0}")]
    WebSocketUpgradeFailed(String),

    #[error("wrapper not running")]
    NotRunning,
}

/// How a route terminates TLS.
///
/// Parsed from `IngressSpec.tls`. A route with a mode other than
/// [`TlsMode::Disabled`] must be reached over HTTPS: the plain-HTTP
/// listener redirects it (see the proxy handler), it is never served in
/// the clear. Unknown modes (`auto`, `letsencrypt`) are rejected up front by
/// [`TlsMode::parse`] rather than silently downgraded to plaintext.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TlsMode {
    /// No TLS. The route is served over plain HTTP.
    #[default]
    Disabled,
    /// The ingress certificate is issued from the cluster's Sesame Ingress
    /// CA (air-gapped clusters). Clients must trust the cluster root.
    Cluster,
    /// The operator supplies the certificate and key explicitly, via
    /// `WrapperConfig::tls_cert_path` / `tls_key_path`.
    Explicit,
    /// The cluster's leader gets a publicly trusted certificate for the host
    /// from an ACME CA, Let's Encrypt unless `[ingress] acme_directory` names
    /// another (#1667). Until one is issued, the host is served the cluster
    /// Ingress CA's leaf.
    Acme,
}

impl TlsMode {
    /// Parse a `tls` field into a mode.
    ///
    /// `None`/`"none"`/`"off"` disable TLS. `"cluster"` uses the cluster
    /// Ingress CA. `"explicit"` uses operator-supplied certs. `"acme"` asks
    /// the cluster's ACME CA. Anything else is a config error, so a
    /// TLS-requiring route can never quietly fall back to plaintext.
    pub fn parse(value: Option<&str>) -> Result<Self, TlsModeError> {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("none") | Some("off") | Some("disabled") => {
                Ok(TlsMode::Disabled)
            }
            Some("cluster") => Ok(TlsMode::Cluster),
            Some("explicit") => Ok(TlsMode::Explicit),
            Some("acme") => Ok(TlsMode::Acme),
            Some(other) => Err(TlsModeError::Unsupported(other.to_string())),
        }
    }

    /// Whether this route requires HTTPS (so plain HTTP must redirect).
    pub fn requires_tls(self) -> bool {
        !matches!(self, TlsMode::Disabled)
    }
}

/// The ALPN protocols the ingress advertises, most-preferred first.
///
/// Returned as the wire-format identifiers rustls expects: `h2` for HTTP/2
/// and `http/1.1` for HTTP/1.1. Advertising both lets an HTTP/2 client
/// negotiate `h2` over TLS while an HTTP/1.1 client still connects.
///
/// This lives here (not in `tls.rs`) so the TLS config builder can set
/// `ServerConfig::alpn_protocols = wrapper::types::alpn_protocols()` in a
/// single line without the two modules depending on each other. `hyper`'s
/// auto server then speaks whichever protocol was negotiated.
pub fn alpn_protocols() -> Vec<Vec<u8>> {
    vec![b"h2".to_vec(), b"http/1.1".to_vec()]
}

/// An unsupported or unimplemented TLS mode was requested in the config.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TlsModeError {
    #[error(
        "unsupported ingress tls mode {0:?}: expected \"cluster\", \"explicit\", \"acme\", or \"none\""
    )]
    Unsupported(String),
}

/// Configuration for the Wrapper proxy.
#[derive(Debug, Clone)]
pub struct WrapperConfig {
    /// HTTP listen port (default: 80).
    pub http_port: u16,
    /// HTTPS listen port (default: 443).
    pub https_port: u16,
    /// Maximum requests in flight at once, WebSocket splices included
    /// (default: 10,000). A request past it is answered 503. This counts
    /// requests, not open connections.
    pub max_connections: usize,
    /// Path to a TLS certificate PEM file. If not set, a self-signed
    /// cert is generated on startup.
    pub tls_cert_path: Option<PathBuf>,
    /// Path to a TLS private key PEM file.
    pub tls_key_path: Option<PathBuf>,
    /// Maximum size, in bytes, of a request body the proxy will forward.
    /// A request whose body exceeds this is rejected with 413. Response
    /// bodies stream and are not bounded by this (ING3).
    pub max_request_body_bytes: usize,
    /// How many bytes all request bodies being buffered may hold between
    /// them (default: 256 MiB). A request whose body won't fit in what is
    /// left is answered 503 before its body is read (#2381).
    pub request_body_budget_bytes: usize,
    /// Maximum number of TLS handshakes in progress at once. Slow or
    /// malicious handshakers beyond this are dropped rather than allowed
    /// to pile up tasks (ING2).
    pub max_tls_handshakes: usize,
    /// How long a single TLS handshake may take before the connection is
    /// dropped (ING2).
    pub tls_handshake_timeout: std::time::Duration,
    /// Maximum connections the two ingress listeners hold open between them
    /// (default: 32,768). A connection accepted past it is closed at once
    /// (#2383).
    pub max_open_connections: usize,
    /// How many of the `max_tls_handshakes` slots one client address may
    /// hold at once (default: 16). Past it, that client's next connection is
    /// dropped, so one host can't keep every slot full (#2383).
    pub max_tls_handshakes_per_source: usize,
}

impl Default for WrapperConfig {
    fn default() -> Self {
        Self {
            http_port: 80,
            https_port: 443,
            max_connections: 10_000,
            tls_cert_path: None,
            tls_key_path: None,
            max_request_body_bytes: 10 * 1024 * 1024,
            request_body_budget_bytes: 256 * 1024 * 1024,
            max_tls_handshakes: 512,
            tls_handshake_timeout: std::time::Duration::from_secs(10),
            max_open_connections: 32_768,
            max_tls_handshakes_per_source: 16,
        }
    }
}

/// Rate limiting configuration for a route.
#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    /// Requests per second per client IP.
    pub rps: u32,
    /// Maximum burst size.
    pub burst: u32,
}

/// Summary of a route for the API/CLI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteInfo {
    pub host: String,
    pub path: String,
    pub app_name: String,
    /// Namespace that owns the route; a scoped caller sees only its own.
    #[serde(default)]
    pub namespace: String,
    pub healthy_backends: usize,
    pub total_backends: usize,
    pub websocket: bool,
    /// The largest request body the answering node accepts on this route,
    /// in bytes: the route's `max_request_body` cut to the node's
    /// `[ingress] max_request_body_bytes`. `None` when that node doesn't
    /// serve ingress. Nodes can set different caps, so this is per node.
    #[serde(default)]
    pub body_limit: Option<u64>,
    /// The `max_request_body` the route asks for, in bytes, if it sets one.
    #[serde(default)]
    pub max_request_body: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpn_advertises_h2_then_http1_in_preference_order() {
        let alpn = alpn_protocols();
        // h2 must come first so an HTTP/2-capable client negotiates it, with
        // http/1.1 as the fallback for older clients.
        assert_eq!(alpn, vec![b"h2".to_vec(), b"http/1.1".to_vec()]);
    }

    #[test]
    fn tls_mode_parse_and_requires_tls() {
        assert_eq!(TlsMode::parse(None).unwrap(), TlsMode::Disabled);
        assert!(!TlsMode::parse(Some("none")).unwrap().requires_tls());
        assert!(TlsMode::parse(Some("cluster")).unwrap().requires_tls());
        assert!(TlsMode::parse(Some("explicit")).unwrap().requires_tls());
        assert_eq!(TlsMode::parse(Some("acme")).unwrap(), TlsMode::Acme);
        assert!(TlsMode::parse(Some("ACME")).unwrap().requires_tls());
        // `auto` was the old name for a mode that was never built; it stays
        // an error rather than becoming an alias nobody documents.
        assert!(TlsMode::parse(Some("auto")).is_err());
        assert!(TlsMode::parse(Some("letsencrypt")).is_err());
    }
}
