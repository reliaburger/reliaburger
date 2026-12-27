//! The leader's pure decision about each app's standby (#2114): which node
//! holds it, when to re-seed, and when there's none.
//!
//! The rules (the 0.4.2 plan's decided question 7):
//!
//! - The standby goes on a node other than the app's home that gossip sees
//!   alive, that reports its volumes directory on Btrfs (decided question
//!   5), carries every `required` placement label of the app, and isn't
//!   cordoned or retired.
//! - It reserves nothing. A node with room for the app today is preferred,
//!   so a failover is likely to fit, and `wtf` says when it wouldn't.
//! - It prefers a node in another failure domain than the home, when the
//!   app names the label key that says what a domain is.
//! - Then the node holding the fewest standbys, then the first by name, so
//!   every leader picks the same node from the same view.
//! - A standby stays where it is while its node can still hold it. Moving
//!   it means a full send, so a node that's merely late with a report, or
//!   down for less than [`LOST_AFTER`], keeps it.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::config::app::AppSpec;
use crate::meat::NodeId;
use crate::meat::types::AppId;

use super::types::{StandbyChange, StandbyPhase, StandbyRecord};

/// How long gossip must have called a standby's node dead (or gone) before
/// the leader gives its standby to another node. The same as the failover's
/// default `failover_after` (decided question 2): a node that reboots
/// (about 41 s on a Wyse 3040) comes back to its standby instead of
/// forcing a full send to another.
pub const LOST_AFTER: Duration = Duration::from_secs(120);

/// One node as the leader sees it when it places a standby.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The node.
    pub node: NodeId,
    /// Its labels.
    pub labels: BTreeMap<String, String>,
    /// Gossip sees it alive and the leader has a fresh, ready report.
    pub ready: bool,
    /// It reports its volumes directory on Btrfs, as root: it can take and
    /// receive consistent cuts.
    pub snapshots: bool,
    /// The cordon record holds it.
    pub cordoned: bool,
    /// It's retired.
    pub retired: bool,
    /// It has room for the app's requests today.
    pub fits: bool,
}

/// What the leader sees of the cluster this round.
#[derive(Debug, Clone, Default)]
pub struct ClusterView {
    /// Every node the leader has a report from, by name.
    pub candidates: BTreeMap<NodeId, Candidate>,
    /// Nodes gossip has called dead (or that left) for [`LOST_AFTER`] in
    /// this leader's own view.
    pub down: BTreeSet<NodeId>,
    /// Retired nodes, reported or not.
    pub retired: BTreeSet<NodeId>,
    /// How many standbys each node holds.
    pub held: BTreeMap<NodeId, usize>,
}

/// One app as the leader sees it this round.
#[derive(Debug, Clone, Copy)]
pub struct AppView<'a> {
    /// The app.
    pub app: &'a AppId,
    /// Its spec, or `None` when it's gone.
    pub spec: Option<&'a AppSpec>,
    /// The node its replica is placed on, or `None` when it isn't placed.
    pub home: Option<&'a NodeId>,
    /// Its standby record, if it has one.
    pub record: Option<&'a StandbyRecord>,
}

/// The label key that names a failure domain for this app, if it names one.
fn domain_key(_spec: &AppSpec) -> Option<&str> {
    // TODO(#2114): read `[placement] spread_across` once #631's resilience
    // goals land on the train; until then every node is one domain.
    None
}

/// The required placement labels of `spec`.
fn required_labels(spec: &AppSpec) -> BTreeMap<String, String> {
    spec.placement
        .as_ref()
        .map(|placement| crate::meat::scheduler::parse_label_list(&placement.required))
        .unwrap_or_default()
}

fn matches_labels(candidate: &Candidate, required: &BTreeMap<String, String>) -> bool {
    required
        .iter()
        .all(|(key, value)| candidate.labels.get(key) == Some(value))
}

