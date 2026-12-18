/// Fault registry — in-memory store for active faults.
///
/// The registry tracks all active faults on a node, supports expiry-based
/// cleanup, and provides lookup/clear operations. It is never persisted
/// to disk — a Bun restart always produces a clean state.
use std::cmp::Reverse;
use std::collections::BinaryHeap;

use super::types::{FaultId, FaultRequest, FaultRule, FaultSummary, FaultType};

/// In-memory registry of active faults on this node.
///
/// Uses a `Vec` for storage (small N, simple iteration) and a
/// `BinaryHeap` min-heap for efficient next-expiry tracking.
#[derive(Debug)]
pub struct FaultRegistry {
    /// All active faults, keyed by ID.
    faults: Vec<FaultRule>,
    /// Min-heap of (expiry_ns, fault_id) for efficient expiry.
    expiry_queue: BinaryHeap<Reverse<(u64, u64)>>,
    /// Next ID to assign.
    next_id: u64,
}

impl FaultRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self {
            faults: Vec::new(),
            expiry_queue: BinaryHeap::new(),
            next_id: 1,
        }
    }

    /// Insert a new fault from a request. Returns the assigned FaultRule.
    pub fn insert(&mut self, request: &FaultRequest) -> FaultRule {
        let id = FaultId(self.next_id);
        self.next_id += 1;

        let mut rule = FaultRule::new(
            id,
            request.fault_type.clone(),
            request.target_service.clone(),
            request.duration,
            request.injected_by.clone(),
        );
        rule.namespace = request.namespace.clone();
        rule.target_instance = request.target_instance.clone();
        rule.workload = request.workload;
        rule.task_index = request.task_index;
        rule.target_node = request.target_node.clone();
        rule.reason = request.reason.clone();
        rule.author = request.author.clone();
        if matches!(rule.fault_type, FaultType::Kill { .. }) {
            // A kill is instantaneous, but stays listed while its replicas
            // count as out (`KILL_SETTLE`).
            rule.expires_at_ns = rule
                .activated_at_ns
                .saturating_add(crate::smoker::types::KILL_SETTLE.as_nanos() as u64);
        }

        self.expiry_queue
            .push(Reverse((rule.expires_at_ns, rule.id.0)));
        self.faults.push(rule.clone());
        rule
    }

    /// Look up a fault by ID.
    pub fn get(&self, id: FaultId) -> Option<&FaultRule> {
        self.faults.iter().find(|f| f.id == id)
    }

    /// Look up a fault by ID for mutation.
    ///
    /// The agent uses this to record a fault's [`super::types::FaultReversal`]
    /// after applying it, so a later clear/expiry can undo the effect.
    pub fn get_mut(&mut self, id: FaultId) -> Option<&mut FaultRule> {
        self.faults.iter_mut().find(|f| f.id == id)
    }

    /// Remove a fault by ID. Returns the removed rule if found.
    pub fn remove(&mut self, id: FaultId) -> Option<FaultRule> {
        if let Some(pos) = self.faults.iter().position(|f| f.id == id) {
            let rule = self.faults.swap_remove(pos);
            // Expiry queue entry becomes stale — handled lazily in drain_expired
            Some(rule)
        } else {
            None
        }
    }

    /// Remove all faults. Returns the removed rules.
    pub fn clear(&mut self) -> Vec<FaultRule> {
        self.expiry_queue.clear();
        std::mem::take(&mut self.faults)
    }

    /// Remove every workload-scoped fault while retaining node operations.
    ///
    /// A general-purpose clear is available to Deployers, whereas node state
    /// needs an independently authorised Admin operation. Stale expiry-queue
    /// entries for removed faults are discarded lazily.
    pub fn clear_workload_faults(&mut self) -> Vec<FaultRule> {
        let mut removed = Vec::new();
        self.faults.retain(|fault| {
            if fault.fault_type.requires_admin_reversal() {
                true
            } else {
                removed.push(fault.clone());
                false
            }
        });
        removed
    }

    /// Remove the workload faults among `ids`, for a clear that the API has
    /// already confined to the caller's scope (#2844). Returns the removed
    /// rules. Admin-class faults stay even when listed, as in
    /// [`Self::clear_workload_faults`].
    pub fn clear_workload_faults_by_id(&mut self, ids: &[FaultId]) -> Vec<FaultRule> {
        let mut removed = Vec::new();
        self.faults.retain(|fault| {
            if ids.contains(&fault.id) && !fault.fault_type.requires_admin_reversal() {
                removed.push(fault.clone());
                false
            } else {
                true
            }
        });
        removed
    }

    /// How many faults a workload clear leaves behind: the node faults,
    /// which only a clear by id reverses.
    pub fn node_fault_count(&self) -> usize {
        self.faults
            .iter()
            .filter(|fault| fault.fault_type.requires_admin_reversal())
            .count()
    }

    /// Remove all workload faults targeting a specific service. Returns removed
    /// rules. Admin-class faults (node operations, node pressure) are left
    /// alone even when their `target_service` matches — most carry an empty
    /// `target_service`, so an empty `service` argument would otherwise match
    /// every one and let a Deployer reverse them.
    ///
    /// When `namespace` is `Some`, only faults in that namespace are cleared,
    /// so a Deployer scoped to one tenant cannot reverse another tenant's
    /// same-named service faults. `None` clears the service in every namespace.
    pub fn clear_by_service(&mut self, service: &str, namespace: Option<&str>) -> Vec<FaultRule> {
        let mut removed = Vec::new();
        self.faults.retain(|f| {
            let namespace_matches = namespace.is_none_or(|ns| f.matches_namespace(ns));
            if f.target_service == service
                && namespace_matches
                && !f.fault_type.requires_admin_reversal()
            {
                removed.push(f.clone());
                false
            } else {
                true
            }
        });
        removed
    }

    /// Drain all faults that have expired as of `now_ns`.
    ///
    /// Returns the expired rules so the caller can clean up
    /// (delete BPF map entries, kill helper processes, etc.).
    pub fn drain_expired(&mut self, now_ns: u64) -> Vec<FaultRule> {
        let mut expired_ids = Vec::new();

        // Pop entries from the min-heap until we find one that hasn't expired
        while let Some(Reverse((expiry_ns, fault_id))) = self.expiry_queue.peek() {
            if *expiry_ns > now_ns {
                break;
            }
            let fault_id = *fault_id;
            self.expiry_queue.pop();

            // Only collect if the fault still exists (it may have been
            // removed manually via clear/remove)
            if self.faults.iter().any(|f| f.id.0 == fault_id) {
                expired_ids.push(FaultId(fault_id));
            }
        }

        let mut expired = Vec::new();
        for id in expired_ids {
            if let Some(rule) = self.remove(id) {
                expired.push(rule);
            }
        }
        expired
    }

    /// The earliest expiry timestamp among active faults, if any.
    /// This read-only library query does not schedule reversal; Bun's tick
    /// drains expired faults and tracks their actual cleanup separately.
    pub fn next_expiry(&self) -> Option<u64> {
        self.faults.iter().map(|f| f.expires_at_ns).min()
    }

    /// Number of active faults.
    pub fn len(&self) -> usize {
        self.faults.len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.faults.is_empty()
    }

    /// List all active faults as summaries.
    pub fn list(&self) -> Vec<FaultSummary> {
        self.faults.iter().map(FaultSummary::from).collect()
    }

    /// Iterate over all active fault rules.
    pub fn iter(&self) -> impl Iterator<Item = &FaultRule> {
        self.faults.iter()
    }

    /// Count one namespace's service's replicas that its faults have taken
    /// out of service: the ones the replica-minimum rail treats as gone.
    ///
    /// A pause keeps a replica out for the fault's lifetime, and a recent
    /// kill keeps its replicas out while they may still read `running`
    /// ([`crate::smoker::types::KILL_SETTLE`]). A network or resource fault
    /// leaves the replica running, so counting it refused faults that left
    /// plenty of replicas serving. A same-named service in another namespace
    /// is someone else's.
    pub fn count_out_of_service(&self, namespace: Option<&str>, service: &str) -> u32 {
        self.faults
            .iter()
            .filter(|f| f.target_service == service && f.namespace.as_deref() == namespace)
            .map(|f| crate::smoker::types::replicas_out_of_service(&f.fault_type))
            .fold(0, u32::saturating_add)
    }

    /// The recent kills among the faults [`Self::count_out_of_service`]
    /// counts, for a replica-minimum refusal to name (#2833).
    pub fn settling_kills(
        &self,
        namespace: Option<&str>,
        service: &str,
    ) -> Vec<crate::smoker::types::SettlingKill> {
        self.faults
            .iter()
            .filter(|f| f.target_service == service && f.namespace.as_deref() == namespace)
            .filter_map(|f| {
                crate::smoker::types::SettlingKill::from_summary(&FaultSummary::from(f))
            })
            .collect()
    }

    /// Read-only library count of faults targeting a specific node.
    /// This is not the cluster-wide node-experiment admission gate; Raft's
    /// durable reservation owns that decision.
    pub fn count_by_node(&self, node: &str) -> usize {
        self.faults
            .iter()
            .filter(|f| f.target_node.as_deref() == Some(node))
            .count()
    }
}

