//! Node directory built from gossip directory extensions (Phase 12b.2).
//!
//! Every node advertises its control-plane endpoints (API, reporting) and
//! relays the highest-term leader hint it has seen on each gossip datagram.
//! The [`MustardNode`](super::protocol::MustardNode) folds those extensions
//! into a `NodeDirectory` and publishes it on a `watch` channel, giving
//! every node — voter or not — a route to the current leader. This is what
//! lets a cluster grow past the Raft council: Raft metrics only tell voters
//! who leads; the gossip directory tells everyone.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use crate::council::types::RecoveryClaim;
use crate::meat::NodeId;

use crate::meat::job_capability::JobCapabilities;

use super::message::{DirectoryExtension, LeaderHint};

/// A node's advertised control-plane endpoints, learned via gossip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeEndpoints {
    /// The node's HTTP API endpoint.
    pub api_address: SocketAddr,
    /// The node's reporting-tree endpoint.
    pub reporting_address: SocketAddr,
}

/// How long a leader hint stays adopted without being heard fresh (#2406).
///
/// The leader stamps its own hint on every datagram with an age of zero, and
/// every relay passes the best hint on with how long ago it was last heard
/// fresh, so a node on the far side of a large cluster still hears the real
/// leader's hint a few seconds old. A hint nobody re-advertises, such as a
/// forged one with term `u64::MAX`, ages on every relay and is dropped once
/// it's older than this, everywhere. A minute is ten times what a hint takes
/// to cross a 10,000-node cluster, and a leaderless council past it really
/// has no leader to route to.
pub const LEADER_HINT_EXPIRY: Duration = Duration::from_secs(60);

/// The gossip-learned control-plane directory: per-node endpoints plus the
/// best (highest-term) leader hint observed so far.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NodeDirectory {
    /// Advertised endpoints per node.
    pub endpoints: HashMap<NodeId, NodeEndpoints>,
    /// Placement labels per node, learned from gossip. This is what makes
    /// label filtering and zone-aware council selection live for remote
    /// members — a `MembershipUpdate` never carried them (CP7).
    pub labels: HashMap<NodeId, BTreeMap<String, String>>,
    /// Nodes advertising sustained disk pressure (12b.2 T3). A voter only sees
    /// its own disk locally, so it advertises this bit over gossip; the leader
    /// reads the set here to learn which OTHER voters must resign and be
    /// replaced. A node drops out of the set the moment it re-advertises a
    /// healthy disk.
    pub disk_pressured: HashSet<NodeId>,
    /// Each node's advertised recovery epoch and recovery id (#424, #694);
    /// `None` for a node that holds no epoch yet. The id is `None` at epoch
    /// 0, which no recovery started.
    pub recovery_claims: HashMap<NodeId, Option<RecoveryClaim>>,
    /// The kinds of job each node says it runs (#788). A node that
    /// advertises no summary has no entry: the leader treats it as one that
    /// might run anything, never as one that runs nothing.
    pub jobs: HashMap<NodeId, JobCapabilities>,
    /// Whether each node's `[ingress]` is enabled, as it says itself. A node
    /// nobody has heard it from has no entry, and might serve ingress.
    pub ingress: HashMap<NodeId, bool>,
    /// Best known leader: newest recovery epoch first, then highest term.
    pub leader: Option<LeaderHint>,
    /// When [`leader`](Self::leader) was last heard fresh: the moment its
    /// leader stamped it, as far as the relays' ages tell. `None` for a hint
    /// set directly rather than observed, which never expires.
    pub leader_heard: Option<Instant>,
    /// The newest recovery epoch this node knows of, from its own recovery
    /// fence (#1997). A recovery starts a fresh term line, so a hint from an
    /// older epoch names a council that recovery replaced, however high its
    /// term: the directory neither adopts one nor keeps one.
    pub recovery_floor: u64,
    /// The recovery epoch this node's own Raft term belongs to, from its
    /// fence. Equal to the floor on a serving member; below it on a node a
    /// recovery has fenced, whose term is from the replaced council's line.
    pub local_recovery_epoch: u64,
}

impl NodeDirectory {
    /// Fold one received extension in. Returns `true` if the directory
    /// changed (callers republish the watch only on change).
    pub fn observe(&mut self, extension: &DirectoryExtension) -> bool {
        self.observe_at(extension, Instant::now())
    }

