/// Concurrent-safe ephemeral port allocator.
///
/// Allocates ports from a configurable range using random selection.
/// Thread-safe via `tokio::sync::Mutex` so it can be shared across
/// async tasks without blocking the runtime.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rand::RngExt;
use tokio::sync::Mutex;

/// Concurrent-safe ephemeral port allocator.
///
/// Allocates ports from a configurable range (default 10000 up to, not
/// including, 32767). Uses random selection to avoid predictable port
/// assignment, and skips any port something on the host already listens on.
#[derive(Debug, Clone)]
pub struct PortAllocator {
    range_start: u16,
    range_end: u16,
    allocated: Arc<Mutex<Holds>>,
    /// Skip ports a host process already listens on. Always on outside
    /// test fixtures.
    probe_host: bool,
    /// Ports the node itself serves on, never handed out even before
    /// they're listening.
    excluded: Arc<HashSet<u16>>,
}

/// The ports in use on this node, and who holds them.
#[derive(Debug, Default)]
struct Holds {
    /// Allocated or reserved for one instance alone.
    exclusive: HashSet<u16>,
    /// Ports host apps listen on, each with the app listening there and
    /// how many of its instances on this node claim it (#2601).
    shared: HashMap<u16, SharedPort>,
}

/// A port one host app's instances share.
#[derive(Debug)]
struct SharedPort {
    owner: crate::meat::AppId,
    claims: usize,
}

impl Holds {
    fn contains(&self, port: u16) -> bool {
        self.exclusive.contains(&port) || self.shared.contains_key(&port)
    }
}

/// Errors from port allocation operations.
#[derive(Debug, thiserror::Error)]
pub enum PortError {
    #[error("no ports available in range {start}-{end}")]
    Exhausted { start: u16, end: u16 },

    #[error("port {port} is not currently allocated")]
    NotAllocated { port: u16 },

    #[error("port {port} is already reserved")]
    AlreadyReserved { port: u16 },

    #[error("port {port} is already published for a container on this node")]
    ContainerPort { port: u16 },

    #[error("host app {owner} already listens on port {port} on this node")]
    HostAppPort {
        port: u16,
        owner: crate::meat::AppId,
    },

    #[error("port {port} is one Bun serves on itself (API, ingress, DNS, registry or cluster)")]
    NodePort { port: u16 },
}

impl PortAllocator {
    /// Create a new allocator with the given port range (inclusive start, exclusive end).
    pub fn new(range_start: u16, range_end: u16) -> Self {
        Self {
            range_start,
            range_end,
            allocated: Arc::new(Mutex::new(Holds::default())),
            probe_host: true,
            excluded: Arc::new(HashSet::new()),
        }
    }

    /// Never hand out these ports: the node's own service ports (API,
    /// cluster, registry, ingress, DNS). The host probe skips them once
    /// they listen, but a listener that binds after the first workload
    /// starts would otherwise race its own port.
    pub fn excluding(mut self, ports: impl IntoIterator<Item = u16>) -> Self {
        self.excluded = Arc::new(ports.into_iter().collect());
        self
    }

    /// Trust the bookkeeping alone, without probing the host. For test
    /// fixtures whose stand-in workload is already listening on the one port
    /// it expects Bun to allocate; a real node never wants this.
    pub fn without_host_probe(mut self) -> Self {
        self.probe_host = false;
        self
    }

    /// Create from a node config PortRange.
    pub fn from_config(range: &crate::config::node::PortRange) -> Self {
        Self::new(range.start, range.end)
    }

    /// The `(start, end)` port range this allocator draws from. The perimeter
    /// firewall uses it so the ports it drops for outsiders exactly match the
    /// host ports Bun actually allocates, rather than a hardcoded guess.
    pub fn range(&self) -> (u16, u16) {
        (self.range_start, self.range_end)
    }

