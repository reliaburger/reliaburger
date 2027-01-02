/// Cluster membership table.
///
/// Every node maintains a local copy of the membership table, updated
/// via piggybacked gossip updates. The table tracks each node's state,
/// incarnation number, address, labels, and role (council/leader).
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::meat::{NodeId, NodeLabels};

use super::message::MembershipUpdate;
use super::state::{self, NodeState};

/// The live council voter set and leader, by gossip node name, derived from
/// Raft metrics by the cluster runtime and fed into the gossip table so the
/// `is_council`/`is_leader` flags reflect reality. Empty (the default) on a
/// single-node/no-council process, where the flags stay `false`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CouncilRoles {
    /// Node names that are current Raft voters.
    pub council: std::collections::HashSet<NodeId>,
    /// Node name of the current Raft leader, if any.
    pub leader: Option<NodeId>,
}

/// Per-node resource summary piggybacked on gossip.
/// Approximately 64 bytes serialised.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceSummary {
    pub cpu_capacity_millicores: u32,
    pub cpu_used_millicores: u32,
    pub memory_capacity_mb: u32,
    pub memory_used_mb: u32,
    pub gpu_count: u8,
    pub gpu_used: u8,
    pub running_app_count: u16,
    pub running_job_count: u16,
}

/// Full membership record for a single node.
#[derive(Debug, Clone)]
pub struct NodeMembership {
    pub node_id: NodeId,
    pub address: SocketAddr,
    pub state: NodeState,
    pub incarnation: u64,
    /// When the node was first seen alive.
    pub first_seen: Instant,
    /// Last time we received a direct or indirect ACK from this node.
    pub last_ack: Instant,
    /// When the node last changed state (used for reap timing).
    pub state_changed: Instant,
    /// Resource summary, updated via gossip piggyback.
    pub resources: Option<ResourceSummary>,
    /// Node labels (zone, region, etc.). Only the node's own datagrams carry
    /// them, so they're unheard for a member known only by another's word.
    pub labels: NodeLabels,
    /// Whether this node is a council member.
    pub is_council: bool,
    /// Whether this node is the current Raft leader.
    pub is_leader: bool,
}

/// The local membership table maintained by each Mustard node.
///
/// Stores all known nodes and their states. Provides methods for
/// applying updates, querying alive members, and selecting probe
/// targets.
pub struct MembershipTable {
    members: HashMap<NodeId, NodeMembership>,
    /// Bumped by every change to what a roster shows, so a publisher can
    /// skip rebuilding one when nothing changed (#2439).
    version: u64,
    /// Bumped by every change to what a snapshot (the active members)
    /// shows. A change only to a down member moves `version` alone (#1413).
    active_version: u64,
}

impl MembershipTable {
    /// Create an empty membership table.
    pub fn new() -> Self {
        Self {
            members: HashMap::new(),
            version: 0,
            active_version: 0,
        }
    }

    /// A counter that rises with every change to what [`Self::snapshot`] or
    /// [`Self::roster`] would show: a member's state, incarnation, address,
    /// labels or council flags, or a member added or removed. Equal versions
    /// mean equal snapshots, so a publisher compares this instead of
    /// rebuilding and sorting a snapshot per received datagram. It may rise
    /// without a visible change ([`Self::get_mut`] bumps it whatever the
    /// caller does), never the other way round.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// As [`Self::version`], for what [`Self::snapshot`] shows: it rises
    /// only when an active (not down) member changes, or one becomes or
    /// stops being active. Equal active versions mean equal snapshots.
    pub fn active_version(&self) -> u64 {
        self.active_version
    }

    /// Record a change that a snapshot shows (and so the roster too).
    fn touch(&mut self) {
        self.version = self.version.wrapping_add(1);
        self.active_version = self.active_version.wrapping_add(1);
    }

    /// Record a change to a member that was `was_active` and is now
    /// `is_active`: only the roster sees it if both are false.
    fn touch_member(&mut self, was_active: bool, is_active: bool) {
        if was_active || is_active {
            self.touch();
        } else {
            self.version = self.version.wrapping_add(1);
        }
    }