impl Default for FaultRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// What a clear removed, for its answer (#2877): `cleared 2 fault(s):
/// fault 3 (delay 200ms on shop/db), fault 4 (kill on shop/web)`, or
/// `cleared 0 fault(s)`.
pub fn describe_cleared(removed: &[FaultRule]) -> String {
    if removed.is_empty() {
        return "cleared 0 fault(s)".to_string();
    }
    let each: Vec<String> = removed
        .iter()
        .map(|fault| {
            let target = match (&fault.namespace, &fault.target_node) {
                (Some(namespace), _) if !fault.target_service.is_empty() => {
                    format!("{namespace}/{}", fault.target_service)
                }
                (_, Some(node)) => format!("node {node}"),
                _ => fault.target_service.clone(),
            };
            format!("fault {} ({} on {target})", fault.id.0, fault.fault_type)
        })
        .collect();
    format!("cleared {} fault(s): {}", removed.len(), each.join(", "))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn delay_request(service: &str, duration_secs: u64) -> FaultRequest {
        FaultRequest {
            author: None,
            workload: Default::default(),
            task_index: None,
            fault_type: FaultType::Delay {
                delay_ns: 200_000_000,
                jitter_ns: 0,
                source_app: None,
            },
            target_service: service.into(),
            namespace: None,
            target_instance: None,
            target_node: None,
            duration: Duration::from_secs(duration_secs),
            injected_by: "test".into(),
            reason: None,
            include_leader: false,
            override_safety: false,
            acknowledged: false,
        }
    }

    fn kill_request(service: &str) -> FaultRequest {
        FaultRequest {
            author: None,
            workload: Default::default(),
            task_index: None,
            fault_type: FaultType::Kill { count: 1 },
            target_service: service.into(),
            namespace: None,
            target_instance: None,
            target_node: None,
            duration: Duration::from_secs(30),
            injected_by: "test".into(),
            reason: None,
            include_leader: false,
            override_safety: false,
            acknowledged: false,
        }
    }

    #[test]
    fn insert_and_lookup() {
        let mut reg = FaultRegistry::new();
        let rule = reg.insert(&delay_request("redis", 60));
        assert_eq!(rule.id, FaultId(1));
        assert_eq!(rule.target_service, "redis");

        let found = reg.get(FaultId(1)).unwrap();
        assert_eq!(found.target_service, "redis");

        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn insert_assigns_incrementing_ids() {
        let mut reg = FaultRegistry::new();
        let r1 = reg.insert(&delay_request("a", 10));
        let r2 = reg.insert(&delay_request("b", 10));
        let r3 = reg.insert(&delay_request("c", 10));
        assert_eq!(r1.id, FaultId(1));
        assert_eq!(r2.id, FaultId(2));
        assert_eq!(r3.id, FaultId(3));
    }

    #[test]
    fn remove_by_id() {
        let mut reg = FaultRegistry::new();
        reg.insert(&delay_request("redis", 60));
        reg.insert(&delay_request("api", 60));
        assert_eq!(reg.len(), 2);

        let removed = reg.remove(FaultId(1)).unwrap();
        assert_eq!(removed.target_service, "redis");
        assert_eq!(reg.len(), 1);
        assert!(reg.get(FaultId(1)).is_none());
        assert!(reg.get(FaultId(2)).is_some());
    }

    #[test]
    fn remove_nonexistent_returns_none() {
        let mut reg = FaultRegistry::new();
        assert!(reg.remove(FaultId(99)).is_none());
    }

    #[test]
    fn workload_clear_retains_node_faults() {
        let mut reg = FaultRegistry::new();
        reg.insert(&delay_request("redis", 60));
        let mut node = delay_request("", 60);
        node.fault_type = FaultType::NodeDrain;
        node.target_node = Some("node-a".to_string());
        reg.insert(&node);

        let removed = reg.clear_workload_faults();

        assert_eq!(removed.len(), 1);
        assert_eq!(reg.len(), 1);
        assert!(reg.iter().all(|fault| fault.fault_type.is_node_operation()));
    }

    #[test]
    fn clear_removes_all() {
        let mut reg = FaultRegistry::new();
        reg.insert(&delay_request("redis", 60));
        reg.insert(&delay_request("api", 60));
        reg.insert(&kill_request("web"));

        let removed = reg.clear();
        assert_eq!(removed.len(), 3);
        assert!(reg.is_empty());
        assert_eq!(reg.len(), 0);
    }

    #[test]
    fn clear_by_service() {
        let mut reg = FaultRegistry::new();
        reg.insert(&delay_request("redis", 60));
        reg.insert(&kill_request("redis"));
        reg.insert(&delay_request("api", 60));

        let removed = reg.clear_by_service("redis", None);
        assert_eq!(removed.len(), 2);
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.iter().next().unwrap().target_service, "api");
    }

    /// #2877: a clear's answer names each fault it removed.
    #[test]
    fn a_clear_says_which_faults_it_removed() {
        let mut reg = FaultRegistry::new();
        let mut delay = delay_request("db", 60);
        delay.namespace = Some("shop".to_string());
        reg.insert(&delay);
        let removed = reg.clear_workload_faults();
        assert_eq!(
            describe_cleared(&removed),
            "cleared 1 fault(s): fault 1 (delay 200ms on shop/db)"
        );
        assert_eq!(describe_cleared(&[]), "cleared 0 fault(s)");
    }

    #[test]
    fn clear_by_service_no_match() {
        let mut reg = FaultRegistry::new();
        reg.insert(&delay_request("redis", 60));
        let removed = reg.clear_by_service("postgres", None);
        assert!(removed.is_empty());
        assert_eq!(reg.len(), 1);
    }

    /// AUTH1 for faults: a namespace-qualified clear must touch only its own
    /// tenant, leaving the same-named service in another namespace alone.
    #[test]
    fn clear_by_service_is_confined_to_the_named_namespace() {
        let mut reg = FaultRegistry::new();
        let mut a = delay_request("web", 60);
        a.namespace = Some("team-a".to_string());
        let mut b = delay_request("web", 60);
        b.namespace = Some("team-b".to_string());
        reg.insert(&a);
        reg.insert(&b);

        let removed = reg.clear_by_service("web", Some("team-a"));
        assert_eq!(removed.len(), 1);
        assert_eq!(reg.len(), 1);
        let survivor = reg.iter().next().unwrap();
        assert_eq!(survivor.namespace.as_deref(), Some("team-b"));

        // A namespace-less clear (unscoped tokens only) reaches every namespace.
        let removed = reg.clear_by_service("web", None);
        assert_eq!(removed.len(), 1);
        assert_eq!(reg.len(), 0);
    }

    /// C3: a Deployer-authorised clear must not reverse Admin-class node faults.
    /// NodePressure is the trap — it is not an `is_node_operation`, so before
    /// the fix a blanket workload clear removed it, and an empty `?service=`
    /// matched every node fault's empty `target_service`.
    #[test]
    fn deployer_clears_leave_node_kill_and_pressure_alone() {
        let mut reg = FaultRegistry::new();
        reg.insert(&delay_request("redis", 60)); // an ordinary workload fault

        let mut kill = delay_request("", 60);
        kill.fault_type = FaultType::NodeKill {
            kill_containers: false,
        };
        kill.target_node = Some("node-a".to_string());
        reg.insert(&kill);

        let mut pressure = delay_request("", 60);
        pressure.fault_type = FaultType::NodePressure {
            cpu_percentage: 5,
            memory_percentage: 0,
        };
        pressure.target_node = Some("node-a".to_string());
        reg.insert(&pressure);

        // Blanket workload clear removes only the workload fault.
        let removed = reg.clear_workload_faults();
        assert_eq!(removed.len(), 1);
        assert_eq!(reg.len(), 2);
        assert!(
            reg.iter().all(|f| f.fault_type.requires_admin_reversal()),
            "NodeKill and NodePressure must both survive a workload clear"
        );

        // An empty `?service=` matches every node fault's empty target_service
        // but must remove none of them.
        let removed = reg.clear_by_service("", None);
        assert!(removed.is_empty());
        assert_eq!(reg.len(), 2);
    }

    /// A scoped clear (#2844) names the workload faults it may reverse by id;
    /// an id that isn't listed stays, and so does a node fault even when its
    /// id is listed.
    #[test]
    fn clear_by_id_removes_only_the_listed_workload_faults() {
        let mut reg = FaultRegistry::new();
        let listed = reg.insert(&delay_request("web", 60)).id;
        let unlisted = reg.insert(&delay_request("api", 60)).id;
        let mut drain = delay_request("", 60);
        drain.fault_type = FaultType::NodeDrain;
        drain.target_node = Some("node-a".to_string());
        let node = reg.insert(&drain).id;

        let removed = reg.clear_workload_faults_by_id(&[listed, node, FaultId(99)]);

        assert_eq!(
            removed.iter().map(|rule| rule.id).collect::<Vec<_>>(),
            vec![listed]
        );
        let mut left: Vec<_> = reg.iter().map(|rule| rule.id).collect();
        left.sort_by_key(|id| id.0);
        assert_eq!(left, vec![unlisted, node]);
    }

    #[test]
    fn expiry_drains_correct_faults() {
        let mut reg = FaultRegistry::new();

        // Insert 3 faults with different expiries
        let r1 = reg.insert(&delay_request("a", 10)); // expires at T+10s
        let _r2 = reg.insert(&delay_request("b", 60)); // expires at T+60s
        let _r3 = reg.insert(&delay_request("c", 5)); // expires at T+5s

        // Drain at a time after r3 and r1 expire, but before r2
        let drain_time = r1.expires_at_ns + 1; // just after r1 expires
        let expired = reg.drain_expired(drain_time);

        // r3 (5s) and r1 (10s) should both be expired
        assert_eq!(expired.len(), 2);
        let expired_services: Vec<_> = expired.iter().map(|f| f.target_service.as_str()).collect();
        assert!(expired_services.contains(&"a"));
        assert!(expired_services.contains(&"c"));

        // r2 (60s) should still be active
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.iter().next().unwrap().target_service, "b");
    }

    #[test]
    fn drain_expired_handles_already_removed() {
        let mut reg = FaultRegistry::new();
        let r1 = reg.insert(&delay_request("a", 5));

        // Remove it manually first
        reg.remove(FaultId(1));

        // Then try to drain — should not panic or return anything
        let expired = reg.drain_expired(r1.expires_at_ns + 1);
        assert!(expired.is_empty());
    }

    #[test]
    fn next_expiry_returns_earliest() {
        let mut reg = FaultRegistry::new();
        let r1 = reg.insert(&delay_request("a", 60));
        let r2 = reg.insert(&delay_request("b", 10));
        let _r3 = reg.insert(&delay_request("c", 30));

        let next = reg.next_expiry().unwrap();
        // r2 has the shortest duration, so it expires first
        assert_eq!(next, r2.expires_at_ns);

        // Remove r2, next should be one of the remaining faults (r3 at T+30 or r1 at T+60)
        reg.remove(FaultId(2));
        let next = reg.next_expiry().unwrap();
        // r3 (30s) expires before r1 (60s), so next should be r3's expiry
        let remaining_expiries: Vec<u64> = reg.iter().map(|f| f.expires_at_ns).collect();
        assert!(remaining_expiries.contains(&next));
        assert!(next < r1.expires_at_ns);
    }

    #[test]
    fn next_expiry_empty_returns_none() {
        let reg = FaultRegistry::new();
        assert!(reg.next_expiry().is_none());
    }

    #[test]
    fn list_returns_summaries() {
        let mut reg = FaultRegistry::new();
        reg.insert(&delay_request("redis", 60));
        reg.insert(&kill_request("web"));

        let summaries = reg.list();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].target_service, "redis");
        assert_eq!(summaries[1].target_service, "web");
    }

    #[test]
    fn a_kill_stays_listed_for_the_settle_window() {
        let mut reg = FaultRegistry::new();
        let rule = reg.insert(&kill_request("web"));
        assert!(reg.drain_expired(rule.activated_at_ns + 1).is_empty());
        let settled = rule.activated_at_ns + crate::smoker::types::KILL_SETTLE.as_nanos() as u64;
        assert_eq!(reg.drain_expired(settled).len(), 1);
    }

    fn pause_request(service: &str, namespace: &str) -> FaultRequest {
        FaultRequest {
            workload: Default::default(),
            task_index: None,
            fault_type: FaultType::Pause,
            namespace: Some(namespace.into()),
            ..kill_request(service)
        }
    }

    /// A pause and a recent kill take replicas out; a delay leaves them
    /// serving (#2151: a kill counts until the sweep can see it).
    #[test]
    fn rail_counts_pauses_and_recent_kills_as_faulted_replicas() {
        let mut reg = FaultRegistry::new();
        let in_default = |mut request: FaultRequest| {
            request.namespace = Some("default".into());
            request
        };
        reg.insert(&in_default(delay_request("redis", 60)));
        reg.insert(&in_default(kill_request("redis")));
        reg.insert(&pause_request("redis", "default"));
        reg.insert(&pause_request("api", "default"));

        assert_eq!(reg.count_out_of_service(Some("default"), "redis"), 2);
        assert_eq!(reg.count_out_of_service(Some("default"), "api"), 1);
        assert_eq!(reg.count_out_of_service(Some("default"), "web"), 0);
    }

    #[test]
    fn settling_kills_name_the_recent_kills_of_one_service() {
        let mut reg = FaultRegistry::new();
        let in_default = |mut request: FaultRequest| {
            request.namespace = Some("default".into());
            request
        };
        let mut named = in_default(kill_request("redis"));
        named.target_instance = Some("default/redis-0".into());
        let kill = reg.insert(&named);
        reg.insert(&pause_request("redis", "default"));
        reg.insert(&in_default(kill_request("api")));
        reg.insert(&pause_request("redis", "team-a"));

        let settling = reg.settling_kills(Some("default"), "redis");
        assert_eq!(settling.len(), 1, "{settling:?}");
        assert_eq!(settling[0].fault_id, kill.id.0);
        assert_eq!(settling[0].instance.as_deref(), Some("default/redis-0"));
        let window = crate::smoker::types::KILL_SETTLE.as_secs();
        assert!(settling[0].settles_in_secs <= window, "{settling:?}");
        assert!(reg.settling_kills(Some("team-a"), "redis").is_empty());
    }

    #[test]
    fn rail_ignores_faults_in_another_namespace() {
        let mut reg = FaultRegistry::new();
        reg.insert(&pause_request("redis", "team-a"));
        reg.insert(&pause_request("redis", "team-a"));

        assert_eq!(reg.count_out_of_service(Some("team-a"), "redis"), 2);
        assert_eq!(reg.count_out_of_service(Some("team-b"), "redis"), 0);
    }

    #[test]
    fn get_mut_records_reversal_state() {
        use crate::smoker::types::FaultReversal;

        let mut reg = FaultRegistry::new();
        let rule = reg.insert(&kill_request("redis"));
        // Fresh faults carry no reversal state.
        assert_eq!(reg.get(rule.id).unwrap().reversal, FaultReversal::None);

        // The agent records reversal state after applying a fault.
        reg.get_mut(rule.id).unwrap().reversal = FaultReversal::Pause(vec![42]);

        // It survives in the registry and comes back out on clear, so the
        // cleanup path can undo the effect.
        let removed = reg.clear();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].reversal, FaultReversal::Pause(vec![42]));
    }

    #[test]
    fn get_mut_missing_returns_none() {
        let mut reg = FaultRegistry::new();
        assert!(reg.get_mut(FaultId(99)).is_none());
    }

    #[test]
    fn count_by_node() {
        let mut reg = FaultRegistry::new();

        let mut req = delay_request("redis", 60);
        req.target_node = Some("node-1".into());
        reg.insert(&req);

        req.target_node = Some("node-1".into());
        reg.insert(&req);

        req.target_node = Some("node-2".into());
        reg.insert(&req);

        assert_eq!(reg.count_by_node("node-1"), 2);
        assert_eq!(reg.count_by_node("node-2"), 1);
        assert_eq!(reg.count_by_node("node-3"), 0);
    }
}
