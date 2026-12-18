//! Certificates from an ACME CA for `tls = "acme"` ingress routes (#1667).
//!
//! The cluster's leader is its one ACME client. It holds one account per
//! cluster, places an order per host, and writes each HTTP-01 challenge into
//! council state, so whichever node the host's DNS points at can answer
//! it on port 80. The issued certificate and its sealed key go into council
//! state too, and every node serves them. See the ingress design doc, §5.3.
//!
//! - [`state`]: what council state holds, and the one change type that
//!   writes it.
//! - [`client`]: the HTTP transport instant-acme uses, and the account.
//! - [`order`]: one order for one host, from new order to certificate.
//! - [`schedule`]: when the leader orders for a host.
//! - [`status`]: what `GET /v1/acme` and `relish acme` report.
//! - [`serving`]: the stored certificates, unsealed and ready for the TLS
//!   listener on every node.

pub mod client;
#[cfg(test)]
pub(crate) mod fake_ca;
pub mod order;
pub mod schedule;
pub mod serving;
pub mod state;
pub mod status;

pub use serving::{AcmeCertificates, IngressAcme};
pub use state::{AcmeChange, AcmeSettings, AcmeState};