    /// [`observe`](Self::observe) at `now`.
    pub fn observe_at(&mut self, extension: &DirectoryExtension, now: Instant) -> bool {
        let endpoints = NodeEndpoints {
            api_address: extension.api_address,
            reporting_address: extension.reporting_address,
        };
        let mut changed = match self.endpoints.get(&extension.node_id) {
            Some(existing) if *existing == endpoints => false,
            _ => {
                self.endpoints.insert(extension.node_id.clone(), endpoints);
                true
            }
        };
        // Labels change rarely, but a re-labelled node must propagate. We
        // compare against the stored set so identical extensions don't
        // churn the watch.
        changed |= match self.labels.get(&extension.node_id) {
            Some(existing) if *existing == extension.labels => false,
            _ => {
                self.labels
                    .insert(extension.node_id.clone(), extension.labels.clone());
                true
            }
        };
        // Disk pressure is a live, per-tick bit: add on set, remove on clear,
        // reporting a change only when the membership of the set flips.
        let was_pressured = self.disk_pressured.contains(&extension.node_id);
        if extension.disk_pressured && !was_pressured {
            self.disk_pressured.insert(extension.node_id.clone());
            changed = true;
        } else if !extension.disk_pressured && was_pressured {
            self.disk_pressured.remove(&extension.node_id);
            changed = true;
        }
        // A node that stops advertising its job summary is unknown again,
        // never still capable of what it last said.
        changed |= match extension.jobs {
            Some(jobs) => self.jobs.insert(extension.node_id.clone(), jobs) != Some(jobs),
            None => self.jobs.remove(&extension.node_id).is_some(),
        };
        let ingress = Some(extension.ingress);
        changed |= self
            .ingress
            .insert(extension.node_id.clone(), extension.ingress)
            != ingress;
        let claim = extension.recovery_epoch.map(|epoch| RecoveryClaim {
            epoch,
            id: extension.recovery_id,
        });
        changed |= self
            .recovery_claims
            .insert(extension.node_id.clone(), claim)
            != Some(claim);
        if let Some(hint) = &extension.leader {
            let age = Duration::from_millis(u64::from(extension.leader_age_ms));
            changed |= self.observe_hint_at(hint, age, now);
        }
        changed
    }

    /// Adopt `hint`, heard fresh just now, if it is newer than the current
    /// one (a newer recovery epoch, or a higher term in the same epoch), or
    /// the same epoch and term with different content (a leader
    /// re-advertising moved endpoints). Returns `true` if adopted.
    /// A hint from before [`recovery_floor`](Self::recovery_floor) is never
    /// adopted.
    pub fn observe_hint(&mut self, hint: &LeaderHint) -> bool {
        self.observe_hint_at(hint, Duration::ZERO, Instant::now())
    }

    /// [`observe_hint`](Self::observe_hint) for a hint last heard fresh
    /// `age` before `now`, as the relay that sent it says. The same hint
    /// heard fresher keeps the current one alive; one older than
    /// [`LEADER_HINT_EXPIRY`] is refused, and a current hint that old is
    /// dropped first, so a newer-looking hint nobody re-advertises can't
    /// outrank the real leader for ever (#2406). Returns `true` if the
    /// directory changed.
    pub fn observe_hint_at(&mut self, hint: &LeaderHint, age: Duration, now: Instant) -> bool {
        let expired = self.expire_leader(now);
        if hint.recovery_epoch < self.recovery_floor || age >= LEADER_HINT_EXPIRY {
            return expired;
        }
        let heard = now.checked_sub(age).unwrap_or(now);
        let order = |h: &LeaderHint| (h.recovery_epoch, h.term);
        match &self.leader {
            Some(current) if order(hint) < order(current) => expired,
            Some(current) if hint == current => {
                // The same hint, heard again: only its freshness moves.
                self.leader_heard = Some(self.leader_heard.map_or(heard, |at| at.max(heard)));
                expired
            }
            _ => {
                self.leader = Some(hint.clone());
                self.leader_heard = Some(heard);
                true
            }
        }
    }

    /// Drop the leader hint if it hasn't been heard fresh for
    /// [`LEADER_HINT_EXPIRY`]. Returns `true` if it was dropped.
    pub fn expire_leader(&mut self, now: Instant) -> bool {
        let stale = self
            .leader_heard
            .is_some_and(|heard| now.saturating_duration_since(heard) >= LEADER_HINT_EXPIRY);
        if stale {
            self.leader = None;
            self.leader_heard = None;
        }
        stale
    }

