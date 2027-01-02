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
//!   so a failover is likely to fit, and the record says when it wouldn't.
//! - It's meant to prefer a node in another failure domain than the home,
//!   once the app can name the label key that says what a domain is (#631's
//!   `spread_across`). Until then every node is one domain.
//! - Then the node holding the fewest standbys, then the first by name, so
//!   every leader picks the same node from the same view.
//! - A standby stays where it is while its node can still hold it. Moving
//!   it means a full send, so a node that's merely late with a report, or
//!   down for less than [`LOST_AFTER`], keeps it. So does one whose
//!   capability report this leader hasn't had yet: only a report that says
//!   "not Btrfs" counts against it.
//! - A replica that lands on its own standby (a failover, or a move) gets
//!   its old home as the new standby when that home can hold it, with the
//!   last cut both hold as the base of its first send.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::config::app::AppSpec;
use crate::meat::types::AppId;
use crate::meat::{LabelMatch, NodeId, NodeLabels};

use super::types::{StandbyChange, StandbyCut, StandbyPhase, StandbyRecord, bounded};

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
    /// Its labels, or that this leader hasn't heard them yet.
    pub labels: NodeLabels,
    /// Gossip sees it alive and the leader has a fresh, ready report.
    pub ready: bool,
    /// What its capability report says about its volumes taking consistent
    /// cuts (Btrfs, as root), or `None` when this leader hasn't had one yet:
    /// after a leader change, a node's state report can come before it.
    pub snapshots: Option<bool>,
    /// The cordon record holds it.
    pub cordoned: bool,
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
    /// Where its replica is placed, its ordinal and its ownership epoch, or
    /// `None` when it isn't placed.
    pub home: Option<(&'a NodeId, u32, u64)>,
    /// Its standby record, if it has one.
    pub record: Option<&'a StandbyRecord>,
    /// Whether the replica's ownership at `home`'s epoch came from a
    /// restore (#2115): its volume is the archive's, not a descendant of
    /// any cut the standby holds, so the next send is a full seed.
    pub restored: bool,
}

