//! Bun's two failover address loops (#2109).
//!
//! - [`run_address_leader`] runs on every node; only the leader acts. Once a
//!   second it proves it leads, notes the term in its renewal contacts, and
//!   proposes what [`crate::address::assign::assign`] decides: a grant for
//!   an unheld address, a release for one whose holder went silent.
//! - [`run_address_holder`] runs on every ingress node. Once a second it
//!   renews with the leader, reporting whether it could hold an address,
//!   and drives one [`Holder`] machine per address the leader says it holds,
//!   carrying out the machine's actions on an [`AddressLayer`]. It also
//!   removes any declared address it finds on its interfaces that it
//!   doesn't hold, and puts back one it holds that something else removed
//!   (systemd-networkd, say).
//!
//! A graceful stop, an upgrade or an OS reboot asks the holder loop to hand
//! its addresses over first, through a [`HandoverHandle`].

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::address::holder::{Granted, Holder, HolderAction, HolderEvent};
use crate::address::layer::{
    AddressLayer, InterfaceAddress, LayerError, ProbeOutcome, add_until, pick_interface,
};
use crate::address::types::{AddressObservation, ReleaseOutcome, ReleaseRequest};
use crate::address::{
    AddressName, AddressNetwork, HANDOVER_DRAIN, HolderReport, OBSERVE_EVERY, RENEW_EVERY,
    ReleaseReason, RenewAnswer, RenewRequest,
};
use crate::council::{CouncilNode, CouncilResponse, RaftRequest};
use crate::meat::NodeId;

/// How long one renewal or release request may take.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// How long one call on the address layer may take. A probe listens for a
/// second; `ip` answers in milliseconds.
pub const LAYER_TIMEOUT: Duration = Duration::from_secs(5);

/// How many announcements follow the first, one a round, so a switch or
/// router that missed the first still learns the new MAC.
const EXTRA_ANNOUNCEMENTS: u8 = 2;

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// The leader's loop: grant unheld addresses, take them from silent
/// holders. Every node runs it; followers only wait.
pub async fn run_address_leader(
    council: Arc<CouncilNode>,
    node_id: NodeId,
    shutdown: CancellationToken,
) {
    let mut interval = tokio::time::interval(RENEW_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = interval.tick() => {}
        }
        leader_round(&council, &node_id).await;
    }
}

/// One pass of the leader's loop.
pub async fn leader_round(council: &CouncilNode, node_id: &NodeId) {
    let declared = council
        .read_desired(|desired| !desired.addresses.records.is_empty())
        .await;
    // A background loop: a round followers answer late only skips a tick
    // (#1393).
    if !declared || !council.is_leader().await {
        return;
    }
    let addresses = council
        .read_desired(|desired| desired.addresses.clone())
        .await;
    let changes = {
        let mut contacts = council.address_contacts().lock().await;
        let now = Instant::now();
        contacts.observe_term(council.current_term(), now);
        crate::address::assign::assign(&addresses, &contacts, node_id, now, now_unix_ms())
    };
    for change in changes {
        let described = format!("{change:?}");
        match council
            .write_within(
                Duration::from_secs(3),
                RaftRequest::Address(Box::new(change)),
            )
            .await
        {
            Ok(CouncilResponse::Refused { reason }) => {
                crate::diag!("addresses: refused {described}: {reason}");
                return;
            }
            Ok(_) => crate::diag!("addresses: {described}"),
            Err(error) => {
                crate::diag!("addresses: could not write {described}: {error}");
                return;
            }
        }
    }
}

/// The holder loop's way to the leader.
pub trait LeaderLink: Send + Sync + 'static {
    /// Renew; `None` when no leader answered.
    fn renew(&self, request: RenewRequest) -> impl Future<Output = Option<RenewAnswer>> + Send;
    /// Release; `None` when no leader answered.
    fn release(
        &self,
        request: ReleaseRequest,
    ) -> impl Future<Output = Option<ReleaseOutcome>> + Send;
}

/// The real [`LeaderLink`]: HTTP to whichever node leads.
pub struct HttpLeaderLink {
    cluster_http: crate::cluster::ClusterHttp,
    metrics_rx: crate::cluster::directory::MetricsReceiver,
    directory_rx: watch::Receiver<crate::mustard::directory::NodeDirectory>,
    raft_to_api_offset: i32,
}

impl HttpLeaderLink {
    /// A link that finds the leader the way the placement poll does.
    pub fn new(
        cluster_http: crate::cluster::ClusterHttp,
        metrics_rx: crate::cluster::directory::MetricsReceiver,
        directory_rx: watch::Receiver<crate::mustard::directory::NodeDirectory>,
        raft_to_api_offset: i32,
    ) -> Self {
        Self {
            cluster_http,
            metrics_rx,
            directory_rx,
            raft_to_api_offset,
        }
    }

    fn leader_url(&self, path: &str) -> Option<String> {
        let view = crate::cluster::directory::resolve_leader(
            &self.metrics_rx,
            &self.directory_rx,
            self.raft_to_api_offset,
            0,
        )?;
        let address = view.api_address?;
        Some(self.cluster_http.url(&address.to_string(), path))
    }

    pub(crate) async fn post<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Option<T> {
        let url = self.leader_url(path)?;
        let mut request = self.cluster_http.client().post(url).json(body);
        if let Some(token) = self.cluster_http.bearer() {
            request = request.bearer_auth(token);
        }
        let exchange = async { request.send().await?.error_for_status()?.json::<T>().await };
        tokio::time::timeout(REQUEST_TIMEOUT, exchange)
            .await
            .ok()?
            .ok()
    }
}

impl LeaderLink for HttpLeaderLink {
    async fn renew(&self, request: RenewRequest) -> Option<RenewAnswer> {
        self.post("/v1/addresses/renew", &request).await
    }

    async fn release(&self, request: ReleaseRequest) -> Option<ReleaseOutcome> {
        self.post("/v1/addresses/release", &request).await
    }
}

/// An agent loop turn that has run this long counts as a stall, which the
/// node reports to the leader (#2109). Ten times the loop's
/// one-second turn budget: slow turns of a second or two happen on a busy
/// node and shouldn't move an address, a loop wedged for ten seconds has
/// stopped following the cluster.
pub const STALLED_LOOP_UNREADY: Duration = Duration::from_secs(10);

/// A stall check for [`HolderSettings::stalled`]: the reason, while
/// the agent loop's turn in progress has run longer than `after`.
pub fn stalled_loop_check(
    heartbeat: Arc<crate::bun::loop_watchdog::LoopHeartbeat>,
    after: Duration,
) -> Arc<dyn Fn() -> Option<String> + Send + Sync> {
    Arc::new(move || {
        let turn = heartbeat.current()?;
        let ran = Duration::from_millis(heartbeat.now_ms().saturating_sub(turn.started_ms));
        if ran <= after {
            return None;
        }
        let what = match turn.detail {
            Some(detail) => format!("{} ({detail})", turn.branch.label()),
            None => turn.branch.label().to_string(),
        };
        Some(format!(
            "the agent loop has been stuck in {what} for {} s",
            ran.as_secs()
        ))
    })
}