/// Whether `node` can go on holding the app's standby: it isn't down or
/// retired, and if the leader has a report from it, it still carries the
/// app's labels and its Btrfs volumes. A node the leader hasn't heard from
/// lately but gossip doesn't call dead keeps it.
fn keeps(node: &NodeId, spec: &AppSpec, cluster: &ClusterView) -> Option<String> {
    if cluster.retired.contains(node) {
        return Some(format!("{node} was retired"));
    }
    if cluster.down.contains(node) {
        return Some(format!(
            "{node} has been dead for over {}s",
            LOST_AFTER.as_secs()
        ));
    }
    let candidate = cluster.candidates.get(node)?;
    if !candidate.snapshots {
        return Some(format!(
            "{node} no longer has its volumes directory on Btrfs"
        ));
    }
    let required = required_labels(spec);
    if !matches_labels(candidate, &required) {
        return Some(format!(
            "{node} no longer carries the app's required labels"
        ));
    }
    None
}

/// The node to give the standby to, never `home`, or why there's none. A
/// node the standby can't stay on fails these filters too, so a standby being
/// replaced never comes back to the node it leaves.
pub fn choose(spec: &AppSpec, home: &NodeId, cluster: &ClusterView) -> Result<NodeId, String> {
    let others: Vec<&Candidate> = cluster
        .candidates
        .values()
        .filter(|candidate| &candidate.node != home)
        .filter(|candidate| !cluster.down.contains(&candidate.node))
        .collect();
    let ready: Vec<&Candidate> = others
        .into_iter()
        .filter(|candidate| candidate.ready)
        .collect();
    if ready.is_empty() {
        return Err("no other node is ready".to_string());
    }
    let required = required_labels(spec);
    let labelled: Vec<&Candidate> = ready
        .into_iter()
        .filter(|candidate| matches_labels(candidate, &required))
        .collect();
    if labelled.is_empty() {
        return Err("no other ready node carries the app's required labels".to_string());
    }
    let capable: Vec<&Candidate> = labelled
        .into_iter()
        .filter(|candidate| candidate.snapshots)
        .collect();
    if capable.is_empty() {
        return Err(
            "no other ready node with the app's labels has its volumes directory on Btrfs \
             (`[storage] volumes`), which a standby copy needs"
                .to_string(),
        );
    }
    let open: Vec<&Candidate> = capable
        .into_iter()
        .filter(|candidate| {
            !candidate.cordoned && !candidate.retired && !cluster.retired.contains(&candidate.node)
        })
        .collect();
    if open.is_empty() {
        return Err(
            "every other node that could hold the standby is cordoned or retired".to_string(),
        );
    }
    let home_domain = domain_key(spec).and_then(|key| {
        cluster
            .candidates
            .get(home)
            .and_then(|candidate| candidate.labels.get(key))
            .map(|value| (key, value))
    });
    let same_domain = |candidate: &Candidate| {
        home_domain.is_some_and(|(key, value)| candidate.labels.get(key) == Some(value))
    };
    open.into_iter()
        .min_by_key(|candidate| {
            (
                same_domain(candidate),
                !candidate.fits,
                cluster.held.get(&candidate.node).copied().unwrap_or(0),
                candidate.node.clone(),
            )
        })
        .map(|candidate| candidate.node.clone())
        .ok_or_else(|| "no node".to_string())
}

/// Why the leader refuses to apply `app`'s `[standby]` in this cluster
/// (decided question 5), or `None`. `snapshots` holds what each node that
/// has reported its capabilities says about its volumes; `home` is where
/// the app runs now, if it's placed. A node that hasn't reported is never
/// held against the app: the placement filter keeps the app off it anyway.
pub fn apply_refusal(
    name: &str,
    snapshots: &BTreeMap<NodeId, bool>,
    home: Option<&NodeId>,
) -> Option<String> {
    if !snapshots.values().any(|takes| *takes) {
        return Some(format!(
            "app {name:?} has [standby], which needs nodes whose volumes directory is on \
             Btrfs, and no node in this cluster has one: put `[storage] volumes` on Btrfs \
             (every appliance node has it)"
        ));
    }
    let home = home?;
    if snapshots.get(home) == Some(&false) {
        return Some(format!(
            "app {name:?} runs on {home}, whose volumes directory isn't on Btrfs, and a \
             standby needs a consistent cut of its volumes, which only Btrfs gives: move it \
             to a node with Btrfs volumes first (`relish move`), or put `[storage] volumes` \
             on Btrfs there"
        ));
    }
    None
}