    /// Allocate a random available port from the range.
    pub async fn allocate(&self) -> Result<u16, PortError> {
        let mut allocated = self.allocated.lock().await;
        // Count only ports inside the allocatable range toward exhaustion (O18):
        // `reserve()` accepts out-of-range ports (adopted workloads), and
        // counting those against the cap made `allocate` report the pool
        // exhausted while in-range ports were still free.
        let range = self.range_start..self.range_end;
        // `exclusive` and `shared` never hold the same port.
        let in_range = allocated
            .exclusive
            .iter()
            .chain(allocated.shared.keys())
            .chain(
                self.excluded
                    .iter()
                    .filter(|port| !allocated.contains(**port)),
            )
            .filter(|port| range.contains(port))
            .count();
        if in_range >= self.total_ports() {
            return Err(PortError::Exhausted {
                start: self.range_start,
                end: self.range_end,
            });
        }

        let mut rng = rand::rng();
        // Visit every candidate once from a random starting point. Repeated
        // random guesses can miss the last free port and falsely exhaust.
        let first = rng.random_range(0..self.total_ports());
        for offset in 0..self.total_ports() {
            let port = self.range_start + ((first + offset) % self.total_ports()) as u16;
            if !allocated.contains(port)
                && !self.excluded.contains(&port)
                && (!self.probe_host || host_port_is_free(port))
            {
                allocated.exclusive.insert(port);
                return Ok(port);
            }
        }
        Err(PortError::Exhausted {
            start: self.range_start,
            end: self.range_end,
        })
    }

    /// Reserve a specific port (workload adoption after restart/upgrade:
    /// the port is already in use by the surviving instance). Reserving a
    /// port outside the range is allowed — the range only constrains fresh
    /// allocations. Reserving an already-reserved port is an error.
    pub async fn reserve(&self, port: u16) -> Result<(), PortError> {
        let mut allocated = self.allocated.lock().await;
        if allocated.contains(port) {
            return Err(PortError::AlreadyReserved { port });
        }
        allocated.exclusive.insert(port);
        Ok(())
    }

    /// Claim the port host app `owner` listens on (#2601). Its instances
    /// may all claim it, and it stays out of [`allocate`](Self::allocate)'s
    /// hands until each has released it. Refused when Bun serves on the
    /// port itself, when a container's port is published there (its DNAT
    /// would shadow the host app), or when another host app listens there
    /// (the two would answer each other's traffic and health checks).
    pub async fn share(&self, port: u16, owner: &crate::meat::AppId) -> Result<(), PortError> {
        if self.excluded.contains(&port) {
            return Err(PortError::NodePort { port });
        }
        let mut allocated = self.allocated.lock().await;
        if allocated.exclusive.contains(&port) {
            return Err(PortError::ContainerPort { port });
        }
        match allocated.shared.get_mut(&port) {
            Some(shared) if shared.owner != *owner => Err(PortError::HostAppPort {
                port,
                owner: shared.owner.clone(),
            }),
            Some(shared) => {
                shared.claims += 1;
                Ok(())
            }
            None => {
                allocated.shared.insert(
                    port,
                    SharedPort {
                        owner: owner.clone(),
                        claims: 1,
                    },
                );
                Ok(())
            }
        }
    }

    /// Release a previously allocated, reserved or shared port. A shared
    /// port goes back to the pool once its last claim is released.
    pub async fn release(&self, port: u16) -> Result<(), PortError> {
        let mut allocated = self.allocated.lock().await;
        if let Some(shared) = allocated.shared.get_mut(&port) {
            shared.claims -= 1;
            if shared.claims == 0 {
                allocated.shared.remove(&port);
            }
            return Ok(());
        }
        if allocated.exclusive.remove(&port) {
            Ok(())
        } else {
            Err(PortError::NotAllocated { port })
        }
    }

    /// Check if a port is currently allocated, reserved or shared.
    pub async fn is_allocated(&self, port: u16) -> bool {
        let allocated = self.allocated.lock().await;
        allocated.contains(port)
    }

    /// Every port currently allocated, reserved or shared, in order. The
    /// perimeter firewall closes those inside the range to non-members
    /// (#2537).
    pub async fn ports(&self) -> std::collections::BTreeSet<u16> {
        let allocated = self.allocated.lock().await;
        allocated
            .exclusive
            .iter()
            .chain(allocated.shared.keys())
            .copied()
            .collect()
    }

    /// Number of ports currently held, a shared one counted once.
    pub async fn allocated_count(&self) -> usize {
        let allocated = self.allocated.lock().await;
        allocated.exclusive.len() + allocated.shared.len()
    }