/// Run `call` on `layer` off the async threads, giving up after `timeout`.
async fn run_blocking<A: AddressLayer, T: Send + 'static>(
    layer: Arc<A>,
    timeout: Duration,
    call: impl FnOnce(&A) -> Result<T, LayerError> + Send + 'static,
) -> Result<T, LayerError> {
    let task = tokio::task::spawn_blocking(move || call(&layer));
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(LayerError::Unsupported(format!(
            "the blocking call failed: {error}"
        ))),
        Err(_) => Err(LayerError::Unsupported(format!(
            "no answer within {timeout:?}"
        ))),
    }
}

/// One observation: this node's MACs, and for each target who answered a
/// probe (when the node has an interface on its segment) and whether its
/// ingress answered a plain HTTP request.
async fn observe<A: AddressLayer>(
    layer: Arc<A>,
    targets: Vec<(AddressNetwork, Option<String>)>,
    http_port: Option<u16>,
    timeout: Duration,
) -> Observed {
    let macs = run_blocking(Arc::clone(&layer), timeout, |layer| layer.macs())
        .await
        .unwrap_or_else(|error| {
            crate::diag!("addresses: could not list this node's MACs: {error}");
            Vec::new()
        });
    let mut observed = Vec::new();
    for (network, interface) in targets {
        // Stamped before the probe and the HTTP check, which take seconds:
        // the leader compares it with when the holder took the address.
        let at_unix_ms = now_unix_ms();
        let (probed, answered_by) = match interface {
            Some(interface) => {
                match run_blocking(Arc::clone(&layer), timeout, move |layer| {
                    layer.observe(&network, &interface)
                })
                .await
                {
                    Ok(macs) => (true, macs.iter().map(|mac| mac.to_lowercase()).collect()),
                    Err(error) => {
                        crate::diag!("addresses: could not probe {network}: {error}");
                        (false, Vec::new())
                    }
                }
            }
            None => (false, Vec::new()),
        };
        let unreachable = match http_port {
            Some(port) => ingress_unreachable(network.address, port, REACH_TIMEOUT).await,
            None => None,
        };
        observed.push(AddressObservation {
            address: network.address,
            answered_by,
            probed,
            checked_http: http_port.is_some(),
            unreachable,
            at_unix_ms,
        });
    }
    Observed { macs, observed }
}

/// Why a plain HTTP request to `address:port` got no HTTP answer within
/// `timeout`, or `None` when it got one: any status counts, a 404 for an
/// unknown host among them, since only the holder's Wrapper answers there.
pub async fn ingress_unreachable(
    address: std::net::IpAddr,
    port: u16,
    timeout: Duration,
) -> Option<String> {
    let client = match crate::http_client::builder()
        .no_proxy()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(error) => return Some(format!("no HTTP client: {error}")),
    };
    let url = format!("http://{}/", std::net::SocketAddr::new(address, port));
    match client.get(url).send().await {
        Ok(_) => None,
        Err(error) => {
            let mut detail = error.to_string();
            let mut source = std::error::Error::source(&error);
            while let Some(cause) = source {
                detail.push_str(": ");
                detail.push_str(&cause.to_string());
                source = cause.source();
            }
            Some(detail)
        }
    }
}

/// What the holder loop needs to know about its node.
#[derive(Clone)]
pub struct HolderSettings {
    /// This node.
    pub node_id: NodeId,
    /// `[ingress] address_interface`, if set.
    pub address_interface: Option<String>,
    /// Why this node can never hold an address (rootless, not Linux).
    pub cannot_hold: Option<String>,
    /// Why the ingress isn't ready now, or `None` when it is.
    pub unready: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// Why the agent loop counts as stalled now, or `None`. Reported to the
    /// leader, never a reason to give an address up unasked.
    pub stalled: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// How many ingress requests are in flight, for the handover drain.
    pub in_flight: Arc<dyn Fn() -> usize + Send + Sync>,
    /// How long the handover drain waits at most.
    pub drain: Duration,
    /// The ingress's switch for ending kept-alive connections, turned on
    /// while a handover drains.
    pub connection_drain: Option<crate::sesame::connection::ConnectionDrain>,
    /// How long one call on the address layer (`ip`, a probe) may take.
    pub layer_timeout: Duration,
    /// How often the node probes the declared addresses it doesn't hold
    /// and checks their ingress answers.
    pub observe_every: Duration,
    /// The ingress's plain HTTP port, for the reachability check; `None`
    /// skips it.
    pub ingress_http_port: Option<u16>,
    /// Where the declared addresses go, for the perimeter firewall.
    pub declared: Option<Arc<watch::Sender<std::collections::BTreeSet<std::net::IpAddr>>>>,
}

impl HolderSettings {
    /// Settings for an ingress node that is always ready and has nothing
    /// in flight: for tests, and the base the real settings start from.
    pub fn new(node_id: NodeId) -> Self {
        Self {
            node_id,
            address_interface: None,
            cannot_hold: None,
            unready: Arc::new(|| None),
            stalled: Arc::new(|| None),
            in_flight: Arc::new(|| 0),
            drain: HANDOVER_DRAIN,
            connection_drain: None,
            layer_timeout: LAYER_TIMEOUT,
            observe_every: OBSERVE_EVERY,
            ingress_http_port: None,
            declared: None,
        }
    }
}

/// How long the reachability check's HTTP request may take.
const REACH_TIMEOUT: Duration = Duration::from_secs(3);

/// What the last observation found: this node's hardware addresses, and
/// what it saw of each declared address it doesn't hold.
#[derive(Debug, Clone, Default)]
struct Observed {
    macs: Vec<String>,
    observed: Vec<AddressObservation>,
}

/// One address on this node.
struct Slot {
    holder: Holder,
    network: AddressNetwork,
    interface: Option<String>,
    announcements_left: u8,
}

/// How often a node with no address declared lists its interfaces for
/// its renewals.
pub const IDLE_INTERFACES_EVERY: Duration = Duration::from_secs(30);