/// The change the leader should write for one app this round, if any.
pub fn next(app: AppView<'_>, cluster: &ClusterView, now_unix_ms: u64) -> Option<StandbyChange> {
    let Some(spec) = app.spec.filter(|spec| spec.standby.is_some()) else {
        return app.record.map(|_| StandbyChange::Clear {
            app: app.app.clone(),
        });
    };
    // An app that isn't placed (stopped, or waiting for room) keeps its
    // standby as it is: the copy is worth more than ever.
    let home = app.home?;
    let assign = |node: NodeId, reason: Option<String>| StandbyChange::Assign {
        app: app.app.clone(),
        home: home.clone(),
        node,
        reason,
        at_unix_ms: now_unix_ms,
    };
    let replace = |why: Option<String>| match choose(spec, home, cluster) {
        Ok(node) => Some(assign(node, why)),
        Err(none) => {
            let none_reason = none.clone();
            let reason = match why {
                Some(why) => format!("{why}, and {none}"),
                None => none,
            };
            // A lost standby keeps the reason it was lost with ("b has been
            // dead ..., and no other node ...") while the rest of it still
            // holds, rather than being rewritten every round without it.
            let unchanged = app.record.is_some_and(|record| {
                record.phase == StandbyPhase::Lost
                    && &record.home == home
                    && record.reason.as_deref().is_some_and(|stored| {
                        stored == reason || stored.ends_with(&format!(", and {none_reason}"))
                    })
            });
            (!unchanged).then(|| StandbyChange::Lose {
                app: app.app.clone(),
                home: home.clone(),
                reason,
                at_unix_ms: now_unix_ms,
            })
        }
    };
    let Some(record) = app.record else {
        return replace(None);
    };
    let Some(node) = record.node.as_ref() else {
        return replace(None);
    };
    if node == home {
        // The replica moved onto its own standby (a move, or a failover):
        // the standby goes elsewhere, seeded afresh.
        return replace(Some(format!("the app now runs on {node}, its standby")));
    }
    if let Some(why) = keeps(node, spec, cluster) {
        return replace(Some(why));
    }
    if &record.home != home {
        // The replica moved: the same node re-seeds from the new home.
        return Some(assign(
            node.clone(),
            Some(format!("the app moved from {} to {home}", record.home)),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::standby::types::{StandbyAdmission, StandbyCut, Standbys};

    fn db() -> AppId {
        AppId::new("db", "default")
    }

    fn node(name: &str) -> NodeId {
        NodeId(name.into())
    }

    fn spec(extra: &str) -> AppSpec {
        toml::from_str(&format!(
            "image = 'postgres:17'\n{extra}\n[[volumes]]\npath = '/data'\n\
             [standby]\nmax_loss = '5m'\n"
        ))
        .unwrap()
    }

    fn candidate(name: &str) -> Candidate {
        Candidate {
            node: node(name),
            labels: BTreeMap::new(),
            ready: true,
            snapshots: true,
            cordoned: false,
            retired: false,
            fits: true,
        }
    }

    fn cluster(candidates: impl IntoIterator<Item = Candidate>) -> ClusterView {
        ClusterView {
            candidates: candidates
                .into_iter()
                .map(|candidate| (candidate.node.clone(), candidate))
                .collect(),
            ..ClusterView::default()
        }
    }

    fn three() -> ClusterView {
        cluster([candidate("a"), candidate("b"), candidate("c")])
    }

    /// Apply what `next` says, as the state machine would.
    fn settle(
        spec: &AppSpec,
        home: &str,
        cluster: &ClusterView,
        standbys: &mut Standbys,
        now: u64,
    ) -> Option<StandbyChange> {
        let home = node(home);
        let change = next(
            AppView {
                app: &db(),
                spec: Some(spec),
                home: Some(&home),
                record: standbys.get(&db()),
            },
            cluster,
            now,
        )?;
        standbys
            .apply(&change, &StandbyAdmission { has_standby: true })
            .unwrap();
        Some(change)
    }

    fn standby_of(standbys: &Standbys) -> Option<NodeId> {
        standbys.get(&db()).and_then(|record| record.node.clone())
    }

    use proptest::prelude::*;

    /// One node of a random cluster: (ready, snapshots, cordoned, retired,
    /// down, labelled).
    fn arbitrary_node() -> impl Strategy<Value = (bool, bool, bool, bool, bool, bool)> {
        (
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
        )
    }

    proptest! {
        /// Whatever the cluster and however many rounds it changes under
        /// the record, a standby the leader assigns is never on the app's
        /// home, and is on a labelled Btrfs node that isn't retired or
        /// down; a newly chosen one is also ready and not cordoned. Once
        /// settled, another round changes nothing.
        #[test]
        fn an_assigned_standby_always_meets_the_rules(
            rounds in proptest::collection::vec(
                (0usize..5, proptest::collection::vec(arbitrary_node(), 5)),
                1..8,
            ),
        ) {
            let spec = spec("[placement]\nrequired = ['disk=ssd']");
            let mut standbys = Standbys::default();
            for (round, (home, nodes)) in rounds.iter().enumerate() {
                let mut view = ClusterView::default();
                for (index, (ready, snapshots, cordoned, retired, down, labelled)) in
                    nodes.iter().enumerate()
                {
                    let name = node(&format!("n{index}"));
                    let mut labels = BTreeMap::new();
                    if *labelled {
                        labels.insert("disk".to_string(), "ssd".to_string());
                    }
                    view.candidates.insert(name.clone(), Candidate {
                        node: name.clone(),
                        labels,
                        ready: *ready,
                        snapshots: *snapshots,
                        cordoned: *cordoned,
                        retired: false,
                        fits: index % 2 == 0,
                    });
                    if *retired {
                        view.retired.insert(name.clone());
                    }
                    if *down {
                        view.down.insert(name);
                    }
                }
                let home = format!("n{home}");
                let now = round as u64 + 1;
                let before = standbys.get(&db()).and_then(|record| record.node.clone());
                let change = settle(&spec, &home, &view, &mut standbys, now);
                if let Some(StandbyChange::Assign { node: chosen, .. }) = &change {
                    let candidate = &view.candidates[chosen];
                    prop_assert_ne!(chosen, &node(&home));
                    prop_assert!(candidate.snapshots);
                    prop_assert!(!view.retired.contains(chosen) && !view.down.contains(chosen));
                    prop_assert_eq!(candidate.labels.get("disk").map(String::as_str), Some("ssd"));
                    // A new node must be ready and open; a standby that stays
                    // where it is (re-seeded from a new home) need only still
                    // hold.
                    if before.as_ref() != Some(chosen) {
                        prop_assert!(candidate.ready && !candidate.cordoned);
                    }
                }
                let record = standbys.get(&db()).unwrap();
                prop_assert_ne!(record.node.as_ref(), Some(&node(&home)));
                prop_assert_eq!(record.node.is_none(), record.phase == StandbyPhase::Lost);
                prop_assert_eq!(settle(&spec, &home, &view, &mut standbys, now + 100), None);
            }
        }
    }

    #[test]
    fn apply_is_refused_by_name_without_btrfs_volumes_anywhere_or_at_home() {
        let reported = |pairs: &[(&str, bool)]| -> BTreeMap<NodeId, bool> {
            pairs
                .iter()
                .map(|(name, takes)| (node(name), *takes))
                .collect()
        };
        let none = apply_refusal("db", &reported(&[("a", false), ("b", false)]), None).unwrap();
        assert!(
            none.contains("\"db\"") && none.contains("[storage] volumes"),
            "{none}"
        );
        assert!(apply_refusal("db", &BTreeMap::new(), None).is_some());
        let mixed = reported(&[("a", false), ("b", true)]);
        assert_eq!(apply_refusal("db", &mixed, None), None);
        assert_eq!(apply_refusal("db", &mixed, Some(&node("b"))), None);
        let home = apply_refusal("db", &mixed, Some(&node("a"))).unwrap();
        assert!(
            home.contains("runs on a") && home.contains("relish move"),
            "{home}"
        );
        // A home that hasn't reported isn't held against the app.
        assert_eq!(apply_refusal("db", &mixed, Some(&node("z"))), None);
    }

    #[test]
    fn a_new_standby_goes_to_the_first_other_node_and_then_stays() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        assert_eq!(standby_of(&standbys), Some(node("b")));
        assert_eq!(settle(&spec, "a", &three(), &mut standbys, 2), None);
    }

    #[test]
    fn it_prefers_a_node_with_room_then_the_fewest_standbys() {
        let spec = spec("");
        let mut full = three();
        full.candidates.get_mut(&node("b")).unwrap().fits = false;
        assert_eq!(choose(&spec, &node("a"), &full), Ok(node("c")));
        let mut busy = three();
        busy.held.insert(node("b"), 2);
        busy.held.insert(node("c"), 1);
        assert_eq!(choose(&spec, &node("a"), &busy), Ok(node("c")));
        // Room counts before the spread of standbys: it reserves nothing,
        // but a failover onto a node with room is likelier to fit.
        busy.candidates.get_mut(&node("c")).unwrap().fits = false;
        assert_eq!(choose(&spec, &node("a"), &busy), Ok(node("b")));
    }

    #[test]
    fn it_needs_a_ready_btrfs_node_with_the_labels_that_isnt_cordoned() {
        let spec = spec("[placement]\nrequired = ['disk=ssd']");
        let mut view = three();
        let reason = choose(&spec, &node("a"), &view).unwrap_err();
        assert!(reason.contains("required labels"), "{reason}");
        for name in ["b", "c"] {
            view.candidates
                .get_mut(&node(name))
                .unwrap()
                .labels
                .insert("disk".into(), "ssd".into());
        }
        view.candidates.get_mut(&node("b")).unwrap().snapshots = false;
        assert_eq!(choose(&spec, &node("a"), &view), Ok(node("c")));
        view.candidates.get_mut(&node("c")).unwrap().snapshots = false;
        let reason = choose(&spec, &node("a"), &view).unwrap_err();
        assert!(reason.contains("Btrfs"), "{reason}");
        view.candidates.get_mut(&node("c")).unwrap().snapshots = true;
        view.candidates.get_mut(&node("c")).unwrap().cordoned = true;
        let reason = choose(&spec, &node("a"), &view).unwrap_err();
        assert!(reason.contains("cordoned or retired"), "{reason}");
        let mut lonely = cluster([candidate("a")]);
        assert_eq!(
            choose(&spec, &node("a"), &lonely).unwrap_err(),
            "no other node is ready"
        );
        lonely.candidates.insert(node("b"), candidate("b"));
        lonely.down.insert(node("b"));
        assert_eq!(
            choose(&spec, &node("a"), &lonely).unwrap_err(),
            "no other node is ready"
        );
    }

    #[test]
    fn with_no_node_it_is_lost_with_the_reason_once() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        let lonely = cluster([candidate("a")]);
        let change = settle(&spec, "a", &lonely, &mut standbys, 1).unwrap();
        assert!(matches!(change, StandbyChange::Lose { .. }), "{change:?}");
        let record = standbys.get(&db()).unwrap();
        assert_eq!(record.phase, StandbyPhase::Lost);
        assert_eq!(record.reason.as_deref(), Some("no other node is ready"));
        assert_eq!(settle(&spec, "a", &lonely, &mut standbys, 2), None);
        // A second node joins: it gets the standby.
        settle(&spec, "a", &three(), &mut standbys, 3).unwrap();
        assert_eq!(standby_of(&standbys), Some(node("b")));
    }

    #[test]
    fn a_standby_node_dead_past_the_bound_is_replaced_and_says_why() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        // Not reported lately, but not dead long enough: it stays.
        let mut quiet = three();
        quiet.candidates.remove(&node("b"));
        assert_eq!(settle(&spec, "a", &quiet, &mut standbys, 2), None);
        quiet.down.insert(node("b"));
        settle(&spec, "a", &quiet, &mut standbys, 3).unwrap();
        let record = standbys.get(&db()).unwrap();
        assert_eq!(record.node, Some(node("c")));
        assert_eq!(record.generation, 2);
        assert!(
            record
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("b has been dead"),
            "{record:?}"
        );
    }

    #[test]
    fn a_retired_standby_or_one_that_lost_btrfs_or_its_labels_is_replaced() {
        let spec = spec("[placement]\nrequired = ['disk=ssd']");
        let labelled = || {
            let mut view = three();
            for candidate in view.candidates.values_mut() {
                candidate.labels.insert("disk".into(), "ssd".into());
            }
            view
        };
        for (how, change) in [
            (
                "retired",
                (|view: &mut ClusterView| {
                    view.retired.insert(node("b"));
                }) as fn(&mut ClusterView),
            ),
            ("Btrfs", |view: &mut ClusterView| {
                view.candidates.get_mut(&node("b")).unwrap().snapshots = false;
            }),
            ("labels", |view: &mut ClusterView| {
                view.candidates.get_mut(&node("b")).unwrap().labels.clear();
            }),
        ] {
            let mut standbys = Standbys::default();
            settle(&spec, "a", &labelled(), &mut standbys, 1).unwrap();
            let mut view = labelled();
            change(&mut view);
            settle(&spec, "a", &view, &mut standbys, 2).unwrap();
            let record = standbys.get(&db()).unwrap();
            assert_eq!(record.node, Some(node("c")), "{how}");
            assert!(
                record.reason.as_deref().unwrap_or("").contains(how),
                "{how}: {record:?}"
            );
        }
    }

    /// Found by the property test: a standby lost with its why ("b has
    /// been dead ..., and no other node is ready") keeps that reason on
    /// the next round instead of being rewritten without it.
    #[test]
    fn a_lost_standby_keeps_the_reason_it_was_lost_with() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        let pair = cluster([candidate("a"), candidate("b")]);
        settle(&spec, "a", &pair, &mut standbys, 1).unwrap();
        let mut gone = pair.clone();
        gone.down.insert(node("b"));
        settle(&spec, "a", &gone, &mut standbys, 2).unwrap();
        let reason = standbys.get(&db()).unwrap().reason.clone().unwrap();
        assert!(reason.starts_with("b has been dead"), "{reason}");
        assert_eq!(settle(&spec, "a", &gone, &mut standbys, 3), None);
        // Another cause rewrites it.
        let mut cordoned = gone.clone();
        cordoned.down.clear();
        cordoned.candidates.get_mut(&node("b")).unwrap().cordoned = true;
        settle(&spec, "a", &cordoned, &mut standbys, 4).unwrap();
        let reason = standbys.get(&db()).unwrap().reason.clone().unwrap();
        assert!(reason.contains("cordoned or retired"), "{reason}");
    }

    #[test]
    fn a_cordoned_standby_keeps_its_copy() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        let mut view = three();
        view.candidates.get_mut(&node("b")).unwrap().cordoned = true;
        assert_eq!(settle(&spec, "a", &view, &mut standbys, 2), None);
    }

    #[test]
    fn a_moved_replica_reseeds_the_same_standby_from_its_new_home() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        settle(&spec, "c", &three(), &mut standbys, 2).unwrap();
        let record = standbys.get(&db()).unwrap();
        assert_eq!(
            (record.home.clone(), record.node.clone(), record.generation),
            (node("c"), Some(node("b")), 2)
        );
        assert_eq!(record.phase, StandbyPhase::Seeding);
    }

    #[test]
    fn a_replica_that_lands_on_its_standby_gets_a_new_one() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        settle(&spec, "b", &three(), &mut standbys, 2).unwrap();
        let record = standbys.get(&db()).unwrap();
        // The old home is the obvious place for it now.
        assert_eq!(record.node, Some(node("a")));
        assert_eq!(record.home, node("b"));
        assert!(
            record
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("now runs on b"),
            "{record:?}"
        );
    }

    #[test]
    fn an_unplaced_app_keeps_its_standby_and_a_dropped_one_is_cleared() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        standbys
            .apply(
                &StandbyChange::Cut {
                    app: db(),
                    generation: 1,
                    node: node("b"),
                    cut: StandbyCut {
                        name: "c1".into(),
                        taken_at_unix_ms: 5,
                        epoch: 0,
                        bytes: 1,
                    },
                    at_unix_ms: 6,
                },
                &StandbyAdmission { has_standby: true },
            )
            .unwrap();
        let record = standbys.get(&db()).cloned();
        let unplaced = AppView {
            app: &db(),
            spec: Some(&spec),
            home: None,
            record: record.as_ref(),
        };
        assert_eq!(next(unplaced, &three(), 7), None);
        let mut plain = spec.clone();
        plain.standby = None;
        for gone in [Some(&plain), None] {
            let view = AppView {
                spec: gone,
                ..unplaced
            };
            assert_eq!(
                next(view, &three(), 7),
                Some(StandbyChange::Clear { app: db() })
            );
        }
        let never = AppView {
            app: &db(),
            spec: Some(&plain),
            home: Some(&node("a")),
            record: None,
        };
        assert_eq!(next(never, &three(), 7), None);
    }
}
