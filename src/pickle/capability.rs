//! Live Pickle registry reachability and redundancy evidence.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};

use serde::{Deserialize, Serialize};

use super::types::ManifestCatalog;

/// Resolved registry listener and whether cluster peers can address it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistryBindPlan {
    /// Socket Bun must bind.
    pub listen_addr: SocketAddr,
    /// The listener covers the cluster-advertised address.
    pub peer_reachable: bool,
}

/// Invalid or incomplete registry listener configuration.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryBindError {
    /// The bind must be a numeric IP so its relationship with the advertised
    /// cluster address is unambiguous.
    #[error("invalid registry bind address {value:?}: expected a numeric IP address")]
    InvalidAddress { value: String },
    /// Peers cannot address an unspecified gossip address.
    #[error("cluster advertise address cannot be unspecified")]
    UnspecifiedAdvertiseAddress,
    /// Peers use the advertised IP, but the configured listener excludes it.
    #[error(
        "registry bind {configured} does not cover cluster advertise address {advertised}; bind that address or an unspecified address"
    )]
    AdvertisedAddressNotBound {
        configured: IpAddr,
        advertised: IpAddr,
    },
}

/// Resolve the registry listener for standalone or clustered Bun.
///
/// A loopback default remains loopback in standalone mode. In cluster mode it
/// follows the advertised gossip address, unless the cluster itself is an
/// intentional single-host loopback cluster. Explicit wildcard binds cover
/// the advertised address; an explicit different interface fails closed.
pub fn plan_registry_bind(
    configured: &str,
    port: u16,
    cluster_advertise: Option<IpAddr>,
) -> Result<RegistryBindPlan, RegistryBindError> {
    let configured =
        configured
            .parse::<IpAddr>()
            .map_err(|_| RegistryBindError::InvalidAddress {
                value: configured.to_string(),
            })?;

    let Some(advertised) = cluster_advertise else {
        return Ok(RegistryBindPlan {
            listen_addr: SocketAddr::new(configured, port),
            peer_reachable: false,
        });
    };
    if advertised.is_unspecified() {
        return Err(RegistryBindError::UnspecifiedAdvertiseAddress);
    }

    let same_family = matches!(
        (configured, advertised),
        (IpAddr::V4(_), IpAddr::V4(_)) | (IpAddr::V6(_), IpAddr::V6(_))
    );
    let listen_ip = if configured == advertised {
        // Exactly the address peers use. On one host this lets several
        // nodes advertise 127.0.0.1, .2 and .3 and share a registry port.
        configured
    } else if configured.is_loopback() {
        // A loopback *default* on a routable cluster must bind the unspecified
        // address of the advertise family, not the advertised IP itself. The
        // wildcard covers both the routable address peers use AND loopback —
        // and the build pipeline pushes to `localhost:{port}`, so binding only
        // the advertised IP left nothing on loopback and every in-cluster
        // `buildah push` (and the node's own registry reads) got connection
        // refused. `peer_reachable` still holds (the wildcard covers the
        // advertised address) and `require_read_auth` still holds because the
        // wildcard is not loopback.
        match advertised {
            IpAddr::V4(_) => IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            IpAddr::V6(_) => IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
        }
    } else if (configured.is_unspecified() && same_family) || configured == advertised {
        configured
    } else {
        return Err(RegistryBindError::AdvertisedAddressNotBound {
            configured,
            advertised,
        });
    };

    Ok(RegistryBindPlan {
        listen_addr: SocketAddr::new(listen_ip, port),
        peer_reachable: true,
    })
}

/// Bun's API listener when it doesn't cover the address the cluster calls
/// that API at (#3032).
///
/// The gossip directory advertises a node's API at its advertise address
/// and the port Bun bound. Every caller uses that address, this node's own
/// Pickle replication included: on a one-node cluster the leader it asks
/// is itself. A listener on another address leaves all of them refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiListenMismatch {
    /// The socket Bun's API is bound to (`--listen`).
    pub listen: SocketAddr,
    /// The address the cluster calls this node's API at.
    pub advertised: SocketAddr,
}