/// The holder loop's state between rounds.
pub struct HolderTask<L: LeaderLink, A: AddressLayer> {
    settings: HolderSettings,
    link: L,
    layer: Arc<A>,
    slots: BTreeMap<AddressName, Slot>,
    declared: Vec<AddressNetwork>,
    /// Set once Bun is going away: report unready, take nothing new.
    leaving: Option<ReleaseReason>,
    /// The last observation, written by its own task so a slow probe or
    /// HTTP request never holds up a renewal.
    observed: Arc<watch::Sender<Observed>>,
    /// When the next observation is due.
    next_observation: Instant,
    /// The observation in progress, if one is.
    observing: Option<tokio::task::JoinHandle<()>>,
    /// The interfaces an idle round reports, and when they were listed.
    idle_interfaces: Option<(Instant, Vec<InterfaceAddress>)>,
}

impl<L: LeaderLink, A: AddressLayer> HolderTask<L, A> {
    /// A holder loop that holds nothing yet.
    pub fn new(settings: HolderSettings, link: L, layer: Arc<A>) -> Self {
        Self {
            settings,
            link,
            layer,
            slots: BTreeMap::new(),
            declared: Vec::new(),
            leaving: None,
            observed: Arc::new(watch::Sender::new(Observed::default())),
            next_observation: Instant::now(),
            observing: None,
            idle_interfaces: None,
        }
    }

    /// The addresses this node should have on its interface now.
    pub fn holding(&self) -> Vec<AddressName> {
        let now = Instant::now();
        self.slots
            .iter()
            .filter(|(_, slot)| slot.holder.should_be_present(now))
            .map(|(name, _)| name.clone())
            .collect()
    }

    async fn interfaces(&self) -> Vec<InterfaceAddress> {
        match self.blocking(|layer| layer.interfaces()).await {
            Ok(interfaces) => interfaces,
            Err(error) => {
                crate::diag!("addresses: could not list interfaces: {error}");
                Vec::new()
            }
        }
    }

    /// The interfaces an idle round reports: listed at most every
    /// [`IDLE_INTERFACES_EVERY`].
    async fn idle_interfaces(&mut self) -> Vec<InterfaceAddress> {
        let now = Instant::now();
        if let Some((listed, interfaces)) = &self.idle_interfaces
            && now.saturating_duration_since(*listed) < IDLE_INTERFACES_EVERY
        {
            return interfaces.clone();
        }
        let interfaces = self.interfaces().await;
        self.idle_interfaces = Some((now, interfaces.clone()));
        interfaces
    }

    fn report(&self, interfaces: &[InterfaceAddress]) -> HolderReport {
        let unready = match &self.leaving {
            Some(reason) => Some(format!("leaving: {reason}")),
            None => (self.settings.unready)(),
        };
        let Observed { macs, observed } = self.observed.borrow().clone();
        // An address this node has taken since is no longer one to observe.
        let observed = observed
            .into_iter()
            .filter(|seen| {
                !self
                    .slots
                    .values()
                    .any(|slot| slot.network.address == seen.address)
            })
            .collect();
        HolderReport {
            macs,
            observed,
            unready,
            cannot_hold: self.settings.cannot_hold.clone(),
            interfaces: interfaces
                .iter()
                // Every address of the node's own, a `/32` among them, so
                // the leader can refuse to grant a node its own address;
                // not the failover addresses Bun added.
                .filter(|own| !own.managed)
                .map(InterfaceAddress::as_report)
                .collect(),
            interface_named: self.settings.address_interface.is_some(),
            upgrading: matches!(self.leaving, Some(ReleaseReason::Upgrading)),
            stalled: (self.settings.stalled)(),
        }
    }

    /// One round: renew, follow the answer, check leases, sweep.
    pub async fn round(&mut self) {
        // With nothing declared and nothing held, the leader needs the
        // node's segments only for `relish apply`'s warning about a first
        // address, so list them every IDLE_INTERFACES_EVERY rather than
        // spawning `ip` twice a second on every ingress node.
        let idle = self.declared.is_empty() && self.slots.is_empty();
        let interfaces = if idle {
            self.idle_interfaces().await
        } else {
            self.idle_interfaces = None;
            self.interfaces().await
        };
        let report = self.report(&interfaces);
        let unready = report.unready.clone();
        let sent_at = Instant::now();
        let answer = self
            .link
            .renew(RenewRequest {
                node_id: self.settings.node_id.0.clone(),
                report,
            })
            .await;
        // A first answer that declares something, after an idle round,
        // needs the interfaces the round skipped.
        let mut interfaces = interfaces;
        if idle
            && answer
                .as_ref()
                .is_some_and(|answer| !answer.declared.is_empty() || !answer.held.is_empty())
        {
            interfaces = self.interfaces().await;
        }
        if let Some(answer) = answer {
            self.follow(answer, sent_at, &interfaces).await;
        }
        let names: Vec<AddressName> = self.slots.keys().cloned().collect();
        for name in &names {
            self.feed(name, HolderEvent::Tick, &interfaces).await;
        }
        // An ingress that stopped serving gives its addresses up.
        if let Some(detail) = unready
            && self.leaving.is_none()
        {
            for name in &names {
                self.feed(
                    name,
                    HolderEvent::Leave(ReleaseReason::Unhealthy {
                        detail: detail.clone(),
                    }),
                    &interfaces,
                )
                .await;
            }
        }
        self.announce_again().await;
        self.sweep().await;
        self.observe_when_due(&interfaces);
        self.slots
            .retain(|_, slot| slot.holder.state() != &crate::address::holder::HolderState::Idle);
    }

    async fn follow(
        &mut self,
        answer: RenewAnswer,
        sent_at: Instant,
        interfaces: &[InterfaceAddress],
    ) {
        self.declared = answer.declared;
        if let Some(declared) = &self.settings.declared {
            let addresses: std::collections::BTreeSet<std::net::IpAddr> = self
                .declared
                .iter()
                .map(|network| network.address)
                .collect();
            declared.send_if_modified(|current| {
                let changed = *current != addresses;
                if changed {
                    *current = addresses;
                }
                changed
            });
        }
        match self.leaving.clone() {
            None => {
                for held in &answer.held {
                    self.slots.entry(held.name.clone()).or_insert_with(|| Slot {
                        holder: Holder::new(),
                        network: held.network,
                        interface: None,
                        announcements_left: 0,
                    });
                }
            }
            // A node on its way out hands back any grant it didn't hold
            // before, without probing or adding it: otherwise the address
            // would sit granted to a node that never takes it, renewed for
            // as long as the node keeps renewing.
            Some(reason) => {
                for held in &answer.held {
                    if self.slots.contains_key(&held.name) {
                        continue;
                    }
                    let _ = self
                        .link
                        .release(ReleaseRequest {
                            node_id: self.settings.node_id.0.clone(),
                            name: held.name.clone(),
                            generation: held.generation,
                            reason: reason.clone(),
                        })
                        .await;
                }
            }
        }
        let names: Vec<AddressName> = self.slots.keys().cloned().collect();
        for name in names {
            let held = answer
                .held
                .iter()
                .find(|held| held.name == name)
                .map(|held| Granted {
                    generation: held.generation,
                    release_requested: held.release_requested,
                });
            self.feed(&name, HolderEvent::Answered { held, sent_at }, interfaces)
                .await;
        }
    }

