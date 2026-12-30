//! Sesame — Security, PKI & Identity.
//!
//! Provides the cryptographic foundation for Reliaburger: CA hierarchy,
//! certificate signing, key wrapping, secret encryption, and API tokens.

pub mod age_classic;
pub mod auth;
pub mod bootstrap;
pub mod ca;
pub mod ca_rotation;
pub mod cert;
pub mod connection;
pub mod credentials;
pub mod crypto;
pub mod egress;
pub mod firewall;
pub mod identity;
pub mod identity_store;
pub mod init;
pub mod join;
pub mod mtls;
pub mod oidc;
pub mod raft_encryption;
pub mod recovery_identity;
pub mod renewal;
pub mod renewal_worker;
pub mod root_backup;
pub mod secret;
pub mod secret_provider;
pub mod security_view;
pub mod session;
pub mod token;
pub mod trust;
pub mod types;