impl ApiListenMismatch {
    /// Compare the bound API listener with the advertised IP. `None` when
    /// the listener accepts connections to the advertised address.
    pub fn check(listen: SocketAddr, advertised: IpAddr) -> Option<Self> {
        // Bun opens IPv6 sockets dual-stack (the Linux and macOS default),
        // so the IPv6 wildcard accepts IPv4 connections too.
        let covered = match listen.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => advertised.is_ipv4(),
            IpAddr::V6(ip) if ip.is_unspecified() => true,
            ip => ip == advertised,
        };
        if covered {
            return None;
        }
        Some(Self {
            listen,
            advertised: SocketAddr::new(advertised, listen.port()),
        })
    }

    /// The wildcard listener of the advertised address's family, which
    /// covers it and loopback both.
    pub fn suggested_listen(&self) -> SocketAddr {
        let wildcard = match self.advertised {
            SocketAddr::V4(_) => IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            SocketAddr::V6(_) => IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
        };
        SocketAddr::new(wildcard, self.advertised.port())
    }
}

impl std::fmt::Display for ApiListenMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the API listens on {}, which doesn't cover the advertise address {}; \
             other nodes, and this node's own image pulls (Pickle replication \
             asks the leader there), will fail until Bun runs with --listen {} \
             (a first node stays on loopback until its first API token exists)",
            self.listen,
            self.advertised,
            self.suggested_listen()
        )
    }
}

/// At most this many Lost image names travel in one capability report; the
/// count is always exact.
pub const MAX_REPORTED_LOST_IMAGES: usize = 50;

/// Operator-visible Pickle reachability and redundancy evidence.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryCapabilityEvidence {
    /// Whether the listener was bound and entered its run loop.
    pub ready: bool,
    /// Actual listener selected after cluster-aware derivation.
    pub listen_addr: Option<SocketAddr>,
    /// Whether the listener covers the address other nodes use.
    pub peer_reachable: bool,
    /// Whether the registry listener uses cluster TLS.
    pub tls: bool,
    /// Whether cluster P2P pulls have at least one worker slot.
    pub p2p_enabled: bool,
    /// Desired number of holders per image layer.
    pub redundancy_target: u32,
    /// Live nodes (Alive or Suspect in gossip, plus this one).
    pub known_nodes: usize,
    /// Whether the current membership can satisfy the configured target.
    pub redundancy_possible: bool,
    /// Catalogue blobs with fewer live holders than the configured target.
    pub under_replicated_layers: usize,
    /// Images some blob of which no live node holds (design §7.3), as
    /// `repository:tag` (or `repository@digest` when untagged). At most
    /// [`MAX_REPORTED_LOST_IMAGES`] names.
    #[serde(default)]
    pub lost_images: Vec<String>,
    /// How many images are Lost, including any beyond the reported names.
    #[serde(default)]
    pub lost_image_count: usize,
    /// Whether this node can't forward or replicate registry state because
    /// the cluster runs plaintext transports: the leader's registry
    /// endpoints accept only mTLS node certificates (#792).
    #[serde(default)]
    pub needs_mtls: bool,
    /// Bun's API listener, when it doesn't cover the address the cluster
    /// calls it at (#3032).
    #[serde(default)]
    pub api_listen_mismatch: Option<ApiListenMismatch>,
}