    /// Give every address up: drain, remove, commit. Used on a graceful
    /// stop, an upgrade and a reboot.
    pub async fn leave_all(&mut self, reason: ReleaseReason) {
        self.leaving = Some(reason.clone());
        let interfaces = self.interfaces().await;
        let names: Vec<AddressName> = self.slots.keys().cloned().collect();
        for name in names {
            self.feed(&name, HolderEvent::Leave(reason.clone()), &interfaces)
                .await;
        }
    }

    /// Take addresses again after [`Self::leave_all`]: the reason to leave
    /// went away (an upgrade that failed before its exec).
    pub fn resume(&mut self) {
        self.leaving = None;
    }

    /// Feed one event to one slot's machine and carry out what it asks,
    /// feeding back the events those actions produce.
    async fn feed(
        &mut self,
        name: &AddressName,
        event: HolderEvent,
        interfaces: &[InterfaceAddress],
    ) {
        let mut events = vec![event];
        while let Some(event) = events.pop() {
            let Some(slot) = self.slots.get_mut(name) else {
                return;
            };
            let actions = slot.holder.on(event, Instant::now());
            for action in actions {
                if let Some(next) = self.act(name, action, interfaces).await {
                    events.push(next);
                }
            }
        }
    }

    async fn act(
        &mut self,
        name: &AddressName,
        action: HolderAction,
        interfaces: &[InterfaceAddress],
    ) -> Option<HolderEvent> {
        let slot = self.slots.get_mut(name)?;
        let network = slot.network;
        if slot.interface.is_none() {
            slot.interface = pick_interface(
                interfaces,
                &network,
                self.settings.address_interface.as_deref(),
            );
        }
        let interface = slot.interface.clone();
        let unhealthy =
            |detail: String| Some(HolderEvent::Leave(ReleaseReason::Unhealthy { detail }));
        match action {
            HolderAction::Probe => {
                let Some(interface) = interface else {
                    return unhealthy(format!("no interface on {network}"));
                };
                match self
                    .blocking(move |layer| layer.probe(&network, &interface))
                    .await
                {
                    Ok(ProbeOutcome::Clear) => Some(HolderEvent::ProbeClear),
                    Ok(ProbeOutcome::Conflict(mac)) => {
                        crate::diag!("addresses: {mac} already answers for {network}");
                        Some(HolderEvent::ProbeConflict { mac })
                    }
                    Err(error) => unhealthy(format!("probe failed: {error}")),
                }
            }
            HolderAction::Add { lease_until } | HolderAction::Refresh { lease_until } => {
                let adding = matches!(action, HolderAction::Add { .. });
                let interface = interface?;
                // The lifetime is worked out inside the blocking call, just
                // before `ip` runs, not here (`add_until`).
                match self
                    .blocking(move |layer| add_until(layer, &network, &interface, lease_until))
                    .await
                {
                    Ok(true) => {
                        if adding {
                            crate::diag!("addresses: holding {name} ({network})");
                            if let Some(slot) = self.slots.get_mut(name) {
                                slot.announcements_left = EXTRA_ANNOUNCEMENTS;
                            }
                        }
                        None
                    }
                    // The lease ended while the kernel was being told: the
                    // next tick sees it and lets the address go.
                    Ok(false) => None,
                    Err(error) => unhealthy(format!("could not add the address: {error}")),
                }
            }
            HolderAction::Announce => {
                let interface = interface?;
                if let Err(error) = self
                    .blocking(move |layer| layer.announce(&network, &interface))
                    .await
                {
                    crate::diag!("addresses: could not announce {network}: {error}");
                }
                None
            }
            HolderAction::Drain => {
                // Clients holding a kept-alive connection reconnect, and
                // so reach the next holder, instead of sending their next
                // request to an address this node is about to let go.
                if let Some(drain) = &self.settings.connection_drain {
                    drain.start(network.address);
                }
                let deadline = Instant::now() + self.settings.drain;
                while (self.settings.in_flight)() > 0 && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                // The address comes off next, so nothing new reaches this
                // node through it: connections to the node's own address
                // may be kept alive again.
                if let Some(drain) = &self.settings.connection_drain {
                    drain.stop(network.address);
                }
                None
            }
            HolderAction::Remove => {
                // Never put on, so nothing to take off.
                let Some(interface) = interface else {
                    return Some(HolderEvent::Removed);
                };
                match self
                    .blocking(move |layer| layer.remove(&network, &interface))
                    .await
                {
                    Ok(()) => {
                        crate::diag!("addresses: no longer holding {name} ({network})");
                        Some(HolderEvent::Removed)
                    }
                    // Not removed: the release waits, and the removal is
                    // tried again on the next tick.
                    Err(error) => {
                        crate::diag!("addresses: could not remove {network}: {error}");
                        None
                    }
                }
            }
            HolderAction::CommitRelease { generation, reason } => {
                let outcome = self
                    .link
                    .release(ReleaseRequest {
                        node_id: self.settings.node_id.0.clone(),
                        name: name.clone(),
                        generation,
                        reason,
                    })
                    .await;
                outcome.map(|_| HolderEvent::ReleaseCommitted)
            }
        }
    }

    async fn announce_again(&mut self) {
        let now = Instant::now();
        let due: Vec<(AddressNetwork, String)> = self
            .slots
            .values_mut()
            .filter(|slot| slot.announcements_left > 0 && slot.holder.should_be_present(now))
            .filter_map(|slot| {
                slot.announcements_left -= 1;
                Some((slot.network, slot.interface.clone()?))
            })
            .collect();
        for (network, interface) in due {
            let _ = self
                .blocking(move |layer| layer.announce(&network, &interface))
                .await;
        }
    }

    /// Start an observation if one is due and none is running: probe each
    /// declared address this node doesn't hold, and send its ingress a
    /// plain HTTP request (#2109). It runs as a task of its own; the next
    /// renewal reports what it found.
    fn observe_when_due(&mut self, interfaces: &[InterfaceAddress]) {
        let now = Instant::now();
        if self.declared.is_empty()
            || now < self.next_observation
            || self
                .observing
                .as_ref()
                .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        self.next_observation = now + self.settings.observe_every;
        let targets: Vec<(AddressNetwork, Option<String>)> = self
            .declared
            .iter()
            .filter(|network| {
                !self
                    .slots
                    .values()
                    .any(|slot| slot.network.address == network.address)
            })
            .map(|network| {
                let interface = pick_interface(
                    interfaces,
                    network,
                    self.settings.address_interface.as_deref(),
                );
                (*network, interface)
            })
            .collect();
        let layer = Arc::clone(&self.layer);
        let timeout = self.settings.layer_timeout;
        let http_port = self.settings.ingress_http_port;
        let observed = Arc::clone(&self.observed);
        self.observing = Some(tokio::spawn(async move {
            let found = observe(layer, targets, http_port, timeout).await;
            observed.send_replace(found);
        }));
    }