    /// Add or update a node in the membership table.
    ///
    /// If the node already exists, the update is applied using SWIM's
    /// incarnation-based conflict resolution. Returns `true` if the
    /// membership state actually changed (useful for deciding whether
    /// to re-disseminate).
    pub fn apply_update(&mut self, update: &MembershipUpdate, now: Instant) -> bool {
        if let Some(existing) = self.members.get_mut(&update.node_id) {
            let old_state = existing.state;
            let old_incarnation = existing.incarnation;

            let (new_state, new_incarnation) = state::resolve_conflict(
                existing.state,
                existing.incarnation,
                update.state,
                update.incarnation,
            );

            // Only the node raises its own incarnation, so an Alive at a
            // strictly higher one is its own newer word about itself, address
            // included (#2475). A Suspect or Dead carries the accuser's view
            // of the address, and an equal incarnation could be a replay
            // (#696), so neither moves it.
            let moved = update.state == NodeState::Alive
                && update.incarnation > old_incarnation
                && update.address != existing.address;
            if moved {
                existing.address = update.address;
            }
            let changed = if new_state != old_state || new_incarnation != old_incarnation {
                if new_state != old_state {
                    existing.state_changed = now;
                }
                existing.state = new_state;
                existing.incarnation = new_incarnation;
                if new_state == NodeState::Alive {
                    existing.last_ack = now;
                }
                true
            } else {
                moved
            };
            if changed {
                self.touch_member(!old_state.is_down(), !new_state.is_down());
            }
            changed
        } else {
            // New node — only add if it's alive (don't add dead nodes we've never seen)
            if update.state == NodeState::Alive {
                self.members.insert(
                    update.node_id.clone(),
                    NodeMembership {
                        node_id: update.node_id.clone(),
                        address: update.address,
                        state: NodeState::Alive,
                        incarnation: update.incarnation,
                        first_seen: now,
                        last_ack: now,
                        state_changed: now,
                        resources: None,
                        // Another node's word, which carries no labels.
                        labels: NodeLabels::Unheard,
                        is_council: false,
                        is_leader: false,
                    },
                );
                self.touch();
                true
            } else {
                false
            }
        }
    }

    /// Register a node with a known address.
    ///
    /// Used when a node joins via a direct connection (seed node, or
    /// PING received from a new peer). If the node already exists,
    /// updates its address only. Returns `true` if this was a
    /// previously unknown node.
    pub fn add_node(
        &mut self,
        node_id: NodeId,
        address: SocketAddr,
        incarnation: u64,
        labels: impl Into<NodeLabels>,
        now: Instant,
    ) -> bool {
        use std::collections::hash_map::Entry;
        match self.members.entry(node_id.clone()) {
            Entry::Occupied(mut entry) => {
                let m = entry.get_mut();
                // Left is terminal — a returning node must wait for the
                // cleanup timeout to reap the old entry before rejoining.
                if m.state == NodeState::Left {
                    return false;
                }
                let was_active = !m.state.is_down();
                let mut changed = m.address != address;
                m.address = address;
                if incarnation > m.incarnation {
                    m.incarnation = incarnation;
                    if m.state != NodeState::Alive {
                        m.state_changed = now;
                    }
                    m.state = NodeState::Alive;
                    changed = true;
                }
                m.last_ack = now;
                let is_active = !m.state.is_down();
                if changed {
                    self.touch_member(was_active, is_active);
                }
                false
            }
            Entry::Vacant(entry) => {
                entry.insert(NodeMembership {
                    node_id,
                    address,
                    state: NodeState::Alive,
                    incarnation,
                    first_seen: now,
                    last_ack: now,
                    state_changed: now,
                    resources: None,
                    labels: labels.into(),
                    is_council: false,
                    is_leader: false,
                });
                self.touch();
                true
            }
        }
    }

    /// Mark a node as Suspect.
    ///
    /// Returns `true` if the state changed (was Alive before).
    pub fn suspect(&mut self, node_id: &NodeId) -> bool {
        if let Some(member) = self.members.get_mut(node_id)
            && member.state == NodeState::Alive
        {
            member.state = NodeState::Suspect;
            member.state_changed = Instant::now();
            self.touch();
            return true;
        }
        false
    }

    /// Mark a node as Dead.
    ///
    /// Returns `true` if the state changed.
    pub fn declare_dead(&mut self, node_id: &NodeId) -> bool {
        if let Some(member) = self.members.get_mut(node_id)
            && !member.state.is_down()
        {
            member.state = NodeState::Dead;
            member.state_changed = Instant::now();
            self.touch();
            return true;
        }
        false
    }

    /// Remove all Dead and Left nodes from the table unconditionally.
    pub fn reap_dead(&mut self) {
        let before = self.members.len();
        self.members.retain(|_, m| !m.state.is_down());
        if self.members.len() != before {
            self.touch_member(false, false);
        }
    }

    /// Remove Dead and Left nodes that have been down for longer than `timeout`.
    ///
    /// Called each probe cycle to prevent the table from growing without
    /// bound. Only removes nodes that have been in a terminal state long
    /// enough for all cluster members to have learned about the departure
    /// via gossip dissemination.
    ///
    /// Returns each reaped node with the incarnation it was reaped at, which
    /// the caller keeps as a tombstone (#2474).
    pub fn reap_expired_dead(
        &mut self,
        timeout: std::time::Duration,
        now: Instant,
    ) -> Vec<(NodeId, u64)> {
        let mut reaped = Vec::new();
        self.members.retain(|id, m| {
            if m.state.is_down() && now.duration_since(m.state_changed) > timeout {
                reaped.push((id.clone(), m.incarnation));
                false
            } else {
                true
            }
        });
        if !reaped.is_empty() {
            self.touch_member(false, false);
        }
        reaped
    }

    /// Get a node's membership record.
    pub fn get(&self, node_id: &NodeId) -> Option<&NodeMembership> {
        self.members.get(node_id)
    }

