//! The perimeter's `published` set: the host ports Bun has published to
//! workloads, which only cluster members may reach (#2537).
//!
//! The set follows the port allocator, cut to `[network] port_range`: it
//! narrows the range drop it replaced and never widens it. Two writes keep
//! it there:
//!
//! - [`PublishedPorts::cover`] adds one port to the kernel's set before its
//!   workload is created, so the port is closed to outsiders before anything
//!   can listen on it.
//! - [`PublishedPorts::rebuild`] re-applies the whole perimeter, with the set
//!   holding exactly the allocator's ports. That's how a released port leaves
//!   the set, and how a restarted Bun replaces whatever its previous process
//!   left in the kernel. The agent's tick asks for one whenever the kernel's
//!   set, as this process last wrote it, differs from the allocator's ports
//!   ([`PublishedPorts::needs_rebuild_for`]), and a failed one forgets that
//!   view until the next lands.
//!
//! Both take one lock and read the allocator under it, so they land in the
//! order they were decided. A rebuild never drops a port a cover has added:
//! the port was allocated before the cover, and stays allocated until its
//! workload has gone. A cover waits for this process's first rebuild, so
//! after a crash nothing is published before the set holds the adopted
//! workloads' ports and the input chain's drop is loaded.
//!
//! A host app awaiting its retirement after a restart takes no claim in the
//! allocator (#2601); [`PublishedPorts::keep_lingering`] keeps its port in
//! the set until the retirement lets it go.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::{Mutex, watch};

use super::rules::{self, FirewallError};
use crate::grill::port::PortAllocator;

/// How long a cover waits for the first rebuild. The agent's first health
/// tick applies it, within a second or two of start-up.
pub const DEFAULT_REBUILD_WAIT: Duration = Duration::from_secs(30);

/// Something that applies an nftables ruleset, as `nft -f -` does.
///
/// Two implementations exist: [`Nft`], which runs the binary, and a
/// recording one in the tests, which can hold an apply open to show what
/// waits behind it.
pub trait RulesetApplier: Send + Sync + 'static {
    /// Apply `ruleset` as one transaction.
    fn apply(
        &self,
        ruleset: &str,
    ) -> impl std::future::Future<Output = Result<(), FirewallError>> + Send;
}

/// Applies rulesets with the `nft` binary.
#[derive(Debug, Clone)]
pub struct Nft {
    command: Vec<String>,
}

impl Default for Nft {
    fn default() -> Self {
        Self {
            command: vec!["nft".to_string()],
        }
    }
}

impl Nft {
    /// Run `command` in place of `nft`: a program and its leading arguments,
    /// such as `ip netns exec NAME nft` to apply inside a network namespace.
    pub fn with_command(command: Vec<String>) -> Self {
        Self { command }
    }
}

impl RulesetApplier for Nft {
    async fn apply(&self, ruleset: &str) -> Result<(), FirewallError> {
        rules::apply_ruleset_with(&self.command, ruleset).await
    }
}

/// The node's published host ports, as the perimeter's `published` set.
///
/// Cheap to clone: every clone shares the one set. A disabled one (rootless,
/// macOS, single-node tests) covers every port at once and writes nothing.
pub struct PublishedPorts<A = Nft> {
    shared: Arc<Shared<A>>,
    rebuild_wait: Duration,
}

impl<A> Clone for PublishedPorts<A> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            rebuild_wait: self.rebuild_wait,
        }
    }
}

struct Shared<A> {
    applier: A,
    allocator: PortAllocator,
    enabled: AtomicBool,
    /// The ports the kernel's set holds, as this process last wrote them.
    /// Held across every write, so the writes land in order.
    kernel: Mutex<BTreeSet<u16>>,
    /// Whether this process's perimeter is loaded and `kernel` is known:
    /// false until the first rebuild, and again after a write failed or the
    /// perimeter was removed.
    rebuilt: watch::Sender<bool>,
    /// Ports a process may still listen on although the allocator holds no
    /// claim for them, each with how many instances linger there: a host
    /// app awaiting its retirement after a restart (#2601).
    lingering: Mutex<BTreeMap<u16, usize>>,
}