    /// Run `call` on the layer off the async threads, giving up after the
    /// layer timeout: a hung `ip` or packet socket must not stall the loop
    /// that keeps the leases. A call that times out keeps running on its
    /// blocking thread; its result is dropped.
    async fn blocking<T: Send + 'static>(
        &self,
        call: impl FnOnce(&A) -> Result<T, LayerError> + Send + 'static,
    ) -> Result<T, LayerError> {
        run_blocking(Arc::clone(&self.layer), self.settings.layer_timeout, call).await
    }

    /// Remove any declared address on an interface that this node doesn't
    /// hold, and put back one it holds that something else removed.
    async fn sweep(&mut self) {
        if self.declared.is_empty() {
            return;
        }
        let interfaces = self.interfaces().await;
        let now = Instant::now();
        for network in self.declared.clone() {
            // Only an address Bun added: a node's own `/32` that happens to
            // match (a WireGuard address, say) is never touched.
            let found = interfaces
                .iter()
                .find(|own| own.managed && own.address == network.address)
                .map(|own| own.interface.clone());
            let slot = self
                .slots
                .values()
                .find(|slot| slot.network.address == network.address);
            let should = slot.is_some_and(|slot| slot.holder.should_be_present(now));
            match (found, should) {
                (Some(interface), false) => {
                    crate::diag!("addresses: removing {network}, which this node doesn't hold");
                    let _ = self
                        .blocking(move |layer| layer.remove(&network, &interface))
                        .await;
                }
                (None, true) => {
                    let Some(slot) = slot else { continue };
                    let (
                        Some(interface),
                        crate::address::holder::HolderState::Holding { lease_until, .. },
                    ) = (slot.interface.clone(), slot.holder.state().clone())
                    else {
                        continue;
                    };
                    crate::diag!(
                        "addresses: {network} went missing from {interface}; adding it back"
                    );
                    let _ = self
                        .blocking(move |layer| add_until(layer, &network, &interface, lease_until))
                        .await;
                }
                _ => {}
            }
        }
    }
}

/// What a [`HandoverHandle`] asks of the holder loop.
#[derive(Debug)]
pub(crate) enum Control {
    /// Give every address up, and take no new one until resumed.
    Leave(ReleaseReason, oneshot::Sender<()>),
    /// The node isn't going after all (an upgrade that failed before its
    /// exec): it may hold addresses again.
    Resume,
}

/// Asks the holder loop to hand its addresses over before Bun goes away.
#[derive(Clone)]
pub struct HandoverHandle {
    tx: mpsc::Sender<Control>,
}

impl HandoverHandle {
    /// Hand every address over and wait, at most `within`, until done.
    pub async fn hand_over(&self, reason: ReleaseReason, within: Duration) {
        let (done_tx, done_rx) = oneshot::channel();
        if self.tx.send(Control::Leave(reason, done_tx)).await.is_err() {
            return;
        }
        let _ = tokio::time::timeout(within, done_rx).await;
    }

    /// Let the node hold addresses again after a handover that turned out
    /// not to be needed.
    pub async fn resume(&self) {
        let _ = self.tx.send(Control::Resume).await;
    }

    /// [`Self::resume`] without waiting, for the agent loop. A full channel
    /// means requests are already queued that the holder loop reads first.
    pub fn resume_now(&self) {
        let _ = self.tx.try_send(Control::Resume);
    }

    /// A handle and the receiving end a test reads its requests from.
    #[cfg(test)]
    pub(crate) fn pair() -> (Self, mpsc::Receiver<Control>) {
        let (tx, rx) = mpsc::channel(4);
        (Self { tx }, rx)
    }
}

/// How long a stop waits for the handover: the drain plus a release.
pub const HANDOVER_WAIT: Duration = Duration::from_secs(HANDOVER_DRAIN.as_secs() + 4);