    /// Get a mutable reference to a node's membership record. Counts as a
    /// change to the [`version`](Self::version) whatever the caller does
    /// with it, so a hot path uses a narrower method instead
    /// ([`Self::set_labels`], [`Self::acknowledge`]).
    pub fn get_mut(&mut self, node_id: &NodeId) -> Option<&mut NodeMembership> {
        if self.members.contains_key(node_id) {
            self.touch();
        }
        self.members.get_mut(node_id)
    }

    /// Record the labels a member says it has; an empty set is an answer too.
    /// Returns `true` if they changed, or were unheard until now.
    pub fn set_labels(&mut self, node_id: &NodeId, labels: &BTreeMap<String, String>) -> bool {
        let Some(member) = self.members.get_mut(node_id) else {
            return false;
        };
        if member.labels.heard() == Some(labels) {
            return false;
        }
        member.labels = NodeLabels::Heard(labels.clone());
        let active = !member.state.is_down();
        self.touch_member(active, active);
        true
    }

    /// Record an ACK from a member (directly, or through a relay): a
    /// Suspect member is Alive again. Returns `true` if its state changed.
    pub fn acknowledge(&mut self, node_id: &NodeId, now: Instant) -> bool {
        let Some(member) = self.members.get_mut(node_id) else {
            return false;
        };
        member.last_ack = now;
        if member.state != NodeState::Suspect {
            return false;
        }
        member.state = NodeState::Alive;
        member.state_changed = now;
        self.touch();
        true
    }

    /// Overwrite every known member's `is_council`/`is_leader` flags from the
    /// live, Raft-derived [`CouncilRoles`]. A member not in `roles.council` is
    /// cleared, so a demoted voter stops advertising council membership. The
    /// gossip node applies this each publish cycle from a watch fed by the
    /// cluster runtime, so the flags — always `false` before this was wired —
    /// reflect the real voter set and leader.
    pub fn set_roles(&mut self, roles: &CouncilRoles) {
        let mut changed = false;
        let mut active_changed = false;
        for (id, member) in self.members.iter_mut() {
            let is_council = roles.council.contains(id);
            let is_leader = roles.leader.as_ref() == Some(id);
            let differs = member.is_council != is_council || member.is_leader != is_leader;
            changed |= differs;
            active_changed |= differs && !member.state.is_down();
            member.is_council = is_council;
            member.is_leader = is_leader;
        }
        if changed {
            self.touch_member(active_changed, active_changed);
        }
    }

    /// All nodes currently considered alive.
    pub fn alive_members(&self) -> Vec<&NodeMembership> {
        self.members
            .values()
            .filter(|m| m.state == NodeState::Alive)
            .collect()
    }

    /// All nodes that are alive or suspect (i.e. not confirmed down).
    pub fn active_members(&self) -> Vec<&NodeMembership> {
        self.members
            .values()
            .filter(|m| !m.state.is_down())
            .collect()
    }

    /// All nodes currently marked as council members.
    pub fn council_members(&self) -> Vec<&NodeMembership> {
        self.members
            .values()
            .filter(|m| m.is_council && !m.state.is_down())
            .collect()
    }

    /// The current leader node, if known.
    pub fn leader(&self) -> Option<&NodeMembership> {
        self.members
            .values()
            .find(|m| m.is_leader && !m.state.is_down())
    }

    /// How many members are active: alive or suspect, not down.
    pub fn active_len(&self) -> usize {
        self.members.values().filter(|m| !m.state.is_down()).count()
    }

    /// Total number of entries in the table (all states).
    pub fn len(&self) -> usize {
        self.members.len()
    }

    /// Returns `true` if the table has no entries.
    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// Iterator over all membership records.
    pub fn iter(&self) -> impl Iterator<Item = &NodeMembership> {
        self.members.values()
    }
}

impl Default for MembershipTable {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// MembershipSnapshot
// ---------------------------------------------------------------------------

/// A serialisable snapshot of a single node's membership state.
///
/// Used to publish membership data via a `watch` channel without
/// sharing the `MembershipTable` across task boundaries.
#[derive(Debug, Clone)]
pub struct MembershipSnapshot {
    pub node_id: NodeId,
    pub address: SocketAddr,
    pub state: NodeState,
    pub incarnation: u64,
    pub is_council: bool,
    pub is_leader: bool,
    /// Its labels, or that they haven't been heard yet.
    pub labels: NodeLabels,
    /// This node's local view of when it first saw the member (for the council
    /// selection algorithm's age scoring).
    pub first_seen: Instant,
    /// Latest reported resource usage, if any. Currently unpopulated for
    /// remote peers (gossip carries no resources yet), so selection treats
    /// `None` as eligible.
    pub resources: Option<ResourceSummary>,
}

impl MembershipTable {
    /// Produce a snapshot of all active (non-down) members.
    pub fn snapshot(&self) -> Vec<MembershipSnapshot> {
        self.active_members()
            .into_iter()
            .map(MembershipSnapshot::from)
            .collect()
    }