    /// Total number of ports in the range. `0` for an empty/inverted range
    /// (config validation rejects `start >= end`, but saturate defensively so
    /// a stray direct constructor can't underflow).
    pub fn total_ports(&self) -> usize {
        self.range_end.saturating_sub(self.range_start) as usize
    }
}

/// Whether nothing on the host listens on TCP `port`.
///
/// The bookkeeping above only knows Bun's own allocations. A published port
/// is DNAT'd, so one a host daemon already listens on would shadow that
/// daemon for external clients. A test bind on the wildcard address fails
/// when anything listens on the port on any IPv4 address. The bind is one
/// non-blocking syscall, so it's fine on the runtime.
fn host_port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Linux hands out ephemeral source ports from 32768 by default
    /// (`net.ipv4.ip_local_port_range`), so a published port at or above it
    /// can collide with an outgoing connection (#700).
    #[test]
    fn default_range_stays_below_the_ephemeral_range() {
        let allocator = PortAllocator::from_config(&crate::config::node::PortRange::default());
        let (start, end) = allocator.range();
        assert_eq!(start, 10000);
        assert!(end <= 32768, "default range reaches {end}");
    }

    /// The only test that probes the host. It leases the port it probes, so
    /// it depends on no fixed port number, and nobody can take the port
    /// between the drop and the allocation (#3030). Every other test here checks
    /// bookkeeping only and builds its allocator `without_host_probe()`:
    /// another listener on the runner, even a sibling test in the same
    /// nextest run, would otherwise make the allocator skip a port (#1711).
    #[tokio::test]
    async fn allocator_skips_a_port_bound_on_the_host() {
        // A host daemon listening on a port must never be shadowed by a
        // DNAT'd published port (#700).
        let taken = crate::testkit::ports::reserve_port_block(1).unwrap();
        let host = std::net::TcpListener::bind(("0.0.0.0", taken)).unwrap();
        let allocator = PortAllocator::new(taken, taken + 1);
        assert!(matches!(
            allocator.allocate().await,
            Err(PortError::Exhausted { .. })
        ));
        assert!(!allocator.is_allocated(taken).await);
        drop(host);
        assert_eq!(allocator.allocate().await.unwrap(), taken);
    }

    #[tokio::test]
    async fn last_free_port_is_found_even_in_a_nearly_full_pool() {
        let allocator = PortAllocator::new(1000, 65000).without_host_probe();
        for port in 1000..64999 {
            allocator.reserve(port).await.unwrap();
        }
        for _ in 0..16 {
            assert_eq!(allocator.allocate().await.unwrap(), 64999);
            allocator.release(64999).await.unwrap();
        }
    }

    #[tokio::test]
    async fn allocate_returns_port_in_range() {
        let alloc = PortAllocator::new(10000, 10010).without_host_probe();
        let port = alloc.allocate().await.unwrap();
        assert!((10000..10010).contains(&port));
    }

    #[test]
    fn range_reports_the_allocatable_bounds() {
        // The perimeter firewall reads this to drop exactly the host ports the
        // allocator hands out, so it must echo the configured range.
        assert_eq!(PortAllocator::new(10000, 60000).range(), (10000, 60000));
        assert_eq!(PortAllocator::new(40000, 41000).range(), (40000, 41000));
    }

    #[tokio::test]
    async fn allocate_no_duplicates() {
        let alloc = PortAllocator::new(10000, 10100).without_host_probe();
        let mut ports = HashSet::new();
        for _ in 0..50 {
            let port = alloc.allocate().await.unwrap();
            assert!(ports.insert(port), "duplicate port {port}");
        }
    }

    #[tokio::test]
    async fn release_makes_port_available() {
        let alloc = PortAllocator::new(10000, 10001).without_host_probe();
        let port = alloc.allocate().await.unwrap();
        assert_eq!(port, 10000);

        assert!(alloc.allocate().await.is_err());

        alloc.release(port).await.unwrap();
        let port2 = alloc.allocate().await.unwrap();
        assert_eq!(port2, 10000);
    }

    #[tokio::test]
    async fn allocate_exhausts_range() {
        let alloc = PortAllocator::new(10000, 10003).without_host_probe();
        alloc.allocate().await.unwrap();
        alloc.allocate().await.unwrap();
        alloc.allocate().await.unwrap();
        let err = alloc.allocate().await.unwrap_err();
        assert!(matches!(
            err,
            PortError::Exhausted {
                start: 10000,
                end: 10003
            }
        ));
    }

    #[tokio::test]
    async fn release_unallocated_port_rejected() {
        let alloc = PortAllocator::new(10000, 10010).without_host_probe();
        let err = alloc.release(10005).await.unwrap_err();
        assert!(matches!(err, PortError::NotAllocated { port: 10005 }));
    }

    #[tokio::test]
    async fn is_allocated_tracks_state() {
        let alloc = PortAllocator::new(10000, 10010).without_host_probe();
        let port = alloc.allocate().await.unwrap();
        assert!(alloc.is_allocated(port).await);

        alloc.release(port).await.unwrap();
        assert!(!alloc.is_allocated(port).await);
    }

    #[tokio::test]
    async fn ports_lists_allocations_and_reservations_until_released() {
        let alloc = PortAllocator::new(10000, 10010).without_host_probe();
        let allocated = alloc.allocate().await.unwrap();
        alloc.reserve(40000).await.unwrap();
        assert_eq!(alloc.ports().await, [allocated, 40000].into());
        alloc.release(allocated).await.unwrap();
        assert_eq!(alloc.ports().await, [40000].into());
    }

    #[tokio::test]
    async fn allocated_count_tracks_correctly() {
        let alloc = PortAllocator::new(10000, 10010).without_host_probe();
        assert_eq!(alloc.allocated_count().await, 0);

        let p1 = alloc.allocate().await.unwrap();
        assert_eq!(alloc.allocated_count().await, 1);

        alloc.allocate().await.unwrap();
        assert_eq!(alloc.allocated_count().await, 2);

        alloc.release(p1).await.unwrap();
        assert_eq!(alloc.allocated_count().await, 1);
    }

    fn app(name: &str) -> crate::meat::AppId {
        crate::meat::AppId::new(name, "default")
    }

    /// #2601: a host app's instances share the port it listens on. It stays
    /// out of the allocator's hands until the last claim is released.
    #[tokio::test]
    async fn a_shared_port_is_held_until_its_last_claim_is_released() {
        let alloc = PortAllocator::new(10000, 10001).without_host_probe();
        alloc.share(10000, &app("web")).await.unwrap();
        alloc.share(10000, &app("web")).await.unwrap();
        assert_eq!(alloc.allocated_count().await, 1);
        assert!(alloc.allocate().await.is_err(), "the only port is shared");

        alloc.release(10000).await.unwrap();
        assert!(alloc.is_allocated(10000).await);
        alloc.release(10000).await.unwrap();
        assert!(!alloc.is_allocated(10000).await);
        assert_eq!(alloc.allocate().await.unwrap(), 10000);
    }

    /// Two different host apps on one port would answer each other's
    /// traffic and health checks, so the second is refused, by name.
    #[tokio::test]
    async fn a_port_another_host_app_listens_on_is_refused() {
        let alloc = PortAllocator::new(10000, 10010).without_host_probe();
        alloc.share(8080, &app("web")).await.unwrap();
        let refused = alloc.share(8080, &app("api")).await.unwrap_err();
        assert!(
            matches!(&refused, PortError::HostAppPort { port: 8080, owner } if *owner == app("web")),
            "{refused:?}"
        );
        assert!(refused.to_string().contains("default/web"), "{refused}");
        // The refusal took no claim: one release frees the port.
        alloc.release(8080).await.unwrap();
        assert!(!alloc.is_allocated(8080).await);
    }

    /// Bun's own listeners (API, ingress, DNS, registry, cluster) are never
    /// a host app's: its service would take over their destinations.
    #[tokio::test]
    async fn a_port_bun_serves_on_is_never_shared() {
        let alloc = PortAllocator::new(10000, 10010)
            .without_host_probe()
            .excluding([80, 9117]);
        let refused = alloc.share(80, &app("web")).await.unwrap_err();
        assert!(
            matches!(refused, PortError::NodePort { port: 80 }),
            "{refused:?}"
        );
        assert!(!alloc.is_allocated(80).await);
    }

    /// A port published for a container can't be shared, nor a shared one
    /// reserved: the container's DNAT would shadow the host app.
    #[tokio::test]
    async fn container_and_host_app_ports_exclude_each_other() {
        let alloc = PortAllocator::new(10000, 10010).without_host_probe();
        let port = alloc.allocate().await.unwrap();
        let refused = alloc.share(port, &app("web")).await.unwrap_err();
        assert!(
            matches!(refused, PortError::ContainerPort { .. }),
            "{refused:?}"
        );
        assert!(refused.to_string().contains("container"), "{refused}");
        alloc.share(20000, &app("web")).await.unwrap();
        assert!(matches!(
            alloc.reserve(20000).await,
            Err(PortError::AlreadyReserved { port: 20000 })
        ));
    }

    #[tokio::test]
    async fn single_port_range() {
        let alloc = PortAllocator::new(10000, 10001).without_host_probe();
        let port = alloc.allocate().await.unwrap();
        assert_eq!(port, 10000);
        assert!(alloc.allocate().await.is_err());
    }

    #[tokio::test]
    async fn total_ports_returns_range_size() {
        let alloc = PortAllocator::new(10000, 10050).without_host_probe();
        assert_eq!(alloc.total_ports(), 50);
    }

    /// O18: reserving a port outside the range (adopted workload) must not
    /// count against the range's exhaustion cap.
    #[tokio::test]
    async fn out_of_range_reserve_does_not_exhaust_the_pool() {
        let alloc = PortAllocator::new(10000, 10002).without_host_probe(); // two allocatable ports
        // Reserve several out-of-range ports (as adoption does).
        for p in [80u16, 443, 8080] {
            alloc.reserve(p).await.unwrap();
        }
        // Both in-range ports are still allocatable.
        assert!(alloc.allocate().await.is_ok());
        assert!(alloc.allocate().await.is_ok());
        assert!(alloc.allocate().await.is_err());
    }

    /// A port Bun serves on may not be listening yet when the first workload
    /// starts (ingress binds late), so the host probe alone can't keep the
    /// allocator off it.
    #[tokio::test]
    async fn the_allocator_never_hands_out_a_service_port() {
        let alloc = PortAllocator::new(10000, 10004)
            .without_host_probe()
            .excluding([10001, 10003, 9117]);
        let mut handed_out = Vec::new();
        while let Ok(port) = alloc.allocate().await {
            handed_out.push(port);
        }
        handed_out.sort_unstable();
        assert_eq!(handed_out, vec![10000, 10002]);
        // Excluded ports still count as taken for exhaustion.
        assert!(matches!(
            alloc.allocate().await,
            Err(PortError::Exhausted { .. })
        ));
    }

    #[tokio::test]
    async fn total_ports_saturates_on_an_inverted_range() {
        let alloc = PortAllocator::new(6000, 5000).without_host_probe();
        assert_eq!(alloc.total_ports(), 0);
    }

    #[tokio::test]
    async fn from_config_uses_port_range() {
        let range = crate::config::node::PortRange {
            start: 20000,
            end: 20005,
        };
        let alloc = PortAllocator::from_config(&range).without_host_probe();
        let port = alloc.allocate().await.unwrap();
        assert!((20000..20005).contains(&port));
    }

    #[tokio::test]
    async fn concurrent_allocation_no_duplicates() {
        let alloc = PortAllocator::new(10000, 10100).without_host_probe();
        let mut handles = Vec::new();

        for _ in 0..50 {
            let alloc_clone = alloc.clone();
            handles.push(tokio::spawn(async move {
                alloc_clone.allocate().await.unwrap()
            }));
        }

        let mut ports = HashSet::new();
        for handle in handles {
            let port = handle.await.unwrap();
            assert!(ports.insert(port), "duplicate port {port}");
        }
        assert_eq!(ports.len(), 50);
    }

    #[tokio::test]
    async fn double_release_rejected() {
        let alloc = PortAllocator::new(10000, 10010).without_host_probe();
        let port = alloc.allocate().await.unwrap();
        alloc.release(port).await.unwrap();
        assert!(alloc.release(port).await.is_err());
    }
}