/// Start the holder loop. It runs until `shutdown`; a handover through the
/// returned handle gives every address up and stops taking new ones.
pub fn spawn_address_holder<L: LeaderLink, A: AddressLayer>(
    mut task: HolderTask<L, A>,
    shutdown: CancellationToken,
) -> (HandoverHandle, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<Control>(4);
    let handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(RENEW_EVERY);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    // A stop that skipped the handover still gives the
                    // addresses up rather than leave them to the kernel.
                    let _ = tokio::time::timeout(
                        HANDOVER_WAIT,
                        task.leave_all(ReleaseReason::Stopping),
                    )
                    .await;
                    return;
                }
                Some(control) = rx.recv() => match control {
                    Control::Leave(reason, done) => {
                        task.leave_all(reason).await;
                        let _ = done.send(());
                    }
                    Control::Resume => task.resume(),
                },
                _ = interval.tick() => task.round().await,
            }
        }
    });
    (HandoverHandle { tx }, handle)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::address::layer::{LayerCall, RecordingLayer};
    use crate::address::types::{AddressChange, AddressPurpose, AddressSpec, FailoverAddresses};

    /// A leader in a box: committed state, and whether it answers.
    #[derive(Default)]
    struct FakeLeader {
        state: Mutex<FailoverAddresses>,
        reports: Mutex<Vec<HolderReport>>,
        silent: std::sync::atomic::AtomicBool,
    }

    impl LeaderLink for Arc<FakeLeader> {
        async fn renew(&self, request: RenewRequest) -> Option<RenewAnswer> {
            if self.silent.load(std::sync::atomic::Ordering::SeqCst) {
                return None;
            }
            self.reports.lock().unwrap().push(request.report);
            Some(
                self.state
                    .lock()
                    .unwrap()
                    .answer_for(&NodeId(request.node_id)),
            )
        }

        async fn release(&self, request: ReleaseRequest) -> Option<ReleaseOutcome> {
            if self.silent.load(std::sync::atomic::Ordering::SeqCst) {
                return None;
            }
            let change = AddressChange::Release {
                name: request.name,
                node: NodeId(request.node_id),
                generation: request.generation,
                reason: request.reason,
                at_unix_ms: 0,
            };
            Some(match self.state.lock().unwrap().apply(&change) {
                Ok(()) => ReleaseOutcome::Released,
                Err(_) => ReleaseOutcome::AlreadyMoved,
            })
        }
    }

    fn lan() -> Vec<InterfaceAddress> {
        vec![InterfaceAddress {
            interface: "eth0".into(),
            address: "192.168.1.11".parse().unwrap(),
            prefix: 24,
            managed: false,
        }]
    }

    fn front() -> AddressNetwork {
        "192.168.1.50/24".parse().unwrap()
    }

    fn granted_to(node: &str) -> Arc<FakeLeader> {
        let leader = Arc::new(FakeLeader::default());
        {
            let mut state = leader.state.lock().unwrap();
            state
                .apply(&AddressChange::Declare {
                    name: "front".parse().unwrap(),
                    spec: AddressSpec {
                        network: front(),
                        serves: AddressPurpose::Ingress,
                    },
                })
                .unwrap();
            state
                .apply(&AddressChange::Grant {
                    name: "front".parse().unwrap(),
                    node: NodeId(node.into()),
                    generation: 0,
                    at_unix_ms: 0,
                })
                .unwrap();
        }
        leader
    }

    #[tokio::test]
    async fn a_granted_node_probes_adds_and_announces_the_address() {
        let leader = granted_to("n1");
        let layer = Arc::new(RecordingLayer::new(lan()));
        let mut task = HolderTask::new(
            HolderSettings::new(NodeId("n1".into())),
            Arc::clone(&leader),
            Arc::clone(&layer),
        );
        task.round().await;
        assert!(layer.is_present(front().address));
        let calls = layer.calls();
        assert_eq!(calls[0], LayerCall::Probe(front().address));
        assert_eq!(calls[1], LayerCall::Add(front().address, 4));
        assert_eq!(calls[2], LayerCall::Announce(front().address));
        // The next rounds announce again, twice, then stop.
        task.round().await;
        task.round().await;
        task.round().await;
        let announced = layer
            .calls()
            .iter()
            .filter(|call| matches!(call, LayerCall::Announce(_)))
            .count();
        assert_eq!(announced, 3);
    }

    /// With nothing declared a node still tells the leader its segments, so
    /// `relish apply` can warn about a first address no node could hold;
    /// it lists them only every [`IDLE_INTERFACES_EVERY`], not every round.
    #[tokio::test]
    async fn an_idle_node_reports_its_interfaces_but_lists_them_rarely() {
        let leader = Arc::new(FakeLeader::default());
        let layer = Arc::new(RecordingLayer::new(lan()));
        let mut task = HolderTask::new(
            HolderSettings::new(NodeId("n1".into())),
            Arc::clone(&leader),
            Arc::clone(&layer),
        );
        task.round().await;
        task.round().await;
        task.round().await;
        let reports = leader.reports.lock().unwrap().clone();
        assert_eq!(reports.len(), 3);
        for report in &reports {
            assert_eq!(
                report.interfaces,
                vec![crate::address::types::AddressNetworkOnInterface {
                    address: "192.168.1.11".parse().unwrap(),
                    prefix: 24,
                }]
            );
        }
        assert_eq!(layer.interface_reads(), 1, "three idle rounds, one `ip`");
    }

    #[tokio::test]
    async fn a_conflicting_device_makes_the_node_give_the_grant_back() {
        let leader = granted_to("n1");
        let layer = Arc::new(RecordingLayer::new(lan()));
        layer.set_conflict(front().address, "aa:bb:cc:dd:ee:ff");
        let mut task = HolderTask::new(
            HolderSettings::new(NodeId("n1".into())),
            Arc::clone(&leader),
            Arc::clone(&layer),
        );
        task.round().await;
        assert!(!layer.is_present(front().address));
        let state = leader.state.lock().unwrap();
        let record = &state.records[&"front".parse::<AddressName>().unwrap()];
        assert_eq!(record.holder, None);
        assert_eq!(record.conflict.as_ref().unwrap().mac, "aa:bb:cc:dd:ee:ff");
    }

    #[tokio::test]
    async fn a_node_that_does_not_hold_an_address_removes_it_from_its_interface() {
        // Left behind by a Bun that crashed while holding it.
        let leader = granted_to("n2");
        let layer = Arc::new(RecordingLayer::new(lan()));
        layer
            .add(&front(), "eth0", Duration::from_secs(60))
            .unwrap();
        let mut task = HolderTask::new(
            HolderSettings::new(NodeId("n1".into())),
            Arc::clone(&leader),
            Arc::clone(&layer),
        );
        task.round().await;
        assert!(!layer.is_present(front().address));
    }

    #[tokio::test]
    async fn the_holder_puts_back_an_address_something_else_removed() {
        let leader = granted_to("n1");
        let layer = Arc::new(RecordingLayer::new(lan()));
        let mut task = HolderTask::new(
            HolderSettings::new(NodeId("n1".into())),
            Arc::clone(&leader),
            Arc::clone(&layer),
        );
        task.round().await;
        // networkd reconfigures the link and drops the address.
        layer.remove(&front(), "eth0").unwrap();
        task.round().await;
        assert!(layer.is_present(front().address));
    }

    #[tokio::test]
    async fn a_holder_the_leader_stops_answering_drops_the_address_when_its_lease_ends() {
        let leader = granted_to("n1");
        let layer = Arc::new(RecordingLayer::new(lan()));
        let mut task = HolderTask::new(
            HolderSettings::new(NodeId("n1".into())),
            Arc::clone(&leader),
            Arc::clone(&layer),
        );
        task.round().await;
        assert!(layer.is_present(front().address));
        leader
            .silent
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // Lease ends five seconds after the last answered renewal was sent.
        tokio::time::sleep(crate::address::LEASE).await;
        task.round().await;
        assert!(!layer.is_present(front().address));
        assert!(task.holding().is_empty());
    }

    #[tokio::test]
    async fn an_unhealthy_ingress_gives_the_address_up_and_reports_why() {
        let leader = granted_to("n1");
        let layer = Arc::new(RecordingLayer::new(lan()));
        let unready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut settings = HolderSettings::new(NodeId("n1".into()));
        let flag = Arc::clone(&unready);
        settings.unready = Arc::new(move || {
            flag.load(std::sync::atomic::Ordering::SeqCst)
                .then(|| "listener on :443 not bound".to_string())
        });
        let mut task = HolderTask::new(settings, Arc::clone(&leader), Arc::clone(&layer));
        task.round().await;
        assert!(layer.is_present(front().address));
        unready.store(true, std::sync::atomic::Ordering::SeqCst);
        task.round().await;
        assert!(!layer.is_present(front().address));
        let state = leader.state.lock().unwrap();
        let record = &state.records[&"front".parse::<AddressName>().unwrap()];
        assert_eq!(record.holder, None);
        assert!(matches!(
            record.last_move.as_ref().unwrap().reason,
            Some(ReleaseReason::Unhealthy { .. })
        ));
        assert_eq!(
            leader
                .reports
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .unready
                .as_deref(),
            Some("listener on :443 not bound")
        );
    }

    #[tokio::test]
    async fn a_leaving_node_hands_back_a_grant_it_gets_without_taking_it() {
        let leader = granted_to("n1");
        let layer = Arc::new(RecordingLayer::new(lan()));
        let mut task = HolderTask::new(
            HolderSettings::new(NodeId("n1".into())),
            Arc::clone(&leader),
            Arc::clone(&layer),
        );
        // It's already leaving when the grant reaches it.
        task.leave_all(ReleaseReason::Stopping).await;
        task.round().await;
        assert!(layer.calls().is_empty(), "{:?}", layer.calls());
        let state = leader.state.lock().unwrap();
        let record = &state.records[&"front".parse::<AddressName>().unwrap()];
        assert_eq!(record.holder, None);
        assert_eq!(
            record.last_move.as_ref().unwrap().reason,
            Some(ReleaseReason::Stopping)
        );
    }

    fn holder_of(leader: &FakeLeader) -> Option<NodeId> {
        leader.state.lock().unwrap().records[&"front".parse::<AddressName>().unwrap()]
            .holder
            .clone()
    }

    /// A removal that fails isn't a release: the council would grant the
    /// address on while this node still answers for it. The release waits
    /// until the removal works or the kernel's lifetime has run out.
    #[tokio::test]
    async fn a_failed_removal_holds_the_release_until_the_lifetime_runs_out() {
        let leader = granted_to("n1");
        let layer = Arc::new(RecordingLayer::new(lan()));
        let mut task = HolderTask::new(
            HolderSettings::new(NodeId("n1".into())),
            Arc::clone(&leader),
            Arc::clone(&layer),
        );
        task.round().await;
        assert!(layer.is_present(front().address));
        layer.fail_removes(true);
        task.leave_all(ReleaseReason::Stopping).await;
        assert_eq!(holder_of(&leader), Some(NodeId("n1".into())));
        task.round().await;
        assert_eq!(holder_of(&leader), Some(NodeId("n1".into())));
        // Past the lease, the kernel has dropped it: now it's a release.
        tokio::time::sleep(crate::address::LEASE).await;
        assert!(!layer.is_present(front().address));
        task.round().await;
        assert_eq!(holder_of(&leader), None);
    }

    /// A node's own `/32` that matches a declared address (a WireGuard
    /// address, say) is never swept: only an address Bun added is.
    #[tokio::test]
    async fn the_sweep_leaves_an_address_of_the_nodes_own_alone() {
        let leader = granted_to("n2");
        let mut interfaces = lan();
        interfaces.push(InterfaceAddress {
            interface: "wg0".into(),
            address: front().address,
            prefix: 32,
            managed: false,
        });
        let layer = Arc::new(RecordingLayer::new(interfaces));
        let mut task = HolderTask::new(
            HolderSettings::new(NodeId("n1".into())),
            Arc::clone(&leader),
            Arc::clone(&layer),
        );
        task.round().await;
        task.round().await;
        assert!(
            !layer.calls().contains(&LayerCall::Remove(front().address)),
            "{:?}",
            layer.calls()
        );
        // And the node reports it, so the leader never grants it the
        // address it already has.
        let report = leader.reports.lock().unwrap().last().unwrap().clone();
        assert!(
            report
                .ineligible_for(&front())
                .is_some_and(|reason| reason.contains("own addresses")),
            "{report:?}"
        );
    }

    /// A probe that hangs doesn't hang the loop that keeps the leases: it
    /// gives up after the layer timeout and hands the grant back.
    #[tokio::test]
    async fn a_hung_probe_times_out_and_gives_the_grant_back() {
        let leader = granted_to("n1");
        let layer = Arc::new(RecordingLayer::new(lan()));
        layer.set_probe_delay(Duration::from_secs(3));
        let mut settings = HolderSettings::new(NodeId("n1".into()));
        settings.layer_timeout = Duration::from_millis(200);
        let mut task = HolderTask::new(settings, Arc::clone(&leader), Arc::clone(&layer));
        let started = Instant::now();
        task.round().await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(holder_of(&leader), None);
    }

    /// #2109: while a handover drains, the ingress ends kept-alive
    /// connections, so clients reconnect to the next holder; once the
    /// address is gone, the node keeps connections alive again.
    #[tokio::test]
    async fn a_handover_ends_kept_alive_connections_while_it_drains() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let leader = granted_to("n1");
        let layer = Arc::new(RecordingLayer::new(lan()));
        let drain = crate::sesame::connection::ConnectionDrain::new();
        // A client holding an idle keep-alive to the address, and nothing
        // in flight: the review found the drain then turned on and off with
        // no await between, and the connection never saw it.
        let (mut client, server) = tokio::io::duplex(4096);
        tokio::spawn(crate::sesame::connection::serve_http_connection_with_drain(
            server,
            axum::Router::new().route("/", axum::routing::get(|| async { "ok" })),
            crate::sesame::connection::ConnectionTimeouts::PRODUCTION,
            None,
            Some(drain.watch(front().address)),
            CancellationToken::new(),
        ));
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: front\r\n\r\n")
            .await
            .unwrap();
        let mut answer = [0u8; 512];
        assert!(client.read(&mut answer).await.unwrap() > 0);
        let mut settings = HolderSettings::new(NodeId("n1".into()));
        settings.drain = Duration::from_millis(200);
        settings.connection_drain = Some(drain.clone());
        let mut task = HolderTask::new(settings, Arc::clone(&leader), Arc::clone(&layer));
        task.round().await;
        assert_eq!(drain.drains_started(front().address), 0);
        task.leave_all(ReleaseReason::Stopping).await;
        assert_eq!(drain.drains_started(front().address), 1);
        let mut rest = Vec::new();
        let closed = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut rest))
            .await
            .expect("the idle keep-alive outlived the handover");
        assert!(closed.is_ok());
    }

    /// #2109: an agent loop wedged in one turn has stopped following the
    /// cluster, which the node reports as a stall. A turn within the limit,
    /// or no turn at all, isn't one.
    #[test]
    fn a_turn_stuck_past_the_limit_counts_as_a_stall() {
        let heartbeat = Arc::new(crate::bun::loop_watchdog::LoopHeartbeat::new());
        let check = stalled_loop_check(Arc::clone(&heartbeat), Duration::from_millis(50));
        assert_eq!(check(), None, "unready with no turn in progress");
        heartbeat.begin(crate::bun::loop_meter::LoopBranch::Command, Some("deploy"));
        assert_eq!(check(), None, "unready as soon as a turn began");
        std::thread::sleep(Duration::from_millis(80));
        let detail = check().expect("a stalled turn left the ingress ready");
        assert!(detail.contains("agent loop"), "{detail}");
        assert!(detail.contains("deploy"), "{detail}");
        heartbeat.finish();
        assert_eq!(check(), None, "still unready after the turn finished");
    }

    /// #2109 review: a stalled agent loop doesn't make the holder give its
    /// address up by itself, since its Wrapper still serves and it may be
    /// the only node that can hold it. It tells the leader, which moves the
    /// address if another node can take it.
    #[tokio::test]
    async fn a_holder_whose_agent_loop_stalls_reports_it_and_keeps_the_address() {
        let leader = granted_to("n1");
        let layer = Arc::new(RecordingLayer::new(lan()));
        let mut settings = HolderSettings::new(NodeId("n1".into()));
        settings.stalled = Arc::new(|| Some("the agent loop has been stuck for 12 s".into()));
        let mut task = HolderTask::new(settings, Arc::clone(&leader), Arc::clone(&layer));
        task.round().await;
        task.round().await;
        let report = last_report(&leader);
        assert!(report.stalled.is_some(), "the stall wasn't reported");
        assert!(report.unready.is_none(), "a stall made the ingress unready");
        assert!(
            layer.is_present(front().address),
            "the holder gave the address up"
        );
        assert_eq!(holder_of(&leader), Some(NodeId("n1".into())));
    }

    /// The last report the fake leader heard.
    fn last_report(leader: &FakeLeader) -> HolderReport {
        leader.reports.lock().unwrap().last().cloned().unwrap()
    }

    /// #2109: a node that doesn't hold an address probes it every so often
    /// and reports every hardware address that answered, with its own, so
    /// the leader can tell the holder's answers from another device's. It
    /// never takes the address for it. The holder doesn't observe its own.
    #[tokio::test]
    async fn a_node_reports_who_answers_for_an_address_it_does_not_hold() {
        let leader = granted_to("n1");
        let layer = Arc::new(RecordingLayer::new(lan()));
        layer.set_answers(front().address, &["52:54:00:00:00:01", "AA:BB:CC:DD:EE:FF"]);
        layer.set_macs(&["52:54:00:00:00:02"]);
        let mut settings = HolderSettings::new(NodeId("n2".into()));
        settings.observe_every = Duration::from_millis(50);
        let mut task = HolderTask::new(settings, Arc::clone(&leader), Arc::clone(&layer));
        let deadline = Instant::now() + Duration::from_secs(5);
        let report = loop {
            task.round().await;
            let report = last_report(&leader);
            if !report.observed.is_empty() {
                break report;
            }
            assert!(Instant::now() < deadline, "no observation reported");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(report.macs, ["52:54:00:00:00:02"]);
        let seen = &report.observed[0];
        assert_eq!(seen.address, front().address);
        assert!(seen.probed);
        assert_eq!(
            seen.answered_by,
            ["52:54:00:00:00:01", "aa:bb:cc:dd:ee:ff"],
            "MACs aren't lowercased"
        );
        assert!(
            !layer
                .calls()
                .iter()
                .any(|call| matches!(call, LayerCall::Add(..))),
            "a non-holder added the address"
        );

        // The holder probes only when it takes the address.
        let holder_layer = Arc::new(RecordingLayer::new(lan()));
        holder_layer.set_macs(&["52:54:00:00:00:01"]);
        let mut settings = HolderSettings::new(NodeId("n1".into()));
        settings.observe_every = Duration::from_millis(50);
        let mut holder = HolderTask::new(settings, Arc::clone(&leader), holder_layer);
        for _ in 0..5 {
            holder.round().await;
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        holder.round().await;
        let report = last_report(&leader);
        assert!(report.observed.is_empty(), "{:?}", report.observed);
        assert_eq!(report.macs, ["52:54:00:00:00:01"]);
    }

    /// #2109 review: an observation is stamped before its probe and HTTP
    /// check, not after them, so a check that took seconds isn't dated
    /// after a move it ran before.
    #[tokio::test]
    async fn an_observation_is_stamped_before_its_probe() {
        let leader = granted_to("n1");
        let layer = Arc::new(RecordingLayer::new(lan()));
        layer.set_probe_delay(Duration::from_millis(600));
        let mut settings = HolderSettings::new(NodeId("n2".into()));
        settings.observe_every = Duration::from_millis(50);
        let mut task = HolderTask::new(settings, Arc::clone(&leader), Arc::clone(&layer));
        let before = now_unix_ms();
        let deadline = Instant::now() + Duration::from_secs(5);
        let report = loop {
            task.round().await;
            let report = last_report(&leader);
            if !report.observed.is_empty() {
                break report;
            }
            assert!(Instant::now() < deadline, "no observation reported");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let stamped = report.observed[0].at_unix_ms;
        assert!(
            stamped < before + 400,
            "stamped {} ms after the round began, after its 600 ms probe",
            stamped - before
        );
    }

    /// #2109: the reachability check counts any HTTP answer, a 404 for an
    /// unknown host among them, and names why there was none.
    #[tokio::test]
    async fn the_reachability_check_counts_any_http_answer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0u8; 1024];
                let _ = socket.read(&mut request).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                    .await;
            }
        });
        let local: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(
            ingress_unreachable(local, port, Duration::from_secs(5)).await,
            None
        );
        // Port 1 refuses at once: a port from `bind(0)`, once dropped, can be
        // handed to another process that answers (#1844, #3030).
        let closed = crate::refused_address::refused_address().port();
        assert!(
            ingress_unreachable(local, closed, Duration::from_secs(5))
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_handover_drains_removes_and_releases_before_returning() {
        let leader = granted_to("n1");
        let layer = Arc::new(RecordingLayer::new(lan()));
        let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let mut settings = HolderSettings::new(NodeId("n1".into()));
        let count = Arc::clone(&in_flight);
        settings.in_flight = Arc::new(move || count.load(std::sync::atomic::Ordering::SeqCst));
        settings.drain = Duration::from_millis(300);
        let mut task = HolderTask::new(settings, Arc::clone(&leader), Arc::clone(&layer));
        task.round().await;
        let started = Instant::now();
        task.leave_all(ReleaseReason::Stopping).await;
        // It waited for the request in flight, up to the drain.
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(!layer.is_present(front().address));
        let holder = leader.state.lock().unwrap().records[&"front".parse::<AddressName>().unwrap()]
            .holder
            .clone();
        assert_eq!(holder, None);
        // Leaving, it reports unready and takes nothing new.
        task.round().await;
        assert!(
            leader
                .reports
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .unready
                .is_some()
        );
        // An upgrade that failed before its exec: the node may hold again.
        task.resume();
        task.round().await;
        assert!(
            leader
                .reports
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .unready
                .is_none()
        );
    }
}