/// Assemble a current capability snapshot from listener, membership and
/// catalogue state.
///
/// `live_nodes` is every node gossip reports Alive or Suspect, plus this
/// one. Holders outside it don't count (#697): a dead node recorded as a
/// holder can't serve its copy.
pub fn registry_capability_evidence(
    bind: RegistryBindPlan,
    ready: bool,
    tls: bool,
    p2p_enabled: bool,
    redundancy_target: u32,
    live_nodes: &BTreeSet<u64>,
    catalog: &ManifestCatalog,
) -> RegistryCapabilityEvidence {
    let redundancy_target = redundancy_target.max(1);
    let under_replicated_layers = catalog
        .layer_locations
        .iter()
        .filter(|(_, holders)| {
            holders.intersection(live_nodes).count() < redundancy_target as usize
        })
        .count();
    let mut lost_images = catalog.lost_images(live_nodes);
    let lost_image_count = lost_images.len();
    lost_images.truncate(MAX_REPORTED_LOST_IMAGES);
    let known_nodes = live_nodes.len().max(1);
    RegistryCapabilityEvidence {
        ready,
        listen_addr: Some(bind.listen_addr),
        peer_reachable: bind.peer_reachable,
        tls,
        p2p_enabled,
        redundancy_target,
        known_nodes,
        redundancy_possible: known_nodes >= redundancy_target as usize,
        under_replicated_layers,
        lost_images,
        lost_image_count,
        needs_mtls: false,
        api_listen_mismatch: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn standalone_loopback_default_stays_loopback() {
        let plan = plan_registry_bind("127.0.0.1", 5050, None).unwrap();
        assert_eq!(plan.listen_addr, "127.0.0.1:5050".parse().unwrap());
        assert!(!plan.peer_reachable);
    }

    /// B1: a loopback default on a routable cluster must bind the wildcard of
    /// the advertise family — not the advertised IP — so `localhost:{port}`
    /// (the build pipeline's push target and the node's own reads) keeps a
    /// listener while peers still reach the routable address.
    #[test]
    fn loopback_default_on_a_routable_cluster_binds_the_unspecified_address() {
        let advertised = IpAddr::V4(Ipv4Addr::new(10, 0, 1, 5));
        let plan = plan_registry_bind("127.0.0.1", 5050, Some(advertised)).unwrap();
        assert_eq!(plan.listen_addr.ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(plan.listen_addr.port(), 5050);
        // Peers can still reach the listener through the advertised address.
        assert!(plan.peer_reachable);
        // The wildcard is not loopback, so routable-read auth stays on.
        assert!(!plan.listen_addr.ip().is_loopback());
    }

    #[test]
    fn loopback_default_on_an_ipv6_cluster_binds_the_v6_unspecified_address() {
        let advertised = IpAddr::V6("2001:db8::5".parse().unwrap());
        let plan = plan_registry_bind("::1", 5050, Some(advertised)).unwrap();
        assert_eq!(plan.listen_addr.ip(), IpAddr::V6(Ipv6Addr::UNSPECIFIED));
        assert!(plan.peer_reachable);
    }

    /// Several nodes on one host advertise their own loopback addresses and
    /// share the cluster-wide registry port, so each binds only its own.
    #[test]
    fn a_bind_equal_to_the_advertised_loopback_address_binds_exactly_it() {
        let advertised = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
        let plan = plan_registry_bind("127.0.0.2", 5050, Some(advertised)).unwrap();
        assert_eq!(plan.listen_addr, "127.0.0.2:5050".parse().unwrap());
        assert!(plan.peer_reachable);
    }

    #[test]
    fn an_explicit_wildcard_bind_is_preserved() {
        let advertised = IpAddr::V4(Ipv4Addr::new(10, 0, 1, 5));
        let plan = plan_registry_bind("0.0.0.0", 5050, Some(advertised)).unwrap();
        assert_eq!(plan.listen_addr.ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert!(plan.peer_reachable);
    }

    fn catalog_with(holders: &[(&str, &str, &[u64])]) -> ManifestCatalog {
        use super::super::types::{Digest, ImageManifest, LayerDescriptor, ManifestCommit};
        let mut catalog = ManifestCatalog::default();
        for (repository, tag, nodes) in holders {
            let digest = |part: &str| {
                super::super::store::compute_sha256(format!("{repository}-{part}").as_bytes())
            };
            let layer = |digest: Digest| LayerDescriptor {
                digest,
                size: 1,
                media_type: "application/vnd.oci.image.layer.v1.tar".into(),
                platform: None,
            };
            catalog.apply_manifest_commit(&ManifestCommit {
                observed_gc_generation: 0,
                manifest: ImageManifest {
                    digest: digest("manifest"),
                    config: layer(digest("config")),
                    layers: vec![layer(digest("layer"))],
                    repository: repository.to_string(),
                    tags: Default::default(),
                    total_size: 2,
                    pushed_at: std::time::SystemTime::UNIX_EPOCH,
                    pushed_by: 1,
                    signature: None,
                },
                tag: tag.to_string(),
                holder_nodes: nodes.iter().copied().collect(),
            });
        }
        catalog
    }

    fn cluster_bind() -> RegistryBindPlan {
        plan_registry_bind(
            "0.0.0.0",
            5050,
            Some(IpAddr::V4(Ipv4Addr::new(10, 0, 1, 5))),
        )
        .unwrap()
    }

    /// #697: a dead node still recorded as a holder must not make an image
    /// look fully replicated.
    #[test]
    fn under_replicated_count_uses_effective_holders() {
        // Every blob of `web` is recorded on nodes 1 and 2; node 2 died.
        let catalog = catalog_with(&[("web", "v1", &[1, 2])]);
        let live = BTreeSet::from([1, 3]);

        let evidence =
            registry_capability_evidence(cluster_bind(), true, true, true, 2, &live, &catalog);

        assert_eq!(evidence.known_nodes, 2);
        assert_eq!(evidence.under_replicated_layers, 3);
        assert!(evidence.lost_images.is_empty());
    }

    /// #697 (D17): an image whose only holders are gone is Lost, named by
    /// repository and tag.
    #[test]
    fn image_with_no_live_holder_is_reported_lost() {
        let catalog = catalog_with(&[("web", "v1", &[2]), ("api", "v3", &[1])]);
        let live = BTreeSet::from([1, 3]);

        let evidence =
            registry_capability_evidence(cluster_bind(), true, true, true, 1, &live, &catalog);

        assert_eq!(evidence.lost_images, vec!["web:v1".to_string()]);
        assert_eq!(evidence.lost_image_count, 1);
    }

    #[test]
    fn an_explicit_foreign_interface_fails_closed() {
        let advertised = IpAddr::V4(Ipv4Addr::new(10, 0, 1, 5));
        let err = plan_registry_bind("192.168.0.9", 5050, Some(advertised)).unwrap_err();
        assert!(matches!(
            err,
            RegistryBindError::AdvertisedAddressNotBound { .. }
        ));
    }

    // #3032: the API listener against the address the cluster calls it at.

    fn api_mismatch(listen: &str, advertised: &str) -> Option<ApiListenMismatch> {
        ApiListenMismatch::check(listen.parse().unwrap(), advertised.parse().unwrap())
    }

    #[test]
    fn a_loopback_api_listener_misses_a_routable_advertise_address() {
        let mismatch = api_mismatch("127.0.0.1:9117", "192.168.5.15").unwrap();
        assert_eq!(mismatch.listen, "127.0.0.1:9117".parse().unwrap());
        assert_eq!(mismatch.advertised, "192.168.5.15:9117".parse().unwrap());
    }

    #[test]
    fn a_loopback_api_listener_covers_the_same_loopback_advertise_address() {
        assert_eq!(api_mismatch("127.0.0.1:9117", "127.0.0.1"), None);
    }

    /// Nodes sharing one host each advertise their own loopback address; a
    /// socket bound to 127.0.0.1 doesn't accept connections to 127.0.0.2.
    #[test]
    fn a_loopback_api_listener_misses_another_loopback_address() {
        assert!(api_mismatch("127.0.0.1:9117", "127.0.0.2").is_some());
    }

    #[test]
    fn the_ipv4_wildcard_covers_any_ipv4_advertise_address() {
        assert_eq!(api_mismatch("0.0.0.0:9117", "192.168.5.15"), None);
        assert_eq!(api_mismatch("0.0.0.0:9117", "127.0.0.1"), None);
    }

    #[test]
    fn the_ipv4_wildcard_misses_an_ipv6_advertise_address() {
        assert!(api_mismatch("0.0.0.0:9117", "2001:db8::5").is_some());
    }

    #[test]
    fn a_specific_ip_covers_only_itself() {
        assert_eq!(api_mismatch("192.168.5.15:9117", "192.168.5.15"), None);
        let mismatch = api_mismatch("192.168.5.16:9117", "192.168.5.15").unwrap();
        assert_eq!(mismatch.advertised, "192.168.5.15:9117".parse().unwrap());
    }

    #[test]
    fn an_ipv6_listener_is_compared_with_an_ipv6_advertise_address() {
        assert_eq!(api_mismatch("[2001:db8::5]:9117", "2001:db8::5"), None);
        assert!(api_mismatch("[::1]:9117", "2001:db8::5").is_some());
        assert!(api_mismatch("[2001:db8::6]:9117", "2001:db8::5").is_some());
    }

    /// Bun opens its IPv6 sockets dual-stack, the Linux and macOS default,
    /// so `[::]` accepts IPv4 connections too.
    #[test]
    fn the_ipv6_wildcard_covers_both_families() {
        assert_eq!(api_mismatch("[::]:9117", "2001:db8::5"), None);
        assert_eq!(api_mismatch("[::]:9117", "192.168.5.15"), None);
    }

    #[test]
    fn the_mismatch_message_names_both_addresses_what_fails_and_the_fix() {
        let message = api_mismatch("127.0.0.1:9117", "192.168.5.15")
            .unwrap()
            .to_string();
        assert!(message.contains("127.0.0.1:9117"), "{message}");
        assert!(message.contains("192.168.5.15:9117"), "{message}");
        assert!(message.contains("image pulls"), "{message}");
        assert!(message.contains("--listen 0.0.0.0:9117"), "{message}");
    }

    #[test]
    fn the_mismatch_message_suggests_the_ipv6_wildcard_for_an_ipv6_cluster() {
        let message = api_mismatch("[::1]:9117", "2001:db8::5")
            .unwrap()
            .to_string();
        assert!(message.contains("--listen [::]:9117"), "{message}");
    }
}