impl<A: RulesetApplier> PublishedPorts<A> {
    /// A disabled set following `allocator`, written with `applier`.
    pub fn new(allocator: PortAllocator, applier: A) -> Self {
        Self {
            shared: Arc::new(Shared {
                applier,
                allocator,
                enabled: AtomicBool::new(false),
                kernel: Mutex::new(BTreeSet::new()),
                rebuilt: watch::Sender::new(false),
                lingering: Mutex::new(BTreeMap::new()),
            }),
            rebuild_wait: DEFAULT_REBUILD_WAIT,
        }
    }

    /// Wait at most `wait` for the first rebuild in [`Self::cover`].
    pub fn with_rebuild_wait(mut self, wait: Duration) -> Self {
        self.rebuild_wait = wait;
        self
    }

    /// Turn the set on or off. Every clone sees the change.
    pub fn set_enabled(&self, enabled: bool) {
        self.shared.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Whether the perimeter needs a rebuild before a port can be covered:
    /// it never was in this process, or a write since failed.
    pub fn needs_rebuild(&self) -> bool {
        !*self.shared.rebuilt.borrow()
    }

    /// Whether the tick should rebuild for `wanted`, the ports
    /// [`Self::wanted`] returned: the perimeter needs one, or the kernel's
    /// set differs from `wanted`. A cover whose launch then failed leaves its
    /// port in the kernel after the allocator has let it go, and only this
    /// comparison sees it.
    ///
    /// Never waits: while a write holds the view, the answer is `false`,
    /// and the next tick asks again.
    pub fn needs_rebuild_for(&self, wanted: &BTreeSet<u16>) -> bool {
        if self.needs_rebuild() {
            return true;
        }
        match self.shared.kernel.try_lock() {
            Ok(kernel) => *kernel != *wanted,
            Err(_) => false,
        }
    }

    /// Keep `port` in the set while a process the allocator holds no claim
    /// for may still listen on it, until [`Self::forget_lingering`]. Each
    /// call counts once.
    pub async fn keep_lingering(&self, port: u16) {
        *self.shared.lingering.lock().await.entry(port).or_default() += 1;
    }

    /// Undo one [`Self::keep_lingering`]. The port leaves the set at the
    /// next rebuild, unless the allocator or another lingering instance
    /// still holds it.
    pub async fn forget_lingering(&self, port: u16) {
        let mut lingering = self.shared.lingering.lock().await;
        if let Some(count) = lingering.get_mut(&port) {
            *count -= 1;
            if *count == 0 {
                lingering.remove(&port);
            }
        }
    }

    /// Make sure the kernel's set holds `port` before its workload is
    /// created. The port must already be allocated. A port outside the
    /// range is left open, as it always was, and writes nothing.
    ///
    /// Waits for this process's first rebuild, at most the rebuild wait.
    /// Returns at once when the set already holds the port, which it does
    /// for every restart of a workload whose port was covered before.
    pub async fn cover(&self, port: u16) -> Result<(), FirewallError> {
        if !self.shared.enabled.load(Ordering::Relaxed) || !self.in_range(port) {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + self.rebuild_wait;
        loop {
            let mut rebuilt = self.shared.rebuilt.subscribe();
            // Copy the answer out at once: the `Ref` `wait_for` returns holds
            // the channel's read lock.
            let in_place = matches!(
                tokio::time::timeout_at(deadline, rebuilt.wait_for(|done| *done)).await,
                Ok(Ok(_))
            );
            if !in_place {
                return Err(FirewallError::NotInPlace {
                    port,
                    waited_secs: self.rebuild_wait.as_secs(),
                });
            }
            let mut kernel = self.shared.kernel.lock().await;
            // A write failed, or the perimeter was removed, while this
            // waited for the lock: wait for the next rebuild.
            if self.needs_rebuild() {
                continue;
            }
            if kernel.contains(&port) {
                return Ok(());
            }
            if !self.shared.allocator.is_allocated(port).await {
                return Err(FirewallError::NotAllocated { port });
            }
            return match self
                .shared
                .applier
                .apply(&rules::published_port_addition(port))
                .await
            {
                Ok(()) => {
                    kernel.insert(port);
                    Ok(())
                }
                Err(error) => {
                    // The table may be gone (a host firewall reload): the
                    // agent's next tick rebuilds it.
                    self.shared.rebuilt.send_replace(false);
                    Err(error)
                }
            };
        }
    }

    /// The ports the set should hold: the allocator's and the lingering
    /// ones, inside `[network] port_range`. A port outside the range (a host
    /// app's own `port`, or an adopted workload's from an older range) was
    /// never closed by the range drop this set replaced, so the set leaves
    /// it alone too.
    pub async fn wanted(&self) -> BTreeSet<u16> {
        let mut ports = self.shared.allocator.ports().await;
        ports.extend(self.shared.lingering.lock().await.keys());
        ports.retain(|port| self.in_range(*port));
        ports
    }

    fn in_range(&self, port: u16) -> bool {
        let (start, end) = self.shared.allocator.range();
        (start..end).contains(&port)
    }

    /// Re-apply the whole perimeter, `render`ed with the allocator's ports
    /// as the set's elements. Returns the ports it rendered.
    ///
    /// The allocator is read under the write lock, so no cover can add a
    /// port between the read and the apply and then be undone by it.
    pub async fn rebuild<F>(&self, render: F) -> Result<BTreeSet<u16>, FirewallError>
    where
        F: FnOnce(&BTreeSet<u16>) -> Result<String, FirewallError>,
    {
        let mut kernel = self.shared.kernel.lock().await;
        let ports = self.wanted().await;
        let ruleset = render(&ports)?;
        if let Err(error) = self.shared.applier.apply(&ruleset).await {
            // `nft -f` commits all or nothing, but one killed on its timeout
            // may have committed first: the kernel holds either set, so the
            // view is unknown until the next rebuild writes it whole.
            kernel.clear();
            self.shared.rebuilt.send_replace(false);
            return Err(error);
        }
        *kernel = ports.clone();
        self.shared.rebuilt.send_replace(true);
        Ok(ports)
    }

    /// Remove the perimeter's tables (#2479). Covers wait for a rebuild
    /// afterwards.
    pub async fn remove(&self) -> Result<(), FirewallError> {
        let mut kernel = self.shared.kernel.lock().await;
        self.shared.rebuilt.send_replace(false);
        self.shared.applier.apply(&rules::removal_ruleset()).await?;
        kernel.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records every ruleset applied, in order. An apply can be held open
    /// until the test lets it go, or made to fail.
    #[derive(Clone, Default)]
    struct Recording {
        applied: Arc<std::sync::Mutex<Vec<String>>>,
        gate: Arc<std::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
        fail: Arc<AtomicBool>,
        /// Applies started, including any still held.
        entered: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Recording {
        fn applied(&self) -> Vec<String> {
            self.applied.lock().unwrap().clone()
        }

        /// Hold every apply until the returned semaphore gets a permit.
        fn hold(&self) -> Arc<tokio::sync::Semaphore> {
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            *self.gate.lock().unwrap() = Some(Arc::clone(&gate));
            gate
        }

        fn fail_next(&self, fail: bool) {
            self.fail.store(fail, Ordering::Relaxed);
        }
    }

    impl RulesetApplier for Recording {
        async fn apply(&self, ruleset: &str) -> Result<(), FirewallError> {
            self.entered.fetch_add(1, Ordering::SeqCst);
            let gate = self.gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.acquire().await.unwrap().forget();
            }
            if self.fail.swap(false, Ordering::Relaxed) {
                return Err(FirewallError::ApplyFailed {
                    reason: "no such table".to_string(),
                });
            }
            self.applied.lock().unwrap().push(ruleset.to_string());
            Ok(())
        }
    }

    fn allocator() -> PortAllocator {
        PortAllocator::new(20000, 20100).without_host_probe()
    }

    fn enabled(allocator: &PortAllocator) -> (PublishedPorts<Recording>, Recording) {
        let recording = Recording::default();
        let published = PublishedPorts::new(allocator.clone(), recording.clone());
        published.set_enabled(true);
        (published, recording)
    }

    /// Renders the set's elements and nothing else, so a test can read
    /// what a rebuild put in it.
    fn render(ports: &BTreeSet<u16>) -> Result<String, FirewallError> {
        Ok(format!("rebuild {ports:?}"))
    }

    #[tokio::test]
    async fn a_disabled_set_covers_at_once_and_writes_nothing() {
        let allocator = allocator();
        let recording = Recording::default();
        let published = PublishedPorts::new(allocator.clone(), recording.clone());
        let port = allocator.allocate().await.unwrap();
        published.cover(port).await.unwrap();
        assert!(recording.applied().is_empty());
    }

    #[tokio::test]
    async fn cover_adds_the_port_to_the_kernel_set_before_returning() {
        let allocator = allocator();
        let (published, recording) = enabled(&allocator);
        published.rebuild(render).await.unwrap();
        let port = allocator.allocate().await.unwrap();
        published.cover(port).await.unwrap();
        assert_eq!(
            recording.applied(),
            [
                "rebuild {}".to_string(),
                rules::published_port_addition(port)
            ]
        );
        // Covering it again (a restart) writes nothing.
        published.cover(port).await.unwrap();
        assert_eq!(recording.applied().len(), 2);
    }

    #[tokio::test]
    async fn a_rebuild_renders_the_allocated_ports_and_drops_released_ones() {
        let allocator = allocator();
        let (published, recording) = enabled(&allocator);
        let first = allocator.allocate().await.unwrap();
        let second = allocator.allocate().await.unwrap();
        assert_eq!(
            published.rebuild(render).await.unwrap(),
            [first, second].into()
        );
        allocator.release(first).await.unwrap();
        assert_eq!(published.rebuild(render).await.unwrap(), [second].into());
        assert_eq!(
            recording.applied().last().unwrap(),
            &format!("rebuild {{{second}}}")
        );
    }

    /// The set narrows the perimeter and never widens it (#2537): a port
    /// outside `[network] port_range` (a host app's own `port`, or an
    /// adopted workload's from an older range) was never closed, and the
    /// set leaves it alone.
    #[tokio::test]
    async fn a_rebuild_renders_only_the_ports_inside_the_range() {
        let allocator = allocator();
        let (published, _) = enabled(&allocator);
        // Share 20050 first, so the random allocation can't pick it (#3073).
        allocator.share(20050, &host_app("web")).await.unwrap();
        let inside = allocator.allocate().await.unwrap();
        allocator.share(8080, &host_app("api")).await.unwrap();
        allocator.reserve(40000).await.unwrap();
        // The range's end is exclusive, as the allocator's is.
        allocator.reserve(20100).await.unwrap();
        let expected: BTreeSet<u16> = [inside, 20050].into();
        assert_eq!(published.wanted().await, expected);
        assert_eq!(published.rebuild(render).await.unwrap(), expected);
    }

    #[tokio::test]
    async fn covering_a_port_outside_the_range_writes_nothing() {
        let allocator = allocator();
        let (published, recording) = enabled(&allocator);
        published.rebuild(render).await.unwrap();
        allocator.share(8080, &host_app("api")).await.unwrap();
        published.cover(8080).await.unwrap();
        assert_eq!(recording.applied(), ["rebuild {}".to_string()]);
    }

    /// A host app's port is shared by its instances: covering it again for
    /// a second instance writes nothing, and it stays in the set until the
    /// last claim is released.
    #[tokio::test]
    async fn a_shared_host_app_port_stays_until_its_last_claim_goes() {
        let allocator = allocator();
        let (published, recording) = enabled(&allocator);
        published.rebuild(render).await.unwrap();
        let web = host_app("web");
        allocator.share(20050, &web).await.unwrap();
        published.cover(20050).await.unwrap();
        allocator.share(20050, &web).await.unwrap();
        published.cover(20050).await.unwrap();
        assert_eq!(recording.applied().len(), 2);
        allocator.release(20050).await.unwrap();
        assert_eq!(published.rebuild(render).await.unwrap(), [20050].into());
        allocator.release(20050).await.unwrap();
        assert_eq!(published.rebuild(render).await.unwrap(), BTreeSet::new());
    }

    /// A port released while its workload still ran would leave the set at
    /// the next rebuild. The supervisor releases it only once the runtime
    /// has confirmed the exit; until then every rebuild keeps it.
    #[tokio::test]
    async fn a_port_leaves_the_set_only_after_it_is_released() {
        let allocator = allocator();
        let (published, _) = enabled(&allocator);
        published.rebuild(render).await.unwrap();
        let port = allocator.allocate().await.unwrap();
        published.cover(port).await.unwrap();
        for _ in 0..3 {
            assert_eq!(published.rebuild(render).await.unwrap(), [port].into());
        }
        allocator.release(port).await.unwrap();
        assert_eq!(published.rebuild(render).await.unwrap(), BTreeSet::new());
    }

    /// A launch that fails after its cover releases the port before the
    /// next tick. The allocator then matches what the last rebuild
    /// rendered, but the kernel's set still holds the port: the tick must
    /// rebuild anyway, or the port stays closed to outsiders.
    #[tokio::test]
    async fn a_covered_port_released_before_the_next_tick_leaves_the_set() {
        let allocator = allocator();
        let (published, recording) = enabled(&allocator);
        let rendered = published.rebuild(render).await.unwrap();
        let port = allocator.allocate().await.unwrap();
        published.cover(port).await.unwrap();
        allocator.release(port).await.unwrap();

        let wanted = published.wanted().await;
        assert_eq!(wanted, rendered, "the allocator is back where it was");
        assert!(published.needs_rebuild_for(&wanted));
        assert_eq!(published.rebuild(render).await.unwrap(), BTreeSet::new());
        assert_eq!(recording.applied().last().unwrap(), "rebuild {}");
        assert!(!published.needs_rebuild_for(&published.wanted().await));
    }

    /// Between an allocation and its cover the kernel lags the allocator
    /// too; a rebuild then only adds the port a little early.
    #[tokio::test]
    async fn the_set_is_in_step_once_a_rebuild_or_cover_has_landed() {
        let allocator = allocator();
        let (published, _) = enabled(&allocator);
        assert!(published.needs_rebuild_for(&BTreeSet::new()));
        published.rebuild(render).await.unwrap();
        assert!(!published.needs_rebuild_for(&published.wanted().await));
        let port = allocator.allocate().await.unwrap();
        published.cover(port).await.unwrap();
        assert!(!published.needs_rebuild_for(&published.wanted().await));
    }

    /// `nft -f` applies one transaction or nothing, but a rebuild that timed
    /// out may have been killed after the kernel committed it. Bun can't
    /// tell which, so it forgets its view: the next tick re-applies, and a
    /// cover waits for that rather than trust a port the kernel may no
    /// longer hold.
    #[tokio::test]
    async fn a_failed_rebuild_forgets_what_the_kernel_held() {
        let allocator = allocator();
        let (published, recording) = enabled(&allocator);
        let published = published.with_rebuild_wait(Duration::from_millis(20));
        let port = allocator.allocate().await.unwrap();
        published.rebuild(render).await.unwrap();
        // The workload goes, and the rebuild that drops its port times out
        // after the kernel committed it.
        allocator.release(port).await.unwrap();
        recording.fail_next(true);
        assert!(published.rebuild(render).await.is_err());

        // The next tick re-applies even with nothing else changed.
        assert!(published.needs_rebuild());
        assert!(published.needs_rebuild_for(&published.wanted().await));
        // The port goes to a new workload: its cover can't trust the old
        // view, so it waits for the rebuild.
        allocator.reserve(port).await.unwrap();
        assert!(matches!(
            published.cover(port).await,
            Err(FirewallError::NotInPlace { .. })
        ));
        assert_eq!(published.rebuild(render).await.unwrap(), [port].into());
        published.cover(port).await.unwrap();
        assert_eq!(
            recording.applied().last().unwrap(),
            &format!("rebuild {{{port}}}")
        );
    }

    /// A host app awaiting its retirement after a restart holds no claim
    /// in the allocator (#2601), but its process may still listen: the set
    /// keeps its port until the retirement lets it go.
    #[tokio::test]
    async fn a_lingering_port_stays_in_the_set_until_it_is_let_go() {
        let allocator = allocator();
        let (published, _) = enabled(&allocator);
        published.keep_lingering(20050).await;
        published.keep_lingering(8080).await;
        assert!(!allocator.is_allocated(20050).await);
        assert_eq!(published.rebuild(render).await.unwrap(), [20050].into());
        published.forget_lingering(20050).await;
        published.forget_lingering(8080).await;
        assert_eq!(published.rebuild(render).await.unwrap(), BTreeSet::new());
    }

    /// Two instances of one host app may linger on its port: it stays
    /// until the second has gone.
    #[tokio::test]
    async fn a_port_two_instances_linger_on_stays_until_both_go() {
        let allocator = allocator();
        let (published, _) = enabled(&allocator);
        published.keep_lingering(20050).await;
        published.keep_lingering(20050).await;
        published.forget_lingering(20050).await;
        assert_eq!(published.wanted().await, [20050].into());
        published.forget_lingering(20050).await;
        assert_eq!(published.wanted().await, BTreeSet::new());
    }

    fn host_app(name: &str) -> crate::meat::AppId {
        crate::meat::AppId::new(name, "default")
    }

    #[tokio::test]
    async fn a_port_that_was_never_allocated_is_refused() {
        let allocator = allocator();
        let (published, _) = enabled(&allocator);
        published.rebuild(render).await.unwrap();
        assert!(matches!(
            published.cover(20050).await,
            Err(FirewallError::NotAllocated { port: 20050 })
        ));
    }

    /// The order a rebuild and a cover were decided in is the order they
    /// land in. A rebuild that read the allocator before the port was
    /// allocated holds the cover back until it has applied, so it can't
    /// remove the port the cover added.
    #[tokio::test]
    async fn a_rebuild_in_flight_holds_a_cover_back_until_it_lands() {
        let allocator = allocator();
        let (published, recording) = enabled(&allocator);
        published.rebuild(render).await.unwrap();

        let gate = recording.hold();
        let rebuilding = tokio::spawn({
            let published = published.clone();
            async move { published.rebuild(render).await }
        });
        // The rebuild has read the allocator and waits in its apply.
        while recording.entered.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        let port = allocator.allocate().await.unwrap();
        let covering = tokio::spawn({
            let published = published.clone();
            async move { published.cover(port).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!covering.is_finished(), "the cover ran past the rebuild");

        gate.add_permits(2);
        rebuilding.await.unwrap().unwrap();
        covering.await.unwrap().unwrap();
        assert_eq!(
            recording.applied()[1..],
            [
                "rebuild {}".to_string(),
                rules::published_port_addition(port)
            ]
        );
    }

    /// After a crash, a new Bun starts with an empty view of the kernel. A
    /// cover waits for its first rebuild, which holds the adopted workloads'
    /// ports (reserved during adoption) and the new one alike, so nothing is
    /// published before the set is rebuilt.
    #[tokio::test]
    async fn after_a_restart_nothing_is_covered_before_the_set_is_rebuilt() {
        let allocator = allocator();
        allocator.reserve(20007).await.unwrap();
        let (published, recording) = enabled(&allocator);
        let port = allocator.allocate().await.unwrap();
        let covering = tokio::spawn({
            let published = published.clone();
            async move { published.cover(port).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!covering.is_finished(), "covered before the first rebuild");
        assert!(recording.applied().is_empty());

        let rendered = published.rebuild(render).await.unwrap();
        covering.await.unwrap().unwrap();
        assert_eq!(rendered, [20007, port].into());
        // The rebuild already holds the port, so the cover wrote nothing.
        assert_eq!(recording.applied(), [format!("rebuild {rendered:?}")]);
    }

    #[tokio::test]
    async fn a_cover_with_no_rebuild_in_time_fails_closed() {
        let allocator = allocator();
        let (published, recording) = enabled(&allocator);
        let published = published.with_rebuild_wait(Duration::from_millis(20));
        let port = allocator.allocate().await.unwrap();
        assert!(matches!(
            published.cover(port).await,
            Err(FirewallError::NotInPlace { .. })
        ));
        assert!(recording.applied().is_empty());
    }

    /// A failed add (the table was flushed by a host firewall reload)
    /// fails the launch and asks for a rebuild; covers wait for it.
    #[tokio::test]
    async fn a_failed_add_asks_for_a_rebuild_before_the_next_cover() {
        let allocator = allocator();
        let (published, recording) = enabled(&allocator);
        let published = published.with_rebuild_wait(Duration::from_millis(20));
        published.rebuild(render).await.unwrap();
        let port = allocator.allocate().await.unwrap();
        recording.fail_next(true);
        assert!(published.cover(port).await.is_err());
        assert!(published.needs_rebuild());
        assert!(matches!(
            published.cover(port).await,
            Err(FirewallError::NotInPlace { .. })
        ));
        assert_eq!(published.rebuild(render).await.unwrap(), [port].into());
        published.cover(port).await.unwrap();
    }

    #[tokio::test]
    async fn removal_forgets_the_set_and_covers_wait_for_a_rebuild() {
        let allocator = allocator();
        let (published, recording) = enabled(&allocator);
        let published = published.with_rebuild_wait(Duration::from_millis(20));
        let port = allocator.allocate().await.unwrap();
        published.rebuild(render).await.unwrap();
        published.remove().await.unwrap();
        assert_eq!(
            recording.applied().last().unwrap(),
            &rules::removal_ruleset()
        );
        assert!(published.needs_rebuild());
        assert!(published.cover(port).await.is_err());
    }
}
