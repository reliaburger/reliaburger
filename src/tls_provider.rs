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

/// A `ServerConfig` builder on the *ring* provider with rustls' safe
/// default protocol versions (TLS 1.2 and 1.3).
///
/// rustls 0.23.49 deprecated `ServerConfig::builder()`, which read the
/// process-wide default provider. Naming the provider here means a config
/// never depends on which caller installed a default first.
pub fn server_config_builder()
-> Result<rustls::ConfigBuilder<rustls::ServerConfig, rustls::WantsVerifier>, rustls::Error> {
    rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(ring()))
        .with_safe_default_protocol_versions()
}

/// A `ClientConfig` builder on the *ring* provider with rustls' safe
/// default protocol versions; the client half of [`server_config_builder`].
pub fn client_config_builder()
-> Result<rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier>, rustls::Error> {
    rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(ring()))
        .with_safe_default_protocol_versions()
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

    /// The cipher suite names of a provider, to compare two providers.
    fn suite_names(provider: &rustls::crypto::CryptoProvider) -> Vec<String> {
        provider
            .cipher_suites
            .iter()
            .map(|suite| format!("{:?}", suite.suite()))
            .collect()
    }

    #[test]
    fn server_config_builder_uses_ring_whatever_the_process_default() {
        let config = server_config_builder()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(std::sync::Arc::new(
                rustls::server::ResolvesServerCertUsingSni::new(),
            ));
        assert_eq!(suite_names(config.crypto_provider()), suite_names(&ring()));
    }

    #[test]
    fn client_config_builder_uses_ring_whatever_the_process_default() {
        let config = client_config_builder()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        assert_eq!(suite_names(config.crypto_provider()), suite_names(&ring()));
    }
}