    /// Produce a snapshot of every member in the table, including Dead and
    /// Left ones gossip has not reaped yet.
    ///
    /// The scheduler, council and registry must only ever see [`Self::snapshot`]:
    /// a down member is no place to put work. This fuller view is for callers
    /// that report on the cluster, and need to say *how* a member went away.
    pub fn roster(&self) -> Vec<MembershipSnapshot> {
        self.members
            .values()
            .map(MembershipSnapshot::from)
            .collect()
    }
}

impl From<&NodeMembership> for MembershipSnapshot {
    fn from(m: &NodeMembership) -> Self {
        MembershipSnapshot {
            node_id: m.node_id.clone(),
            address: m.address,
            state: m.state,
            incarnation: m.incarnation,
            is_council: m.is_council,
            is_leader: m.is_leader,
            labels: m.labels.clone(),
            first_seen: m.first_seen,
            resources: m.resources.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn now() -> Instant {
        Instant::now()
    }

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    /// #3454: another node's word that a member is alive carries no labels,
    /// and that isn't the member having none. Only its own answer, even an
    /// empty one, settles it, and that answer is published.
    #[test]
    fn a_member_known_by_anothers_word_has_unheard_labels_until_it_answers() {
        let n1 = NodeId::new("n1");
        let mut table = MembershipTable::new();
        table.apply_update(&alive_update("n1", 1), now());
        assert_eq!(table.snapshot()[0].labels, NodeLabels::Unheard);

        let (version, active) = (table.version(), table.active_version());
        assert!(table.set_labels(&n1, &BTreeMap::new()));
        assert!(table.version() > version && table.active_version() > active);
        assert_eq!(table.snapshot()[0].labels, BTreeMap::new().into());
        assert!(!table.set_labels(&n1, &BTreeMap::new()), "nothing new");

        // Reaped and back, it's unheard again.
        table.declare_dead(&n1);
        table.reap_dead();
        table.apply_update(&alive_update("n1", 2), now());
        assert_eq!(table.snapshot()[0].labels, NodeLabels::Unheard);
    }

    fn alive_update(node: &str, incarnation: u64) -> MembershipUpdate {
        MembershipUpdate {
            node_id: NodeId::new(node),
            address: addr(9000),
            state: NodeState::Alive,
            incarnation,
        }
    }

    fn suspect_update(node: &str, incarnation: u64) -> MembershipUpdate {
        MembershipUpdate {
            node_id: NodeId::new(node),
            address: addr(9000),
            state: NodeState::Suspect,
            incarnation,
        }
    }

    fn dead_update(node: &str, incarnation: u64) -> MembershipUpdate {
        MembershipUpdate {
            node_id: NodeId::new(node),
            address: addr(9000),
            state: NodeState::Dead,
            incarnation,
        }
    }

    // -- add_node and basic queries ------------------------------------------

    #[test]
    fn add_node_creates_alive_member() {
        let mut table = MembershipTable::new();
        table.add_node(NodeId::new("n1"), addr(9001), 1, BTreeMap::new(), now());
        assert_eq!(table.len(), 1);
        let m = table.get(&NodeId::new("n1")).unwrap();
        assert_eq!(m.state, NodeState::Alive);
        assert_eq!(m.incarnation, 1);
    }

    #[test]
    fn add_node_updates_address_on_duplicate() {
        let mut table = MembershipTable::new();
        table.add_node(NodeId::new("n1"), addr(9001), 1, BTreeMap::new(), now());
        table.add_node(NodeId::new("n1"), addr(9002), 1, BTreeMap::new(), now());
        assert_eq!(table.len(), 1);
        assert_eq!(table.get(&NodeId::new("n1")).unwrap().address, addr(9002));
    }

    /// #2475: a node back on a new IP under the same name used to keep its
    /// old address on every peer it hadn't contacted directly.
    #[test]
    fn a_higher_incarnation_update_replaces_the_address() {
        let mut table = MembershipTable::new();
        table.add_node(NodeId::new("w7"), addr(7), 1, BTreeMap::new(), now());
        let mut update = alive_update("w7", 2);
        update.address = addr(99);
        assert!(table.apply_update(&update, now()));
        assert_eq!(table.get(&NodeId::new("w7")).unwrap().address, addr(99));
    }

    /// A replayed or stale rumour at the same incarnation can't move a member.
    #[test]
    fn an_update_at_the_same_incarnation_keeps_the_address() {
        let mut table = MembershipTable::new();
        table.add_node(NodeId::new("w7"), addr(7), 1, BTreeMap::new(), now());
        for state in [NodeState::Alive, NodeState::Suspect] {
            let mut update = alive_update("w7", 1);
            update.state = state;
            update.address = addr(99);
            table.apply_update(&update, now());
            assert_eq!(
                table.get(&NodeId::new("w7")).unwrap().address,
                addr(7),
                "a {state:?} at the same incarnation moved the member"
            );
        }
    }

    /// A Suspect or Dead carries the address its accuser holds, which may be
    /// the old one: even at a higher incarnation it doesn't move the member.
    #[test]
    fn a_higher_incarnation_failure_keeps_the_address() {
        let mut table = MembershipTable::new();
        table.add_node(NodeId::new("w7"), addr(7), 1, BTreeMap::new(), now());
        for (state, incarnation) in [(NodeState::Suspect, 2), (NodeState::Dead, 3)] {
            let mut update = alive_update("w7", incarnation);
            update.state = state;
            update.address = addr(99);
            assert!(table.apply_update(&update, now()));
            assert_eq!(table.get(&NodeId::new("w7")).unwrap().address, addr(7));
        }
    }

    #[test]
    fn alive_members_excludes_suspect_and_dead() {
        let mut table = MembershipTable::new();
        let t = now();
        table.add_node(NodeId::new("n1"), addr(1), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("n2"), addr(2), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("n3"), addr(3), 1, BTreeMap::new(), t);

        table.suspect(&NodeId::new("n2"));
        table.declare_dead(&NodeId::new("n3"));

        let alive: Vec<_> = table
            .alive_members()
            .iter()
            .map(|m| m.node_id.clone())
            .collect();
        assert_eq!(alive, vec![NodeId::new("n1")]);
    }

    #[test]
    fn active_members_includes_suspect_excludes_dead() {
        let mut table = MembershipTable::new();
        let t = now();
        table.add_node(NodeId::new("n1"), addr(1), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("n2"), addr(2), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("n3"), addr(3), 1, BTreeMap::new(), t);

        table.suspect(&NodeId::new("n2"));
        table.declare_dead(&NodeId::new("n3"));

        let active: Vec<_> = table
            .active_members()
            .iter()
            .map(|m| m.node_id.clone())
            .collect();
        assert!(active.contains(&NodeId::new("n1")));
        assert!(active.contains(&NodeId::new("n2")));
        assert!(!active.contains(&NodeId::new("n3")));
    }

    // -- apply_update (conflict resolution) ----------------------------------

    #[test]
    fn apply_update_adds_new_alive_node() {
        let mut table = MembershipTable::new();
        let changed = table.apply_update(&alive_update("n1", 1), now());
        assert!(changed);
        assert_eq!(table.len(), 1);
        assert_eq!(
            table.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Alive
        );
    }

    #[test]
    fn apply_update_ignores_dead_for_unknown_node() {
        let mut table = MembershipTable::new();
        let changed = table.apply_update(&dead_update("n1", 1), now());
        assert!(!changed);
        assert!(table.is_empty());
    }

    #[test]
    fn apply_update_suspect_overrides_alive_at_same_incarnation() {
        let mut table = MembershipTable::new();
        let t = now();
        table.apply_update(&alive_update("n1", 1), t);
        let changed = table.apply_update(&suspect_update("n1", 1), t);
        assert!(changed);
        assert_eq!(
            table.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Suspect
        );
    }

    #[test]
    fn apply_update_alive_does_not_override_suspect_at_same_incarnation() {
        let mut table = MembershipTable::new();
        let t = now();
        table.apply_update(&alive_update("n1", 1), t);
        table.apply_update(&suspect_update("n1", 1), t);
        let changed = table.apply_update(&alive_update("n1", 1), t);
        assert!(!changed);
        assert_eq!(
            table.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Suspect
        );
    }

    #[test]
    fn apply_update_higher_incarnation_alive_refutes_suspect() {
        let mut table = MembershipTable::new();
        let t = now();
        table.apply_update(&alive_update("n1", 1), t);
        table.apply_update(&suspect_update("n1", 1), t);
        let changed = table.apply_update(&alive_update("n1", 2), t);
        assert!(changed);
        let m = table.get(&NodeId::new("n1")).unwrap();
        assert_eq!(m.state, NodeState::Alive);
        assert_eq!(m.incarnation, 2);
    }

    #[test]
    fn apply_update_lower_incarnation_is_ignored() {
        let mut table = MembershipTable::new();
        let t = now();
        table.apply_update(&alive_update("n1", 5), t);
        let changed = table.apply_update(&suspect_update("n1", 3), t);
        assert!(!changed);
        assert_eq!(
            table.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Alive
        );
    }

    #[test]
    fn apply_update_dead_at_same_incarnation_overrides_suspect() {
        let mut table = MembershipTable::new();
        let t = now();
        table.apply_update(&alive_update("n1", 1), t);
        table.apply_update(&suspect_update("n1", 1), t);
        let changed = table.apply_update(&dead_update("n1", 1), t);
        assert!(changed);
        assert_eq!(
            table.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Dead
        );
    }

    // -- suspect / declare_dead -----------------------------------------------

    #[test]
    fn suspect_changes_alive_to_suspect() {
        let mut table = MembershipTable::new();
        table.add_node(NodeId::new("n1"), addr(1), 1, BTreeMap::new(), now());
        assert!(table.suspect(&NodeId::new("n1")));
        assert_eq!(
            table.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Suspect
        );
    }

    #[test]
    fn suspect_noop_if_already_suspect() {
        let mut table = MembershipTable::new();
        table.add_node(NodeId::new("n1"), addr(1), 1, BTreeMap::new(), now());
        table.suspect(&NodeId::new("n1"));
        assert!(!table.suspect(&NodeId::new("n1")));
    }

    #[test]
    fn declare_dead_changes_suspect_to_dead() {
        let mut table = MembershipTable::new();
        table.add_node(NodeId::new("n1"), addr(1), 1, BTreeMap::new(), now());
        table.suspect(&NodeId::new("n1"));
        assert!(table.declare_dead(&NodeId::new("n1")));
        assert_eq!(
            table.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Dead
        );
    }

    #[test]
    fn declare_dead_noop_if_already_dead() {
        let mut table = MembershipTable::new();
        table.add_node(NodeId::new("n1"), addr(1), 1, BTreeMap::new(), now());
        table.declare_dead(&NodeId::new("n1"));
        assert!(!table.declare_dead(&NodeId::new("n1")));
    }

    // -- reap_dead -----------------------------------------------------------

    #[test]
    fn reap_dead_removes_dead_and_left_nodes() {
        let mut table = MembershipTable::new();
        let t = now();
        table.add_node(NodeId::new("alive"), addr(1), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("suspect"), addr(2), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("dead"), addr(3), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("left"), addr(4), 1, BTreeMap::new(), t);

        table.suspect(&NodeId::new("suspect"));
        table.declare_dead(&NodeId::new("dead"));
        // Simulate a graceful leave
        table.apply_update(
            &MembershipUpdate {
                node_id: NodeId::new("left"),
                address: addr(4),
                state: NodeState::Left,
                incarnation: 1,
            },
            t,
        );

        table.reap_dead();

        assert_eq!(table.len(), 2);
        assert!(table.get(&NodeId::new("alive")).is_some());
        assert!(table.get(&NodeId::new("suspect")).is_some());
        assert!(table.get(&NodeId::new("dead")).is_none());
        assert!(table.get(&NodeId::new("left")).is_none());
    }

    // -- council and leader ---------------------------------------------------

    #[test]
    fn council_members_returns_flagged_nodes() {
        let mut table = MembershipTable::new();
        let t = now();
        table.add_node(NodeId::new("c1"), addr(1), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("c2"), addr(2), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("w1"), addr(3), 1, BTreeMap::new(), t);

        table.get_mut(&NodeId::new("c1")).unwrap().is_council = true;
        table.get_mut(&NodeId::new("c2")).unwrap().is_council = true;

        let council: Vec<_> = table
            .council_members()
            .iter()
            .map(|m| m.node_id.clone())
            .collect();
        assert_eq!(council.len(), 2);
        assert!(council.contains(&NodeId::new("c1")));
        assert!(council.contains(&NodeId::new("c2")));
    }

    #[test]
    fn set_roles_marks_current_voters_and_leader_and_clears_the_rest() {
        let mut table = MembershipTable::new();
        let t = now();
        table.add_node(NodeId::new("c1"), addr(1), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("c2"), addr(2), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("w1"), addr(3), 1, BTreeMap::new(), t);

        table.set_roles(&CouncilRoles {
            council: std::collections::HashSet::from([NodeId::new("c1"), NodeId::new("c2")]),
            leader: Some(NodeId::new("c1")),
        });

        assert_eq!(table.council_members().len(), 2);
        assert_eq!(
            table.leader().map(|m| m.node_id.clone()),
            Some(NodeId::new("c1"))
        );
        assert!(!table.get(&NodeId::new("w1")).unwrap().is_council);

        // A demotion (empty roles) clears every flag again.
        table.set_roles(&CouncilRoles::default());
        assert!(table.council_members().is_empty());
        assert!(table.leader().is_none());
    }

    #[test]
    fn leader_returns_flagged_node() {
        let mut table = MembershipTable::new();
        table.add_node(NodeId::new("leader"), addr(1), 1, BTreeMap::new(), now());
        table.get_mut(&NodeId::new("leader")).unwrap().is_leader = true;

        let leader = table.leader().unwrap();
        assert_eq!(leader.node_id, NodeId::new("leader"));
    }

    #[test]
    fn leader_returns_none_when_no_leader() {
        let mut table = MembershipTable::new();
        table.add_node(NodeId::new("n1"), addr(1), 1, BTreeMap::new(), now());
        assert!(table.leader().is_none());
    }

    #[test]
    fn dead_council_member_excluded_from_council_list() {
        let mut table = MembershipTable::new();
        table.add_node(NodeId::new("c1"), addr(1), 1, BTreeMap::new(), now());
        table.get_mut(&NodeId::new("c1")).unwrap().is_council = true;
        table.declare_dead(&NodeId::new("c1"));
        assert!(table.council_members().is_empty());
    }

    // -- reap_expired_dead ---------------------------------------------------

    #[test]
    fn dead_node_not_reaped_before_cleanup_timeout() {
        let mut table = MembershipTable::new();
        let t = now();
        table.add_node(NodeId::new("n1"), addr(1), 1, BTreeMap::new(), t);
        table.declare_dead(&NodeId::new("n1"));

        // Reap immediately — timeout hasn't elapsed
        let reaped = table.reap_expired_dead(Duration::from_secs(60), Instant::now());
        assert!(reaped.is_empty());
        assert!(table.get(&NodeId::new("n1")).is_some());
    }

    #[test]
    fn dead_node_reaped_after_cleanup_timeout() {
        let mut table = MembershipTable::new();
        let t = now();
        table.add_node(NodeId::new("n1"), addr(1), 1, BTreeMap::new(), t);
        table.declare_dead(&NodeId::new("n1"));

        // Backdate state_changed so the timeout has elapsed
        table.get_mut(&NodeId::new("n1")).unwrap().state_changed =
            Instant::now() - Duration::from_secs(61);

        let reaped = table.reap_expired_dead(Duration::from_secs(60), Instant::now());
        assert_eq!(reaped, vec![(NodeId::new("n1"), 1)]);
        assert!(table.get(&NodeId::new("n1")).is_none());
    }

    #[test]
    fn left_node_reaped_after_cleanup_timeout() {
        let mut table = MembershipTable::new();
        let t = now();
        table.add_node(NodeId::new("n1"), addr(1), 1, BTreeMap::new(), t);
        table.apply_update(
            &MembershipUpdate {
                node_id: NodeId::new("n1"),
                address: addr(1),
                state: NodeState::Left,
                incarnation: 1,
            },
            t,
        );

        // Backdate state_changed
        table.get_mut(&NodeId::new("n1")).unwrap().state_changed =
            Instant::now() - Duration::from_secs(61);

        let reaped = table.reap_expired_dead(Duration::from_secs(60), Instant::now());
        assert_eq!(reaped, vec![(NodeId::new("n1"), 1)]);
    }

    #[test]
    fn alive_and_suspect_nodes_never_reaped() {
        let mut table = MembershipTable::new();
        let t = now();
        table.add_node(NodeId::new("alive"), addr(1), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("suspect"), addr(2), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("dead"), addr(3), 1, BTreeMap::new(), t);
        table.add_node(NodeId::new("left"), addr(4), 1, BTreeMap::new(), t);

        table.suspect(&NodeId::new("suspect"));
        table.declare_dead(&NodeId::new("dead"));
        table.apply_update(
            &MembershipUpdate {
                node_id: NodeId::new("left"),
                address: addr(4),
                state: NodeState::Left,
                incarnation: 1,
            },
            t,
        );

        // Backdate all state_changed to long ago
        let old = Instant::now() - Duration::from_secs(120);
        for m in table.members.values_mut() {
            m.state_changed = old;
        }

        let reaped = table.reap_expired_dead(Duration::from_secs(60), Instant::now());
        assert_eq!(reaped.len(), 2);
        assert!(table.get(&NodeId::new("alive")).is_some());
        assert!(table.get(&NodeId::new("suspect")).is_some());
        assert!(table.get(&NodeId::new("dead")).is_none());
        assert!(table.get(&NodeId::new("left")).is_none());
    }

    // -- left node rejoin ----------------------------------------------------

    #[test]
    fn add_node_does_not_override_left() {
        // A node that gracefully left cannot rejoin until its entry is
        // reaped. Even a higher incarnation from add_node (direct PING)
        // must not override Left.
        let mut table = MembershipTable::new();
        let t = now();
        table.add_node(NodeId::new("n1"), addr(1), 1, BTreeMap::new(), t);
        table.apply_update(
            &MembershipUpdate {
                node_id: NodeId::new("n1"),
                address: addr(1),
                state: NodeState::Left,
                incarnation: 1,
            },
            t,
        );

        // Node comes back with higher incarnation — still blocked
        table.add_node(NodeId::new("n1"), addr(1), 5, BTreeMap::new(), now());
        assert_eq!(
            table.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Left,
        );
    }

    #[test]
    fn left_node_rejoins_after_reap() {
        // After the cleanup timeout reaps the Left entry, the returning
        // node is treated as a fresh join.
        let mut table = MembershipTable::new();
        let t = now();
        table.add_node(NodeId::new("n1"), addr(1), 1, BTreeMap::new(), t);
        table.apply_update(
            &MembershipUpdate {
                node_id: NodeId::new("n1"),
                address: addr(1),
                state: NodeState::Left,
                incarnation: 1,
            },
            t,
        );

        // Backdate and reap
        table.get_mut(&NodeId::new("n1")).unwrap().state_changed =
            Instant::now() - Duration::from_secs(61);
        table.reap_expired_dead(Duration::from_secs(60), Instant::now());
        assert!(table.get(&NodeId::new("n1")).is_none());

        // Node rejoins — accepted as a new member
        let is_new = table.add_node(NodeId::new("n1"), addr(1), 1, BTreeMap::new(), now());
        assert!(is_new);
        assert_eq!(
            table.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Alive,
        );
    }

    // -- versions against the snapshots they stand for (#1413) --------------

    /// What a publisher compares: every field a snapshot shows, sorted by
    /// node, as the digest the gossip node used to rebuild per publish.
    type Shown = Vec<(String, NodeState, u64, bool, bool, SocketAddr, NodeLabels)>;

    fn shown(members: Vec<MembershipSnapshot>) -> Shown {
        let mut shown: Shown = members
            .into_iter()
            .map(|m| {
                (
                    m.node_id.0,
                    m.state,
                    m.incarnation,
                    m.is_council,
                    m.is_leader,
                    m.address,
                    m.labels,
                )
            })
            .collect();
        shown.sort_by(|a, b| a.0.cmp(&b.0));
        shown
    }

    #[derive(Debug, Clone)]
    enum Op {
        Update(u8, u8, u64, u16),
        Add(u8, u64, u16),
        Suspect(u8),
        Dead(u8),
        ReapAll,
        ReapExpired,
        Labels(u8, u8),
        Acknowledge(u8),
        Roles(Vec<u8>, Option<u8>),
        GetMut(u8),
    }

    fn op() -> impl proptest::strategy::Strategy<Value = Op> {
        use proptest::prelude::*;
        prop_oneof![
            (0u8..6, 0u8..4, 0u64..4, 0u16..2).prop_map(|(n, s, i, a)| Op::Update(n, s, i, a)),
            (0u8..6, 0u64..4, 0u16..2).prop_map(|(n, i, a)| Op::Add(n, i, a)),
            (0u8..6).prop_map(Op::Suspect),
            (0u8..6).prop_map(Op::Dead),
            Just(Op::ReapAll),
            Just(Op::ReapExpired),
            (0u8..6, 0u8..3).prop_map(|(n, l)| Op::Labels(n, l)),
            (0u8..6).prop_map(Op::Acknowledge),
            (
                proptest::collection::vec(0u8..6, 0..3),
                proptest::option::of(0u8..6)
            )
                .prop_map(|(c, l)| Op::Roles(c, l)),
            (0u8..6).prop_map(Op::GetMut),
        ]
    }

    fn name(n: u8) -> NodeId {
        NodeId::new(format!("n{n}"))
    }

    fn apply(table: &mut MembershipTable, op: Op, at: Instant) {
        match op {
            Op::Update(n, state, incarnation, address) => {
                let state = match state {
                    0 => NodeState::Alive,
                    1 => NodeState::Suspect,
                    2 => NodeState::Dead,
                    _ => NodeState::Left,
                };
                let update = MembershipUpdate {
                    node_id: name(n),
                    address: addr(9000 + address),
                    state,
                    incarnation,
                };
                table.apply_update(&update, at);
            }
            Op::Add(n, incarnation, address) => {
                table.add_node(
                    name(n),
                    addr(9000 + address),
                    incarnation,
                    BTreeMap::new(),
                    at,
                );
            }
            Op::Suspect(n) => {
                table.suspect(&name(n));
            }
            Op::Dead(n) => {
                table.declare_dead(&name(n));
            }
            Op::ReapAll => table.reap_dead(),
            Op::ReapExpired => {
                table.reap_expired_dead(Duration::ZERO, at + Duration::from_secs(1));
            }
            Op::Labels(n, label) => {
                let labels = BTreeMap::from([("zone".to_string(), format!("z{label}"))]);
                table.set_labels(&name(n), &labels);
            }
            Op::Acknowledge(n) => {
                table.acknowledge(&name(n), at);
            }
            Op::Roles(council, leader) => {
                table.set_roles(&CouncilRoles {
                    council: council.into_iter().map(name).collect(),
                    leader: leader.map(name),
                });
            }
            Op::GetMut(n) => {
                table.get_mut(&name(n));
            }
        }
    }

    mod version_properties {
        use proptest::prelude::*;

        use super::*;

        proptest! {
            /// An unchanged version means an unchanged roster, and an
            /// unchanged active version an unchanged snapshot, through any
            /// history of updates, joins, suspicions, deaths, reaps, labels
            /// and roles. That is what lets the gossip node publish on a
            /// version change instead of rebuilding and comparing digests.
            #[test]
            fn equal_versions_mean_equal_views(ops in proptest::collection::vec(op(), 1..60)) {
                let at = Instant::now();
                let mut table = MembershipTable::new();
                let mut version = table.version();
                let mut active_version = table.active_version();
                let mut roster = shown(table.roster());
                let mut snapshot = shown(table.snapshot());
                for op in ops {
                    apply(&mut table, op, at);
                    let new_roster = shown(table.roster());
                    let new_snapshot = shown(table.snapshot());
                    if table.version() == version {
                        prop_assert_eq!(&new_roster, &roster);
                    }
                    if table.active_version() == active_version {
                        prop_assert_eq!(&new_snapshot, &snapshot);
                    }
                    // A snapshot change is always a roster change too.
                    if table.active_version() != active_version {
                        prop_assert_ne!(table.version(), version);
                    }
                    version = table.version();
                    active_version = table.active_version();
                    roster = new_roster;
                    snapshot = new_snapshot;
                }
            }
        }
    }

    #[test]
    fn a_change_to_a_down_member_moves_only_the_roster_version() {
        let mut table = MembershipTable::new();
        table.add_node(NodeId::new("n1"), addr(9001), 1, BTreeMap::new(), now());
        table.declare_dead(&NodeId::new("n1"));
        let active = table.active_version();
        let roster = table.version();
        table.apply_update(&dead_update("n1", 5), now());
        assert_eq!(table.active_version(), active);
        assert_ne!(table.version(), roster);
    }
}