/// The label key that names a failure domain for this app, if it names one.
fn domain_key(_spec: &AppSpec) -> Option<&str> {
    // TODO(#631): read `[placement] spread_across` once the resilience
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

/// Whether the candidate is known to carry the labels, as a new standby
/// needs.
fn matches_labels(candidate: &Candidate, required: &BTreeMap<String, String>) -> bool {
    candidate.labels.compare(required) == LabelMatch::Matches
}

/// Why `node` can't go on holding the app's standby, or `None` when it can:
/// it isn't down or retired, and what the leader has heard from it doesn't
/// rule it out. A node it hasn't heard from lately, or whose capability
/// report or labels it hasn't had yet, keeps it.
fn cannot_keep(node: &NodeId, spec: &AppSpec, cluster: &ClusterView) -> Option<String> {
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
    if candidate.snapshots == Some(false) {
        return Some(format!(
            "{node} no longer has its volumes directory on Btrfs"
        ));
    }
    if candidate.labels.compare(&required_labels(spec)) == LabelMatch::Differs {
        return Some(format!(
            "{node} no longer carries the app's required labels"
        ));
    }
    None
}

/// Whether `node` may be given a new standby of the app.
fn eligible(node: &Candidate, spec: &AppSpec, cluster: &ClusterView) -> bool {
    node.ready
        && node.snapshots == Some(true)
        && !node.cordoned
        && !cluster.down.contains(&node.node)
        && !cluster.retired.contains(&node.node)
        && matches_labels(node, &required_labels(spec))
}

/// The node to give the standby to, never `home`, or why there's none. A
/// node the standby can't stay on fails these filters too, so a standby
/// being replaced never comes back to the node it leaves.
pub fn choose(spec: &AppSpec, home: &NodeId, cluster: &ClusterView) -> Result<NodeId, String> {
    let ready: Vec<&Candidate> = cluster
        .candidates
        .values()
        .filter(|candidate| &candidate.node != home && !cluster.down.contains(&candidate.node))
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
        .filter(|candidate| candidate.snapshots == Some(true))
        .collect();
    if capable.is_empty() {
        return Err(
            "no other ready node with the app's labels has reported its volumes directory on \
             Btrfs (`[storage] volumes`), which a standby copy needs"
                .to_string(),
        );
    }
    let open: Vec<&Candidate> = capable
        .into_iter()
        .filter(|candidate| !candidate.cordoned && !cluster.retired.contains(&candidate.node))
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
            .and_then(|candidate| candidate.labels.heard()?.get(key))
            .map(|value| (key, value))
    });
    let same_domain = |candidate: &Candidate| {
        home_domain.is_some_and(|(key, value)| {
            candidate.labels.heard().and_then(|labels| labels.get(key)) == Some(value)
        })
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
/// has reported its capabilities to this leader says about its volumes;
/// `home` is where the app runs now, if it's placed. A node that hasn't
/// reported is never held against the app: the placement filter keeps the
/// app off it anyway. With no reports at all the leader can't tell, so the
/// caller answers "retry" instead ([`ApplyRefusal::Unknown`]).
pub fn apply_refusal(
    name: &str,
    snapshots: &BTreeMap<NodeId, bool>,
    home: Option<&NodeId>,
) -> Option<ApplyRefusal> {
    if snapshots.is_empty() {
        return Some(ApplyRefusal::Unknown);
    }
    if !snapshots.values().any(|takes| *takes) {
        return Some(ApplyRefusal::Refused(format!(
            "app {name:?} has [standby], which needs nodes whose volumes directory is on \
             Btrfs, and no node in this cluster has one: put `[storage] volumes` on Btrfs \
             (every appliance node has it)"
        )));
    }
    let home = home?;
    if snapshots.get(home) == Some(&false) {
        return Some(ApplyRefusal::Refused(format!(
            "app {name:?} runs on {home}, whose volumes directory isn't on Btrfs, and a \
             standby needs a consistent cut of its volumes, which only Btrfs gives: move it \
             to a node with Btrfs volumes first (`relish move`), or put `[storage] volumes` \
             on Btrfs there"
        )));
    }
    None
}

/// Why an apply with `[standby]` can't go ahead now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyRefusal {
    /// The cluster can't give it one: a 400 with the words.
    Refused(String),
    /// This leader hasn't heard any node's capabilities yet (it has just
    /// taken over): a 503, try again shortly.
    Unknown,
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
    let (home, ordinal, epoch) = app.home?;
    if app.record.is_some_and(StandbyRecord::held_back) {
        // The replica was started afresh on another node, with a new volume
        // (its home was written off), maybe on the standby itself, or its
        // volume was made again in place on its home: a node holds the last
        // whole copy of the old one, which nothing else does. Re-seeding from
        // the new volume, assigning another standby or losing it would all end
        // with that copy pruned, so the record stays as it is until the
        // operator drops `[standby]`, through every move of the app (#3453),
        // or, for a volume made again in place, fails it over by hand. `relish
        // inspect` and `wtf` say so. Checked first: every other rule below
        // assumes the replica's volume is the one the record copies.
        return None;
    }
    let fits = |node: &NodeId| {
        cluster
            .candidates
            .get(node)
            .is_some_and(|candidate| candidate.fits)
    };
    let assign =
        |node: NodeId, base: Option<StandbyCut>, reason: Option<String>| StandbyChange::Assign {
            app: app.app.clone(),
            home: home.clone(),
            ordinal,
            epoch,
            fits: fits(&node),
            node,
            base,
            reason,
            at_unix_ms: now_unix_ms,
        };
    let lose = |reason: String| {
        let reason = bounded(&reason);
        let unchanged = app.record.is_some_and(|record| {
            record.phase == StandbyPhase::Lost
                && &record.home == home
                && record.ordinal == ordinal
                && record.epoch == epoch
                && record.reason.as_deref() == Some(reason.as_str())
        });
        (!unchanged).then(|| StandbyChange::Lose {
            app: app.app.clone(),
            home: home.clone(),
            ordinal,
            epoch,
            reason,
            at_unix_ms: now_unix_ms,
        })
    };
    // A home that says it can't take cuts (learned after the apply, a
    // policy default, a restore onto another backend) has no standby.
    if cluster
        .candidates
        .get(home)
        .and_then(|candidate| candidate.snapshots)
        == Some(false)
    {
        return lose(format!(
            "the app runs on {home}, whose volumes directory isn't on Btrfs, so it can't take \
             consistent cuts; move it to a node with Btrfs volumes (`relish move`)"
        ));
    }
    let replace = |why: Option<String>| match choose(spec, home, cluster) {
        Ok(node) => Some(assign(node, None, why)),
        Err(none) => {
            // A lost standby keeps the reason it was lost with ("b has been
            // dead ..., and no other node ...") while the rest of it still
            // holds, rather than being rewritten every round without it.
            let kept = app.record.is_some_and(|record| {
                record.phase == StandbyPhase::Lost
                    && &record.home == home
                    && record.ordinal == ordinal
                    && record.epoch == epoch
                    && record
                        .reason
                        .as_deref()
                        .is_some_and(|stored| stored.ends_with(&format!(", and {none}")))
            });
            if kept {
                return None;
            }
            lose(match why {
                Some(why) => format!("{why}, and {none}"),
                None => none,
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
        // The replica landed on its own standby (a failover, or a move):
        // its old home is the natural standby, and the last cut both hold
        // spares a full send. Not after a restore: the volume is the
        // archive's now, and descends from no cut either node holds.
        let why = if app.restored {
            format!("the app was restored onto {node}, its standby")
        } else {
            format!("the app now runs on {node}, its standby")
        };
        let old_home = &record.home;
        if old_home != home
            && cluster
                .candidates
                .get(old_home)
                .is_some_and(|candidate| eligible(candidate, spec, cluster))
        {
            let base = (!app.restored).then(|| record.last_cut.clone()).flatten();
            return Some(assign(old_home.clone(), base, Some(why)));
        }
        return replace(Some(why));
    }
    if let Some(why) = cannot_keep(node, spec, cluster) {
        return replace(Some(why));
    }
    if &record.home != home || record.ordinal != ordinal || record.epoch != epoch {
        // The replica moved, or its ownership changed hands: the same node
        // re-seeds from the replica as it is now.
        let why = if app.restored {
            format!(
                "the app was restored onto {home} (its home was {})",
                record.home
            )
        } else if &record.home != home {
            format!("the app moved from {} to {home}", record.home)
        } else {
            format!(
                "the replica's ownership moved from epoch {} to {epoch}",
                record.epoch
            )
        };
        // On the same home and the same standby node (a cancelled move
        // handed the replica back at a new epoch), the last whole cut is
        // still held on both sides: the first send goes against it, rather
        // than in full (review of #3292, L3). If either side has pruned it
        // since, the send falls back to a full one.
        let base = (&record.home == home)
            .then_some(record.last_whole_cut.as_ref())
            .flatten()
            .filter(|whole| &whole.node == node)
            .map(|whole| whole.cut.clone());
        return Some(assign(node.clone(), base, Some(why)));
    }
    if record.fits != fits(node) && cluster.candidates.contains_key(node) {
        return Some(assign(node.clone(), None, record.reason.clone()));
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
            labels: BTreeMap::new().into(),
            ready: true,
            snapshots: Some(true),
            cordoned: false,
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

    /// Apply what `next` says, as the state machine would, for replica 0
    /// on `home` at epoch 0.
    fn settle(
        spec: &AppSpec,
        home: &str,
        cluster: &ClusterView,
        standbys: &mut Standbys,
        now: u64,
    ) -> Option<StandbyChange> {
        settle_at(spec, home, 0, cluster, standbys, now)
    }

    fn settle_at(
        spec: &AppSpec,
        home: &str,
        epoch: u64,
        cluster: &ClusterView,
        standbys: &mut Standbys,
        now: u64,
    ) -> Option<StandbyChange> {
        let home = node(home);
        // A later epoch is a move's, which the council has a record of.
        if epoch == 0 {
            standbys.note_placement(&db(), &home, epoch, &Default::default());
        }
        let change = next(
            AppView {
                app: &db(),
                spec: Some(spec),
                home: Some((&home, 0, epoch)),
                record: standbys.get(&db()),
                restored: false,
            },
            cluster,
            now,
        )?;
        standbys
            .apply(
                &change,
                &StandbyAdmission {
                    has_standby: true,
                    placed_on: Some(home.clone()),
                    epoch,
                    volumes: vec!["/data".to_string()],
                },
            )
            .unwrap();
        Some(change)
    }

    fn standby_of(standbys: &Standbys) -> Option<NodeId> {
        standbys.get(&db()).and_then(|record| record.node.clone())
    }

    use proptest::prelude::*;

    /// One node of a random cluster: (ready, snapshots, cordoned, retired,
    /// down, labelled, or `None` with its labels unheard).
    fn arbitrary_node()
    -> impl Strategy<Value = (bool, Option<bool>, bool, bool, bool, Option<bool>)> {
        (
            any::<bool>(),
            proptest::option::of(any::<bool>()),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            proptest::option::of(any::<bool>()),
        )
    }

    proptest! {
        /// Whatever the cluster and however many rounds it changes under
        /// the record, a standby the leader assigns is never on the app's
        /// home, and is on a Btrfs node that isn't retired, down or known to
        /// lack the label; a newly chosen one is also ready, known to have
        /// the label and not cordoned. Once settled, another round changes
        /// nothing.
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
                    let labels = match labelled {
                        None => NodeLabels::Unheard,
                        Some(false) => BTreeMap::new().into(),
                        Some(true) => {
                            BTreeMap::from([("disk".to_string(), "ssd".to_string())]).into()
                        }
                    };
                    view.candidates.insert(name.clone(), Candidate {
                        node: name.clone(),
                        labels,
                        ready: *ready,
                        snapshots: *snapshots,
                        cordoned: *cordoned,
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
                    prop_assert!(candidate.snapshots != Some(false));
                    prop_assert!(!view.retired.contains(chosen) && !view.down.contains(chosen));
                    let fit = candidate.labels.compare(&required_labels(&spec));
                    prop_assert!(fit != LabelMatch::Differs);
                    // A new node must be ready, open and say it's on
                    // Btrfs; a standby that stays where it is (re-seeded
                    // from a new home) need only still hold.
                    if before.as_ref() != Some(chosen) {
                        prop_assert!(candidate.ready && !candidate.cordoned);
                        prop_assert_eq!(fit, LabelMatch::Matches);
                        prop_assert_eq!(candidate.snapshots, Some(true));
                    }
                }
                // Whatever the round wrote, the standby it leaves meets the
                // rules for staying.
                if let Some(standing) = standbys.get(&db()).and_then(|record| record.node.clone()) {
                    prop_assert!(cannot_keep(&standing, &spec, &view).is_none());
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
        let Some(ApplyRefusal::Refused(none)) =
            apply_refusal("db", &reported(&[("a", false), ("b", false)]), None)
        else {
            panic!("expected a refusal");
        };
        assert!(
            none.contains("\"db\"") && none.contains("[storage] volumes"),
            "{none}"
        );
        // No capability report yet (a leader that just took over): retry,
        // never a false "no node has Btrfs".
        assert_eq!(
            apply_refusal("db", &BTreeMap::new(), None),
            Some(ApplyRefusal::Unknown)
        );
        let mixed = reported(&[("a", false), ("b", true)]);
        assert_eq!(apply_refusal("db", &mixed, None), None);
        assert_eq!(apply_refusal("db", &mixed, Some(&node("b"))), None);
        let Some(ApplyRefusal::Refused(home)) = apply_refusal("db", &mixed, Some(&node("a")))
        else {
            panic!("expected a refusal");
        };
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
            view.candidates.get_mut(&node(name)).unwrap().labels =
                BTreeMap::from([("disk".into(), "ssd".into())]).into();
        }
        view.candidates.get_mut(&node("b")).unwrap().snapshots = Some(false);
        assert_eq!(choose(&spec, &node("a"), &view), Ok(node("c")));
        // A node that hasn't reported its capabilities isn't chosen.
        view.candidates.get_mut(&node("c")).unwrap().snapshots = None;
        let reason = choose(&spec, &node("a"), &view).unwrap_err();
        assert!(reason.contains("Btrfs"), "{reason}");
        view.candidates.get_mut(&node("c")).unwrap().snapshots = Some(true);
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
                candidate.labels = BTreeMap::from([("disk".into(), "ssd".into())]).into();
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
                view.candidates.get_mut(&node("b")).unwrap().snapshots = Some(false);
            }),
            ("labels", |view: &mut ClusterView| {
                view.candidates.get_mut(&node("b")).unwrap().labels = BTreeMap::new().into();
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

    /// Review of #3259: after a leader change a node's state report can
    /// arrive before its capability report. Its standby stays, and so does
    /// the app's record.
    #[test]
    fn a_standby_whose_capabilities_havent_arrived_keeps_its_copy() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        let mut fresh_leader = three();
        for candidate in fresh_leader.candidates.values_mut() {
            candidate.snapshots = None;
        }
        assert_eq!(settle(&spec, "a", &fresh_leader, &mut standbys, 2), None);
        assert_eq!(standby_of(&standbys), Some(node("b")));
    }

    /// Review of #3259: a home that reports it can't take cuts has no
    /// standby, and the record says why.
    #[test]
    fn a_home_without_btrfs_loses_its_standby_by_name() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        let mut view = three();
        view.candidates.get_mut(&node("a")).unwrap().snapshots = Some(false);
        settle(&spec, "a", &view, &mut standbys, 2).unwrap();
        let record = standbys.get(&db()).unwrap();
        assert_eq!(record.phase, StandbyPhase::Lost);
        assert!(
            record.reason.as_deref().unwrap_or("").contains("runs on a"),
            "{record:?}"
        );
        assert_eq!(settle(&spec, "a", &view, &mut standbys, 3), None);
    }

    /// Review of #3259: a new ownership epoch re-seeds, even on the same
    /// home (a cancelled move hands the replica back at a new epoch).
    #[test]
    fn a_new_epoch_on_the_same_home_reseeds() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        settle_at(&spec, "a", 1, &three(), &mut standbys, 2).unwrap();
        let record = standbys.get(&db()).unwrap();
        assert_eq!((record.generation, record.epoch), (2, 1));
        assert_eq!(record.node, Some(node("b")));
        assert!(
            record
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("epoch 0 to 1"),
            "{record:?}"
        );
    }

    /// Q7: the record says whether its node has room for the app today,
    /// and keeps saying so as that changes, without a re-seed.
    #[test]
    fn the_record_says_whether_the_standby_would_fit_today() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        assert!(standbys.get(&db()).unwrap().fits);
        let mut full = three();
        for candidate in full.candidates.values_mut() {
            candidate.fits = false;
        }
        settle(&spec, "a", &full, &mut standbys, 2).unwrap();
        let record = standbys.get(&db()).unwrap();
        assert!(!record.fits);
        assert_eq!(record.generation, 1);
        assert_eq!(settle(&spec, "a", &full, &mut standbys, 3), None);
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

    /// A move carries the volume and hands the replica a new epoch.
    #[test]
    fn a_moved_replica_reseeds_the_same_standby_from_its_new_home() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        record_cut(&mut standbys, "a", 0);
        settle_at(&spec, "c", 1, &three(), &mut standbys, 2).unwrap();
        let record = standbys.get(&db()).unwrap();
        assert_eq!(
            (record.home.clone(), record.node.clone(), record.generation),
            (node("c"), Some(node("b")), 2)
        );
        assert_eq!(record.phase, StandbyPhase::Seeding);
    }

    /// The leader records cut 1 of generation 1 on b, for replica 0 on
    /// `home` at `epoch`.
    fn record_cut(standbys: &mut Standbys, home: &str, epoch: u64) {
        standbys
            .apply(
                &StandbyChange::Cut {
                    app: db(),
                    generation: 1,
                    node: node("b"),
                    cut: StandbyCut {
                        name: "g1-1".into(),
                        sequence: 1,
                        taken_at_unix_ms: 1,
                        recorded_at_unix_ms: 0,
                        epoch,
                        bytes: 1,
                        volume_ids: Default::default(),
                    },
                    at_unix_ms: 1,
                },
                &StandbyAdmission {
                    has_standby: true,
                    placed_on: Some(node(home)),
                    epoch,
                    volumes: vec!["/data".to_string()],
                },
            )
            .unwrap();
    }

    /// Review of #3288, check 5: an operator who writes the home off
    /// (decommissions it) lets the scheduler start the replica afresh on
    /// another node at the same epoch, with an empty volume. The standby
    /// doesn't re-seed from it: that would prune the last copy of the data
    /// within an interval. The record stays, its copy pinned.
    #[test]
    fn a_replica_started_afresh_elsewhere_never_reseeds_over_the_last_copy() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        record_cut(&mut standbys, "a", 0);
        let mut before = standbys.get(&db()).unwrap().clone();
        before.new_volume_on = Some(node("c"));
        let mut view = three();
        view.retired.insert(node("a"));
        assert_eq!(settle(&spec, "c", &view, &mut standbys, 2), None);
        assert_eq!(standbys.get(&db()), Some(&before));
        // #3453: at a later epoch, which every move hands it, with the
        // copy's node down, and back on its old home.
        assert_eq!(settle_at(&spec, "c", 1, &view, &mut standbys, 3), None);
        view.down.insert(node("b"));
        assert_eq!(settle_at(&spec, "d", 2, &view, &mut standbys, 4), None);
        assert_eq!(settle_at(&spec, "a", 3, &three(), &mut standbys, 5), None);
        assert_eq!(standbys.get(&db()), Some(&before));
    }

    /// Review of #3288, A: started afresh on the standby node itself, at
    /// the same epoch, the copy there is still the only one: no "landed on
    /// its standby" re-seed elsewhere. A failover arrives at a new epoch.
    #[test]
    fn a_replica_started_afresh_on_its_standby_keeps_the_copy() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        record_cut(&mut standbys, "a", 0);
        let mut before = standbys.get(&db()).unwrap().clone();
        before.new_volume_on = Some(node("b"));
        let mut view = three();
        view.retired.insert(node("a"));
        assert_eq!(settle(&spec, "b", &view, &mut standbys, 2), None);
        assert_eq!(standbys.get(&db()), Some(&before));
    }

    /// Follow-up to #3288: a record held back for a volume made again in
    /// place changes no more, even when its standby dies or the replica
    /// moves: only the operator's new `[standby]` starts over.
    #[test]
    fn a_volume_made_again_in_place_holds_the_record() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        record_cut(&mut standbys, "a", 0);
        standbys.records.get_mut(&db()).unwrap().new_volume_in_place =
            Some(crate::standby::types::NewVolumeInPlace {
                node: node("a"),
                volume: "/data".into(),
                at_unix_ms: 2,
            });
        let before = standbys.get(&db()).unwrap().clone();
        let mut b_down = three();
        b_down.down.insert(node("b"));
        assert_eq!(settle(&spec, "a", &b_down, &mut standbys, 3), None);
        assert_eq!(settle_at(&spec, "c", 1, &three(), &mut standbys, 4), None);
        assert_eq!(standbys.get(&db()), Some(&before));
    }

    /// Review of #3288, B: a fresh start while a new standby seeds, or
    /// while none can hold one, keeps the old whole copy too.
    #[test]
    fn a_replica_started_afresh_while_reseeding_or_lost_keeps_the_copy() {
        let spec = spec("");
        // Re-seeding: b held the copy, the leader moved the standby to c.
        let mut standbys = Standbys::default();
        settle(&spec, "a", &three(), &mut standbys, 1).unwrap();
        record_cut(&mut standbys, "a", 0);
        let mut b_down = three();
        b_down.down.insert(node("b"));
        settle(&spec, "a", &b_down, &mut standbys, 2).unwrap();
        assert_eq!(standby_of(&standbys), Some(node("c")));
        let mut reseeding = standbys.get(&db()).unwrap().clone();
        reseeding.new_volume_on = Some(node("c"));
        assert_eq!(settle(&spec, "c", &b_down, &mut standbys, 3), None);
        assert_eq!(standbys.get(&db()), Some(&reseeding));
        assert_eq!(settle(&spec, "d", &b_down, &mut standbys, 3), None);

        // Lost: no other node could take it.
        let mut standbys = Standbys::default();
        let pair = cluster([candidate("a"), candidate("b")]);
        settle(&spec, "a", &pair, &mut standbys, 1).unwrap();
        record_cut(&mut standbys, "a", 0);
        let mut alone = pair.clone();
        alone.down.insert(node("b"));
        settle(&spec, "a", &alone, &mut standbys, 2).unwrap();
        assert_eq!(standbys.get(&db()).unwrap().phase, StandbyPhase::Lost);
        let mut lost = standbys.get(&db()).unwrap().clone();
        lost.new_volume_on = Some(node("c"));
        let mut fresh = cluster([candidate("c")]);
        fresh.down.insert(node("b"));
        assert_eq!(settle(&spec, "c", &fresh, &mut standbys, 3), None);
        assert_eq!(standbys.get(&db()), Some(&lost));
    }

    #[test]
    fn a_replica_that_lands_on_its_standby_makes_its_old_home_the_standby() {
        let spec = spec("");
        let mut standbys = Standbys::default();
        // c would win on name alone, after a: make a the busier, so only
        // the old-home rule picks it.
        let mut view = three();
        view.held.insert(node("a"), 5);
        settle(&spec, "a", &view, &mut standbys, 1).unwrap();
        standbys
            .apply(
                &StandbyChange::Cut {
                    app: db(),
                    generation: 1,
                    node: node("b"),
                    cut: StandbyCut {
                        name: "g1-1".into(),
                        sequence: 1,
                        taken_at_unix_ms: 1,
                        recorded_at_unix_ms: 0,
                        epoch: 0,
                        bytes: 1,
                        volume_ids: Default::default(),
                    },
                    at_unix_ms: 1,
                },
                &StandbyAdmission {
                    has_standby: true,
                    placed_on: Some(node("a")),
                    epoch: 0,
                    volumes: vec!["/data".to_string()],
                },
            )
            .unwrap();
        settle_at(&spec, "b", 1, &view, &mut standbys, 2).unwrap();
        let record = standbys.get(&db()).unwrap();
        assert_eq!(record.node, Some(node("a")));
        assert_eq!(record.home, node("b"));
        assert_eq!(
            record.base.as_ref().map(|cut| cut.name.as_str()),
            Some("g1-1")
        );
        assert!(
            record
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("now runs on b"),
            "{record:?}"
        );
    }

    /// A standby holding cut `g1-1` of `db`, homed on `a`, held on `b`.
    fn standby_with_a_cut(view: &ClusterView) -> Standbys {
        let spec = spec("");
        let mut standbys = Standbys::default();
        settle(&spec, "a", view, &mut standbys, 1).unwrap();
        standbys
            .apply(
                &StandbyChange::Cut {
                    app: db(),
                    generation: 1,
                    node: node("b"),
                    cut: StandbyCut {
                        name: "g1-1".into(),
                        sequence: 1,
                        taken_at_unix_ms: 1,
                        recorded_at_unix_ms: 0,
                        epoch: 0,
                        bytes: 1,
                        volume_ids: Default::default(),
                    },
                    at_unix_ms: 1,
                },
                &StandbyAdmission {
                    has_standby: true,
                    placed_on: Some(node("a")),
                    epoch: 0,
                    volumes: vec!["/data".to_string()],
                },
            )
            .unwrap();
        standbys
    }

    /// #2115: a replica restored onto its own standby gets its old home
    /// as the new standby, as a failover does, but seeded in full: its
    /// volume is the archive's, and descends from no cut either node holds.
    #[test]
    fn a_replica_restored_onto_its_standby_reseeds_its_old_home_in_full() {
        let mut view = three();
        view.held.insert(node("a"), 5);
        let standbys = standby_with_a_cut(&view);
        let restored_home = node("b");
        let change = next(
            AppView {
                app: &db(),
                spec: Some(&spec("")),
                home: Some((&restored_home, 0, 1)),
                record: standbys.get(&db()),
                restored: true,
            },
            &view,
            2,
        );
        match change {
            Some(StandbyChange::Assign {
                home,
                node: held,
                base,
                reason,
                ..
            }) => {
                assert_eq!((home, held), (node("b"), node("a")));
                assert_eq!(base, None, "no base: the restored volume has no common cut");
                assert!(
                    reason.as_deref().unwrap_or("").contains("restored onto b"),
                    "{reason:?}"
                );
            }
            other => panic!("expected a new standby: {other:?}"),
        }
    }

    /// #2115: a replica restored onto another node is the standby's new
    /// home: the same standby re-seeds from it in full, and says why.
    #[test]
    fn a_replica_restored_onto_another_node_rehomes_its_standby() {
        let view = three();
        let standbys = standby_with_a_cut(&view);
        let restored_home = node("c");
        let change = next(
            AppView {
                app: &db(),
                spec: Some(&spec("")),
                home: Some((&restored_home, 0, 1)),
                record: standbys.get(&db()),
                restored: true,
            },
            &view,
            2,
        );
        match change {
            Some(StandbyChange::Assign {
                home,
                node: held,
                base,
                reason,
                ..
            }) => {
                assert_eq!((home, held), (node("c"), node("b")));
                assert_eq!(base, None);
                assert!(
                    reason
                        .as_deref()
                        .unwrap_or("")
                        .contains("restored onto c (its home was a)"),
                    "{reason:?}"
                );
            }
            other => panic!("expected the standby re-homed: {other:?}"),
        }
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
                        sequence: 1,
                        taken_at_unix_ms: 5,
                        recorded_at_unix_ms: 0,
                        epoch: 0,
                        bytes: 1,
                        volume_ids: Default::default(),
                    },
                    at_unix_ms: 6,
                },
                &StandbyAdmission {
                    has_standby: true,
                    placed_on: Some(node("a")),
                    epoch: 0,
                    volumes: vec!["/data".to_string()],
                },
            )
            .unwrap();
        let record = standbys.get(&db()).cloned();
        let unplaced = AppView {
            app: &db(),
            spec: Some(&spec),
            home: None,
            record: record.as_ref(),
            restored: false,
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
            home: Some((&node("a"), 0, 0)),
            record: None,
            restored: false,
        };
        assert_eq!(next(never, &three(), 7), None);
    }
}
