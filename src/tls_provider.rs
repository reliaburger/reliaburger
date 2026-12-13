//! The rustls crypto provider every TLS endpoint in Reliaburger uses.
//!
//! We build rustls with *ring*, not its default aws-lc, so the binary needs
//! no C toolchain beyond what ring itself brings. rustls 0.23.48 deprecated
//! `rustls::crypto::ring::default_provider` because ring has no post-quantum
//! key exchange; it still works and is still supported. Moving to aws-lc for
//! X25519MLKEM768 is its own decision, so this is the one place the
//! deprecation is allowed, and the one line to change when we make it.

/// The *ring* crypto provider with rustls' default cipher suites and key
/// exchange groups.
// The deprecation is ring's lack of post-quantum key exchange; see the
// module documentation for why we keep it for now.
#[allow(deprecated)]
pub fn ring() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_provider_builds_a_client_config() {
        let provider = ring();
        assert!(!provider.cipher_suites.is_empty());
        assert!(!provider.kx_groups.is_empty());
        rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("ring supports the default protocol versions");
    }
}