    /// How long ago the leader hint was last heard fresh, for a relay to
    /// stamp on the hint it passes on. Zero for a hint set directly.
    pub fn leader_age(&self, now: Instant) -> Duration {
        self.leader_heard
            .map_or(Duration::ZERO, |heard| now.saturating_duration_since(heard))
    }

    /// Raise [`recovery_floor`](Self::recovery_floor) to `floor`, the newest
    /// recovery epoch this node's fence knows, and drop a leader hint from
    /// before it. The floor never falls. Returns `true` if the directory
    /// changed.
    pub fn raise_recovery_floor(&mut self, floor: u64) -> bool {
        if floor <= self.recovery_floor {
            return false;
        }
        self.recovery_floor = floor;
        if self
            .leader
            .as_ref()
            .is_some_and(|hint| hint.recovery_epoch < floor)
        {
            self.leader = None;
            self.leader_heard = None;
        }
        true
    }

    /// Record the recovery epoch this node's own Raft term belongs to.
    /// Returns `true` if it changed.
    pub fn set_local_recovery_epoch(&mut self, epoch: u64) -> bool {
        let changed = self.local_recovery_epoch != epoch;
        self.local_recovery_epoch = epoch;
        changed
    }

    /// Resolve a node's API endpoint, preferring the address it advertised
    /// over gossip and falling back to `gossip_address` shifted by
    /// `gossip_to_api_offset` when no extension has arrived yet.
    ///
    /// The fallback exists only for the brief window before a peer's first
    /// directory extension lands. It must not be trusted long-term: a single
    /// host can run several nodes on distinct, independently chosen
    /// gossip/API ports, so one node's offset is not another's. Whatever
    /// address the rest of the control plane compares against and dials — the
    /// upgrade orchestrator most sharply — has to be this advertised one.
    pub fn api_address(
        &self,
        node_id: &NodeId,
        gossip_address: SocketAddr,
        gossip_to_api_offset: i32,
    ) -> SocketAddr {
        match self.endpoints.get(node_id) {
            Some(endpoints) => endpoints.api_address,
            None => SocketAddr::new(
                gossip_address.ip(),
                (gossip_address.port() as i32 + gossip_to_api_offset) as u16,
            ),
        }
    }

    /// Drop endpoint entries for reaped members. Returns `true` if any were
    /// removed. The leader hint is kept even if the leader was reaped — a
    /// higher-term hint from the next leader replaces it.
    pub fn prune(&mut self, reaped: &[NodeId]) -> bool {
        let before = self.endpoints.len();
        for node_id in reaped {
            self.endpoints.remove(node_id);
            self.labels.remove(node_id);
            self.disk_pressured.remove(node_id);
            self.recovery_claims.remove(node_id);
            self.jobs.remove(node_id);
            self.ingress.remove(node_id);
        }
        self.endpoints.len() != before
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn extension(node: &str, api: u16, leader: Option<LeaderHint>) -> DirectoryExtension {
        DirectoryExtension {
            node_id: NodeId::new(node),
            api_address: addr(api),
            reporting_address: addr(api + 1),
            leader,
            leader_age_ms: 0,
            labels: BTreeMap::new(),
            disk_pressured: false,
            recovery_epoch: None,
            recovery_id: None,
            jobs: None,
            ingress: true,
            hmac: [0u8; 32],
        }
    }

    fn extension_with_labels(node: &str, api: u16, labels: &[(&str, &str)]) -> DirectoryExtension {
        DirectoryExtension {
            node_id: NodeId::new(node),
            api_address: addr(api),
            reporting_address: addr(api + 1),
            leader: None,
            leader_age_ms: 0,
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            disk_pressured: false,
            recovery_epoch: None,
            recovery_id: None,
            jobs: None,
            ingress: true,
            hmac: [0u8; 32],
        }
    }

    fn extension_with_disk_pressure(node: &str, api: u16, pressured: bool) -> DirectoryExtension {
        DirectoryExtension {
            node_id: NodeId::new(node),
            api_address: addr(api),
            reporting_address: addr(api + 1),
            leader: None,
            leader_age_ms: 0,
            labels: BTreeMap::new(),
            disk_pressured: pressured,
            recovery_epoch: None,
            recovery_id: None,
            jobs: None,
            ingress: true,
            hmac: [0u8; 32],
        }
    }

    fn hint(node: &str, term: u64) -> LeaderHint {
        LeaderHint {
            node_id: NodeId::new(node),
            term,
            recovery_epoch: 0,
            api_address: addr(9117),
            reporting_address: addr(9445),
        }
    }

    #[test]
    fn observe_records_endpoints_and_reports_change() {
        let mut dir = NodeDirectory::default();
        assert!(dir.observe(&extension("n1", 9117, None)));
        assert_eq!(
            dir.endpoints.get(&NodeId::new("n1")).unwrap().api_address,
            addr(9117)
        );
        // Same content again: no change.
        assert!(!dir.observe(&extension("n1", 9117, None)));
        // Moved endpoint: change.
        assert!(dir.observe(&extension("n1", 9200, None)));
    }

    /// #2406: a forged hint with term `u64::MAX` outranked every real one
    /// for good. Unless its leader re-advertises it, it expires.
    #[test]
    fn an_unconfirmed_hint_expires_and_a_lower_one_takes_over() {
        let mut dir = NodeDirectory::default();
        let t0 = Instant::now();
        assert!(dir.observe_hint_at(&hint("attacker", u64::MAX), Duration::ZERO, t0));
        let real = hint("leader", 12);
        let soon = t0 + Duration::from_secs(1);
        assert!(!dir.observe_hint_at(&real, Duration::ZERO, soon));
        let later = t0 + LEADER_HINT_EXPIRY;
        assert!(dir.observe_hint_at(&real, Duration::ZERO, later));
        assert_eq!(dir.leader, Some(real));
    }

    /// The real leader's hint, heard fresh again and again through relays,
    /// never expires; a relayed copy older than the expiry is refused.
    #[test]
    fn a_hint_heard_fresh_again_stays_and_a_stale_copy_is_refused() {
        let mut dir = NodeDirectory::default();
        let t0 = Instant::now();
        let real = hint("leader", 3);
        dir.observe_hint_at(&real, Duration::from_secs(5), t0);
        for minute in 1..5 {
            let now = t0 + Duration::from_secs(50 * minute);
            dir.observe_hint_at(&real, Duration::from_secs(5), now);
            assert!(!dir.expire_leader(now));
        }
        let end = t0 + Duration::from_secs(400);
        assert!(dir.expire_leader(end));
        assert_eq!(dir.leader, None);
        assert!(!dir.observe_hint_at(&real, LEADER_HINT_EXPIRY, end));
        assert_eq!(dir.leader, None);
        assert!(dir.observe_hint_at(&real, Duration::from_secs(2), end));
        assert_eq!(dir.leader_age(end), Duration::from_secs(2));
    }

    #[test]
    fn higher_term_hint_replaces_lower() {
        let mut dir = NodeDirectory::default();
        assert!(dir.observe_hint(&hint("a", 3)));
        assert!(dir.observe_hint(&hint("b", 5)));
        assert_eq!(dir.leader.as_ref().unwrap().node_id, NodeId::new("b"));
    }

    #[test]
    fn stale_hint_is_ignored() {
        let mut dir = NodeDirectory::default();
        dir.observe_hint(&hint("b", 5));
        // A deposed leader's replayed hint loses on term.
        assert!(!dir.observe_hint(&hint("a", 3)));
        assert_eq!(dir.leader.as_ref().unwrap().node_id, NodeId::new("b"));
    }

    #[test]
    fn same_term_different_content_is_adopted() {
        let mut dir = NodeDirectory::default();
        dir.observe_hint(&hint("a", 3));
        let mut moved = hint("a", 3);
        moved.api_address = addr(9300);
        assert!(dir.observe_hint(&moved));
        assert_eq!(dir.leader.as_ref().unwrap().api_address, addr(9300));
        // Identical hint: no change (no watch churn).
        assert!(!dir.observe_hint(&moved));
    }

    #[test]
    fn prune_removes_reaped_members_but_keeps_the_hint() {
        let mut dir = NodeDirectory::default();
        dir.observe(&extension("n1", 9117, Some(hint("n1", 2))));
        dir.observe(&extension("n2", 9127, None));
        assert!(dir.prune(&[NodeId::new("n1")]));
        assert!(!dir.endpoints.contains_key(&NodeId::new("n1")));
        assert!(dir.endpoints.contains_key(&NodeId::new("n2")));
        // The hint survives until a higher-term one arrives.
        assert!(dir.leader.is_some());
        assert!(!dir.prune(&[NodeId::new("gone")]));
    }

    #[test]
    fn observe_records_labels_and_reports_change() {
        let mut dir = NodeDirectory::default();
        assert!(dir.observe(&extension_with_labels("n1", 9117, &[("zone", "us-east")])));
        assert_eq!(
            dir.labels.get(&NodeId::new("n1")).unwrap().get("zone"),
            Some(&"us-east".to_string())
        );
        // Same labels again: no change.
        assert!(!dir.observe(&extension_with_labels("n1", 9117, &[("zone", "us-east")])));
        // Re-labelled node: change.
        assert!(dir.observe(&extension_with_labels("n1", 9117, &[("zone", "us-west")])));
    }

    #[test]
    fn prune_drops_reaped_node_labels() {
        let mut dir = NodeDirectory::default();
        dir.observe(&extension_with_labels("n1", 9117, &[("zone", "us-east")]));
        dir.prune(&[NodeId::new("n1")]);
        assert!(!dir.labels.contains_key(&NodeId::new("n1")));
    }

    fn extension_with_jobs(node: &str, jobs: Option<JobCapabilities>) -> DirectoryExtension {
        DirectoryExtension {
            jobs,
            ..extension(node, 9117, None)
        }
    }

    fn isolated_jobs() -> JobCapabilities {
        JobCapabilities {
            host: true,
            host_limits: false,
            containers: false,
            singleton_images: true,
            singleton_image_limits: true,
            encrypted_env: true,
            network_policy: false,
            mount_isolation: true,
            binaries: true,
        }
    }

    /// #788: the leader reads each node's job summary from here, and a node
    /// whose configuration changes must be republished.
    #[test]
    fn observe_records_job_capabilities_and_reports_change() {
        let mut dir = NodeDirectory::default();
        let isolated = isolated_jobs();
        assert!(dir.observe(&extension_with_jobs("n1", Some(isolated))));
        assert_eq!(dir.jobs.get(&NodeId::new("n1")), Some(&isolated));
        assert!(!dir.observe(&extension_with_jobs("n1", Some(isolated))));

        let open = JobCapabilities {
            mount_isolation: false,
            ..isolated
        };
        assert!(dir.observe(&extension_with_jobs("n1", Some(open))));
        assert_eq!(dir.jobs.get(&NodeId::new("n1")), Some(&open));

        // A node that stops saying is unknown again, not still capable.
        assert!(dir.observe(&extension_with_jobs("n1", None)));
        assert!(!dir.jobs.contains_key(&NodeId::new("n1")));
    }

    #[test]
    fn prune_drops_reaped_node_job_capabilities() {
        let mut dir = NodeDirectory::default();
        dir.observe(&extension_with_jobs("n1", Some(isolated_jobs())));
        dir.prune(&[NodeId::new("n1")]);
        assert!(!dir.jobs.contains_key(&NodeId::new("n1")));
    }

    #[test]
    fn observe_tracks_disk_pressure_set_and_clear() {
        let mut dir = NodeDirectory::default();
        // Advertising pressure adds the node and reports a change.
        assert!(dir.observe(&extension_with_disk_pressure("n1", 9117, true)));
        assert!(dir.disk_pressured.contains(&NodeId::new("n1")));
        // Same pressured state again: no change.
        assert!(!dir.observe(&extension_with_disk_pressure("n1", 9117, true)));
        // Recovering clears it and reports a change.
        assert!(dir.observe(&extension_with_disk_pressure("n1", 9117, false)));
        assert!(!dir.disk_pressured.contains(&NodeId::new("n1")));
    }

    #[test]
    fn api_address_prefers_advertised_over_offset() {
        // The peer advertised its API endpoint on port 9200, but its gossip
        // address is on 7777 and the LOCAL node's offset would derive 7780.
        // The advertised address must win — this is exactly the gossip-vs-API
        // conflation that broke the cluster upgrade: a per-node offset is not
        // a peer's offset, and the orchestrator dials the advertised port.
        let mut dir = NodeDirectory::default();
        dir.observe(&extension("n1", 9200, None));
        let gossip = SocketAddr::from(([127, 0, 0, 1], 7777));
        assert_eq!(
            dir.api_address(&NodeId::new("n1"), gossip, 3),
            addr(9200),
            "advertised API address must be preferred over the local offset"
        );
    }

    #[test]
    fn api_address_falls_back_to_offset_before_extension_arrives() {
        // No extension for this node yet: the offset fallback bridges the
        // gap until the first directory extension lands.
        let dir = NodeDirectory::default();
        let gossip = SocketAddr::from(([127, 0, 0, 1], 7777));
        assert_eq!(dir.api_address(&NodeId::new("n1"), gossip, 3), addr(7780));
    }

    #[test]
    fn prune_drops_reaped_disk_pressure() {
        let mut dir = NodeDirectory::default();
        dir.observe(&extension_with_disk_pressure("n1", 9117, true));
        dir.prune(&[NodeId::new("n1")]);
        assert!(!dir.disk_pressured.contains(&NodeId::new("n1")));
    }

    /// #424: a recovered council restarts its term line, so the replaced
    /// council's last hint carries a higher term. Epoch must outrank term, or
    /// every node keeps following the fenced old leader.
    #[test]
    fn a_recovered_leader_outranks_a_stale_higher_term_hint() {
        let mut dir = NodeDirectory::default();
        let mut stale = hint("old-leader", 40);
        stale.recovery_epoch = 0;
        let mut recovered = hint("survivor", 2);
        recovered.recovery_epoch = 1;

        assert!(dir.observe_hint(&stale));
        assert!(dir.observe_hint(&recovered));
        assert_eq!(
            dir.leader.as_ref().unwrap().node_id,
            NodeId::new("survivor")
        );
        // The stale hint, relayed again, loses.
        assert!(!dir.observe_hint(&stale));
        assert_eq!(
            dir.leader.as_ref().unwrap().node_id,
            NodeId::new("survivor")
        );
    }

    /// #1997: once this node's fence knows a recovery epoch, a hint from an
    /// older one names the replaced council. Its term means nothing against
    /// the new term line, so it must not be adopted, and one adopted before
    /// the floor rose must go.
    #[test]
    fn a_hint_from_before_the_recovery_floor_is_dropped_and_never_adopted() {
        let mut dir = NodeDirectory::default();
        let mut stale = hint("old-leader", 9);
        stale.recovery_epoch = 0;
        assert!(dir.observe_hint(&stale));

        assert!(dir.raise_recovery_floor(1));
        assert_eq!(dir.leader, None, "the stale hint outlived the recovery");
        assert!(!dir.observe_hint(&stale), "a stale hint was adopted again");
        assert_eq!(dir.leader, None);

        let mut recovered = hint("survivor", 3);
        recovered.recovery_epoch = 1;
        assert!(dir.observe_hint(&recovered));
        // The floor never falls, and raising it to where it is changes nothing.
        assert!(!dir.raise_recovery_floor(0));
        assert!(!dir.raise_recovery_floor(1));
        assert_eq!(dir.leader, Some(recovered));
    }

    #[test]
    fn observe_records_each_nodes_recovery_epoch_and_prune_drops_it() {
        let mut dir = NodeDirectory::default();
        let mut claimed = extension("n1", 9117, None);
        claimed.recovery_epoch = Some(1);
        claimed.recovery_id = Some(crate::council::types::RecoveryId(7));
        assert!(dir.observe(&claimed));
        assert!(dir.observe(&extension("n2", 9127, None)));
        assert_eq!(
            dir.recovery_claims.get(&NodeId::new("n1")),
            Some(&Some(RecoveryClaim {
                epoch: 1,
                id: Some(crate::council::types::RecoveryId(7))
            }))
        );
        assert_eq!(dir.recovery_claims.get(&NodeId::new("n2")), Some(&None));
        // The same advertisement again changes nothing.
        assert!(!dir.observe(&claimed));
        // A different recovery of the same epoch is news.
        claimed.recovery_id = Some(crate::council::types::RecoveryId(8));
        assert!(dir.observe(&claimed));

        dir.prune(&[NodeId::new("n1")]);
        assert!(!dir.recovery_claims.contains_key(&NodeId::new("n1")));
    }
}
