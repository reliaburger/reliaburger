use std::time::Duration;

use super::*;
use crate::meat::types::{Placement, Resources};
use crate::moves::writer_lease::{
    FailoverTimings, LEASE, MARGIN, WriterRefusal, grant_decision, placement_view,
};
use crate::moves::{MoveMode, MovePhase};
use crate::standby::{StandbyAdmission, StandbyChange, StandbyCut};

fn db() -> AppId {
    AppId::new("db", "default")
}

fn node(name: &str) -> NodeId {
    NodeId::new(name)
}

fn replica() -> Replica {
    Replica {
        app: db(),
        ordinal: 0,
    }
}

const SPEC: &str = "image = 'postgres:17'\n[[volumes]]\npath = '/data'\nsize = '1Gi'\n\
                    [standby]\nmax_loss = '5m'\n";

/// `db` on `a` at epoch 0, its standby on `b` holding cut `g1-2`, taken at
/// 1 000 000 ms.
fn current() -> DesiredState {
    let mut state = DesiredState::default();
    state.apps.insert(db(), toml::from_str(SPEC).unwrap());
    state.scheduling.insert(
        db(),
        vec![Placement {
            node_id: node("a"),
            resources: Resources::default(),
            ordinal: 0,
        }],
    );
    let admission = StandbyAdmission {
        has_standby: true,
        placed_on: Some(node("a")),
        epoch: 0,
        volumes: vec!["/data".to_string()],
    };
    state
        .standbys
        .apply(
            &StandbyChange::Assign {
                app: db(),
                home: node("a"),
                ordinal: 0,
                epoch: 0,
                node: node("b"),
                fits: true,
                base: None,
                reason: None,
                at_unix_ms: 1,
            },
            &admission,
        )
        .unwrap();
    for (sequence, taken) in [(1, 900_000), (2, 1_000_000)] {
        state
            .standbys
            .apply(
                &StandbyChange::Cut {
                    app: db(),
                    generation: 1,
                    node: node("b"),
                    cut: StandbyCut {
                        name: format!("g1-{sequence}"),
                        sequence,
                        taken_at_unix_ms: taken,
                        recorded_at_unix_ms: 0,
                        epoch: 0,
                        bytes: 10,
                        volume_ids: Default::default(),
                    },
                    at_unix_ms: taken + 500,
                },
                &admission,
            )
            .unwrap();
    }
    state
}

fn change() -> FailoverChange {
    FailoverChange {
        app: db(),
        ordinal: 0,
        from: node("a"),
        epoch: 0,
        to: node("b"),
        generation: 1,
        cut: "g1-2".into(),
        automatic: true,
        requested_by: "leader".into(),
        home_dead_for_ms: Some(130_000),
        home_heard_unix_ms: None,
        at_unix_ms: 1_120_000,
    }
}

/// #2114: one entry moves the replica to the standby at the next epoch,
/// records the failover already activated with the cut it started from and
/// how old that was, and hands the standby record over to the old home with
/// the cut as its base.
#[test]
fn a_failover_activates_the_standbys_cut_in_one_entry() {
    let mut state = current();
    let applied = apply(&mut state, &change()).unwrap();
    assert_eq!(
        applied,
        FailoverApplied::Activated {
            replica: replica(),
            target: node("b"),
        }
    );
    assert_eq!(state.moves.epoch(&replica()), 1);
    assert_eq!(state.moves.failed_over_at(&replica()), Some(1));
    let record = state.moves.latest_for(&replica()).unwrap();
    assert_eq!(record.mode, MoveMode::Failover);
    assert_eq!(record.phase, MovePhase::ActivationAuthorised);
    assert_eq!((&record.source, &record.target), (&node("a"), &node("b")));
    assert_eq!(record.epoch, 0);
    assert_eq!(record.target_epoch(), 1);
    assert!(record.carries_volumes && record.sized_volumes);
    assert_eq!(record.volumes, vec!["/data".to_string()]);
    let facts = record.failover.as_ref().unwrap();
    assert_eq!(facts.cut.name, "g1-2");
    assert_eq!(
        facts.cut_age_ms, 120_000,
        "the writes since the cut are lost"
    );
    assert_eq!(facts.max_loss_ms, 300_000);
    assert!(!facts.over_window());
    assert_eq!(facts.home_dead_for_ms, Some(130_000));

    let standby = state.standbys.get(&db()).unwrap();
    assert_eq!(standby.home, node("b"));
    assert_eq!(standby.node, Some(node("a")));
    assert_eq!(standby.epoch, 1);
    assert_eq!(standby.generation, 2);
    assert_eq!(standby.phase, StandbyPhase::Seeding);
    assert_eq!(standby.last_cut, None);
    assert_eq!(
        standby.base.as_ref().map(|cut| cut.name.as_str()),
        Some("g1-2")
    );
    // Placing it is the state machine's, in the same entry.
    assert!(!change().applied_in(&state));
}

/// The old home's lease is refused as failed over, which kills it at once;
/// the new home is granted at the new epoch.
#[test]
fn after_a_failover_the_old_home_is_told_so_and_the_new_one_is_granted() {
    let mut state = current();
    apply(&mut state, &change()).unwrap();
    // The state machine places it in the same entry.
    state.scheduling.insert(
        db(),
        vec![Placement {
            node_id: node("b"),
            resources: Resources::default(),
            ordinal: 0,
        }],
    );
    let view = placement_view(&state, &replica());
    assert_eq!(view.failed_over_at, Some(1));
    let refusal = grant_decision(&view, &node("a"), 0).unwrap_err();
    assert_eq!(
        refusal,
        WriterRefusal::FailedOver {
            asked: 0,
            current: 1
        }
    );
    assert!(refusal.revokes());
    assert_eq!(grant_decision(&view, &node("b"), 1), Ok(()));
    assert!(change().applied_in(&state));
}

/// The same failover again (a leader that didn't hear the first answer)
/// changes nothing; any other is refused.
#[test]
fn the_same_failover_twice_changes_nothing() {
    let mut state = current();
    apply(&mut state, &change()).unwrap();
    state.scheduling.insert(
        db(),
        vec![Placement {
            node_id: node("b"),
            resources: Resources::default(),
            ordinal: 0,
        }],
    );
    let before = state.clone();
    assert_eq!(apply(&mut state, &change()), Ok(FailoverApplied::Unchanged));
    assert_eq!(state.moves, before.moves);
    assert_eq!(state.standbys, before.standbys);
    // Back from the new home: not placed where it says.
    let back = FailoverChange {
        from: node("a"),
        epoch: 1,
        ..change()
    };
    assert!(matches!(
        apply(&mut state, &back),
        Err(FailoverRefusal::NotPlaced { .. })
    ));
}

/// Each reason a failover can't go ahead is refused by name, and leaves
/// the state as it was.
#[test]
fn a_failover_without_a_usable_cut_is_refused() {
    let seeding = {
        let mut state = current();
        let record = state.standbys.records.get_mut(&db()).unwrap();
        record.phase = StandbyPhase::Seeding;
        record.last_cut = None;
        record.last_whole_cut = None;
        state
    };
    let lost = {
        let mut state = current();
        let record = state.standbys.records.get_mut(&db()).unwrap();
        record.phase = StandbyPhase::Lost;
        record.node = None;
        record.last_whole_cut = None;
        record.reason = Some("no other node has Btrfs".into());
        state
    };
    let no_spec = {
        let mut state = current();
        state.apps.get_mut(&db()).unwrap().standby = None;
        state
    };
    let retired = {
        let mut state = current();
        state.security_state.crl.retired_nodes.insert(
            "b".into(),
            crate::cluster::retirement::NodeRetirement {
                node_id: "b".into(),
                retired_by: "operator".into(),
                reason: "disk died".into(),
                retired_at_unix_ms: 30,
                released_placements: Default::default(),
                released_registry_writers: Default::default(),
                released_node_fault: None,
                released_endpoint_consumer: false,
                held_copies_lost: Vec::new(),
            },
        );
        state
    };
    let cases: Vec<(&str, DesiredState, FailoverChange, &str)> = vec![
        ("seeding", seeding, change(), "still seeding"),
        ("lost", lost, change(), "no other node has Btrfs"),
        ("no standby", no_spec, change(), "has no [standby]"),
        ("retired", retired, change(), "retired"),
        (
            "an older cut",
            current(),
            FailoverChange {
                cut: "g1-1".into(),
                ..change()
            },
            "holds cut g1-2",
        ),
        (
            "another node",
            current(),
            FailoverChange {
                to: node("c"),
                ..change()
            },
            "on b",
        ),
        (
            "an older generation",
            current(),
            FailoverChange {
                generation: 0,
                ..change()
            },
            "generation 1",
        ),
        (
            "another home",
            current(),
            FailoverChange {
                from: node("c"),
                ..change()
            },
            "is on a at epoch 0",
        ),
    ];
    for (name, mut state, change, words) in cases {
        let before = state.clone();
        let error = apply(&mut state, &change).unwrap_err().to_string();
        assert!(error.contains(words), "{name}: {error}");
        assert_eq!(state.moves, before.moves, "{name}");
        assert_eq!(state.standbys, before.standbys, "{name}");
    }
}

/// A cut taken at an earlier epoch (the replica moved since) is no use.
#[test]
fn a_cut_of_an_earlier_epoch_is_no_use() {
    let mut state = current();
    state.moves.epochs.insert(replica(), 1);
    let error = apply(
        &mut state,
        &FailoverChange {
            epoch: 1,
            ..change()
        },
    )
    .unwrap_err();
    assert!(
        matches!(error, FailoverRefusal::NoUsableCut { .. }),
        "{error}"
    );
}

fn candidate(app: &str, dead_for: Option<u64>, silence: u64, standby_alive: bool) -> Candidate {
    Candidate {
        change: FailoverChange {
            app: AppId::new(app, "default"),
            ..change()
        },
        home_dead_for: dead_for.map(Duration::from_secs),
        home_silence: Duration::from_secs(silence),
        standby_alive,
    }
}

/// The leader fails over only what the writer lease's rule allows, longest
/// dead first, a few at a time.
#[test]
fn the_leader_fails_over_the_longest_dead_first_a_few_at_a_time() {
    let timings = FailoverTimings::default();
    let silent = (LEASE + MARGIN).as_secs();
    let decided = decide(
        vec![
            candidate("young", Some(121), silent, true),
            candidate("old", Some(600), silent, true),
            candidate("middle", Some(300), silent, true),
            candidate("too-soon", Some(119), silent, true),
            candidate("renewing", Some(600), silent - 1, true),
            candidate("standby-gone", Some(600), silent, false),
            candidate("alive", None, silent, true),
        ],
        0,
        true,
        &timings,
    );
    let names: Vec<&str> = decided
        .iter()
        .map(|candidate| candidate.change.app.name.as_str())
        .collect();
    assert_eq!(names, vec!["old", "middle"]);
    // One in flight leaves room for one more; none without quorum.
    let one = decide(
        vec![candidate("old", Some(600), silent, true)],
        MAX_FAILOVERS_AT_ONCE - 1,
        true,
        &timings,
    );
    assert_eq!(one.len(), 1);
    assert!(
        decide(
            vec![candidate("old", Some(600), silent, true)],
            MAX_FAILOVERS_AT_ONCE,
            true,
            &timings
        )
        .is_empty()
    );
    assert!(
        decide(
            vec![candidate("old", Some(600), silent, true)],
            0,
            false,
            &timings
        )
        .is_empty()
    );
}

/// An app that says `failover = "manual"` is never the leader's to fail
/// over, but an operator may; one with no usable cut is nobody's.
#[test]
fn candidates_are_the_apps_with_a_usable_cut_and_leave_manual_ones_to_operators() {
    let state = current();
    let found = candidates(&state, true);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].cut, "g1-2");
    assert_eq!((&found[0].from, &found[0].to), (&node("a"), &node("b")));
    let mut manual = current();
    manual
        .apps
        .get_mut(&db())
        .unwrap()
        .standby
        .as_mut()
        .unwrap()
        .failover = crate::standby::FailoverMode::Manual;
    assert!(candidates(&manual, true).is_empty());
    assert_eq!(candidates(&manual, false).len(), 1);
    let mut seeding = current();
    let record = seeding.standbys.records.get_mut(&db()).unwrap();
    record.phase = StandbyPhase::Seeding;
    record.last_whole_cut = None;
    assert!(candidates(&seeding, false).is_empty());
}

/// A failover's record is in flight until it has ended, and stays the
/// replica's latest move after it has, so a returning old home still hears
/// of it.
#[test]
fn a_failover_is_in_flight_until_it_ends_and_is_kept_while_latest() {
    let mut state = current();
    assert_eq!(in_flight(&state), 0);
    apply(&mut state, &change()).unwrap();
    assert_eq!(in_flight(&state), 1);
    let id = state.moves.latest_for(&replica()).unwrap().id;
    state.moves.records.get_mut(&id).unwrap().phase = MovePhase::Completed;
    assert_eq!(in_flight(&state), 0);
    // Fifty-odd other moves end; the failover is still this replica's
    // latest, so it stays.
    for ordinal in 1..=60 {
        let other = Replica {
            app: AppId::new("web", "default"),
            ordinal,
        };
        state.moves.record_failover(
            &other,
            &node("a"),
            &node("b"),
            0,
            String::new(),
            Vec::new(),
            false,
            "leader",
            state
                .moves
                .latest_for(&replica())
                .unwrap()
                .failover
                .clone()
                .unwrap(),
            1,
        );
    }
    assert!(state.moves.records.contains_key(&id));
}

/// Review of #3288's pin: a replica that appears on another node at no
/// later epoch is a new volume, and the record keeps the old copy. A
/// failover is a new home at a new epoch, rewritten in the same entry, so
/// it's never mistaken for one, before or after the hand-over.
#[test]
fn a_failover_is_not_a_new_volume_elsewhere() {
    let mut state = current();
    state
        .standbys
        .note_placement(&db(), &node("b"), 1, &state.moves);
    assert!(!state.standbys.get(&db()).unwrap().held_back());
    apply(&mut state, &change()).unwrap();
    state
        .standbys
        .note_placement(&db(), &node("b"), 1, &state.moves);
    assert!(!state.standbys.get(&db()).unwrap().held_back());
}

/// #3453: while the record holds the copy of a volume the app was started
/// afresh without, nobody fails it over onto that copy, back on its old
/// home included: not the leader, not an operator, and the council refuses
/// an entry that says otherwise. The refusal says the current volume has no
/// standby, and how to give it one, in order.
#[test]
fn a_failover_onto_a_copy_from_before_a_fresh_start_is_refused() {
    for (home, epoch) in [("c", 0), ("a", 0)] {
        let mut state = current();
        state
            .standbys
            .note_placement(&db(), &node("c"), 0, &state.moves);
        state.scheduling.get_mut(&db()).unwrap()[0].node_id = node(home);
        state
            .standbys
            .note_placement(&db(), &node(home), epoch, &state.moves);
        let refused = manual(&state, &db(), None).unwrap_err();
        assert!(
            matches!(refused, FailoverRefusal::StartedAfresh { .. }),
            "on {home}: {refused}"
        );
        let said = refused.to_string();
        for part in [
            "started afresh on c",
            "has no standby",
            "neither copy takes over",
            "with root on b",
        ] {
            assert!(said.contains(part), "no {part:?}: {said}");
        }
        let out = said.find("copy the old volume's files out").expect(&said);
        assert!(out < said.find("drop `[standby]`").expect(&said), "{said}");
        assert!(candidates(&state, false).is_empty());
        for automatic in [false, true] {
            let entry = FailoverChange {
                from: node(home),
                automatic,
                ..change()
            };
            assert_eq!(admit(&state, &entry).unwrap_err(), refused);
        }
        // What `wtf` and `inspect` ask.
        let evidence = crate::standby::evidence::failover_evidence(
            &state,
            &db(),
            fresh_heard(),
            &Default::default(),
            None,
        );
        assert_eq!(evidence.no_failover.as_deref(), Some(said.as_str()));
    }
}

/// `relish volumes failover` names the app, and the node when it wants to
/// be sure: only the standby holding the cut will do.
#[test]
fn an_operators_failover_goes_to_the_standby_holding_the_cut() {
    let state = current();
    let change = manual(&state, &db(), None).unwrap();
    assert_eq!((&change.from, &change.to), (&node("a"), &node("b")));
    assert_eq!(change.cut, "g1-2");
    assert!(!change.automatic);
    assert!(manual(&state, &db(), Some(&node("b"))).is_ok());
    let error = manual(&state, &db(), Some(&node("c"))).unwrap_err();
    assert!(error.to_string().contains("holds cut g1-2"), "{error}");
    let mut seeding = current();
    let record = seeding.standbys.records.get_mut(&db()).unwrap();
    record.phase = StandbyPhase::Seeding;
    record.last_whole_cut = None;
    assert!(matches!(
        manual(&seeding, &db(), None),
        Err(FailoverRefusal::NoUsableCut { .. })
    ));
    assert!(matches!(
        manual(&state, &AppId::new("web", "default"), None),
        Err(FailoverRefusal::NoStandby(_))
    ));
}

/// Review of #3288: while a replacement standby seeds, the last whole cut
/// is still on the node that received it, and a failover may start from it
/// there; once handed over, the new home holds the newest whole cut of its
/// own volume, and can't fail over onto itself.
#[test]
fn a_failover_starts_from_the_last_whole_cut_while_a_new_standby_seeds() {
    let mut state = current();
    {
        let record = state.standbys.records.get_mut(&db()).unwrap();
        record.node = Some(node("c"));
        record.phase = StandbyPhase::Seeding;
        record.generation = 2;
        record.last_cut = None;
    }
    let found = candidates(&state, true);
    assert_eq!(found.len(), 1);
    assert_eq!((&found[0].to, found[0].generation), (&node("b"), 1));
    apply(&mut state, &change()).unwrap();
    let after = state.standbys.get(&db()).unwrap();
    assert_eq!(after.last_whole_cut.as_ref().unwrap().cut.name, "g1-2");
    assert!(usable_for(&state, after, &node("b"), 1).is_none());
}

/// #3298: a record held back keeps the last copy of a volume the app no
/// longer runs on. The leader never fails such an app over by itself:
/// that would throw the new volume away. An operator may.
#[test]
fn a_held_back_standby_is_failed_over_only_by_an_operator() {
    let mut state = current();
    state
        .standbys
        .records
        .get_mut(&db())
        .unwrap()
        .new_volume_in_place = Some(crate::standby::types::NewVolumeInPlace {
        node: node("a"),
        volume: "/data".into(),
        at_unix_ms: 1,
    });
    assert!(candidates(&state, true).is_empty());
    assert_eq!(candidates(&state, false).len(), 1);
    assert!(manual(&state, &db(), None).is_ok());
}

fn fresh_heard() -> u64 {
    // The cut was taken at 1 000 000; the home was heard from two minutes
    // later.
    1_120_000
}

/// #3385: `max_loss` is the limit. The leader fails over by itself only
/// when the copy's age at the home's last word plus the minute the home may
/// go on writing under its lease fit the window; a second past it, or a
/// week, is the operator's to use.
#[test]
fn the_leader_fails_over_only_when_the_whole_possible_loss_fits_the_window() {
    let state = current();
    let change = candidates(&state, true).remove(0);
    let judged = |heard| withheld(&state, &change, heard, TargetFencing::Fences);
    let (taken, window) = (1_000_000, 300_000);
    let lease = LEASE.as_millis() as u64;
    assert_eq!(judged(fresh_heard()), None);
    assert_eq!(judged(taken + window - lease), None);
    assert!(matches!(
        judged(taken + window - lease + 1),
        Some(Withheld::CopyTooOld { .. })
    ));
    let refused = judged(taken + window).unwrap();
    assert_eq!(
        refused,
        Withheld::CopyTooOld {
            age_ms: window,
            max_loss_ms: window
        }
    );
    // The words carry the sum, so an operator can check it.
    let said = refused.to_string();
    for part in ["5m old", "1m more", "up to 6m of writes", "max_loss of 5m"] {
        assert!(said.contains(part), "{part}: {said}");
    }
    let week = 7 * 24 * 3600 * 1000;
    assert!(
        judged(taken + week).unwrap().to_string().contains("168h"),
        "a week-old copy"
    );
    // An operator may still.
    assert!(manual(&state, &db(), None).is_ok());
}

/// #3385: the council holds the limit too, whatever the leader judged: a
/// window lowered while the failover was on its way, or a leader that got
/// it wrong. An operator's failover is taken, and its record says it's past
/// the window.
#[test]
fn the_council_refuses_an_automatic_failover_that_may_lose_more_than_the_window() {
    let edge = 1_000_000 + 240_000;
    let at = |heard, automatic| FailoverChange {
        home_heard_unix_ms: heard,
        at_unix_ms: 1_500_000,
        automatic,
        ..change()
    };
    assert_eq!(admit(&current(), &at(Some(edge), true)), Ok(false));
    let refused = admit(&current(), &at(Some(edge + 1), true)).unwrap_err();
    assert_eq!(
        refused,
        FailoverRefusal::OverWindow {
            app: "default/db".into(),
            loss_ms: 300_001,
            max_loss_ms: 300_000,
        }
    );
    assert!(refused.to_string().contains("up to 5m 1s"), "{refused}");
    // Nobody knows when the home was last heard from: it counts to now.
    assert!(matches!(
        admit(&current(), &at(None, true)),
        Err(FailoverRefusal::OverWindow {
            loss_ms: 500_000,
            ..
        })
    ));
    let mut state = current();
    let by_hand = at(Some(edge + 1), false);
    apply(&mut state, &by_hand).unwrap();
    let record = state.moves.latest_for(&replica()).unwrap();
    assert!(record.failover.as_ref().unwrap().over_window());
}

/// A week-old copy the standby that just came back briefly still holds,
/// while a new standby seeds: not the leader's to fail over onto.
#[test]
fn a_copy_kept_while_a_new_standby_seeds_is_left_to_the_operator() {
    let mut state = current();
    {
        let record = state.standbys.records.get_mut(&db()).unwrap();
        record.node = Some(node("c"));
        record.phase = StandbyPhase::Seeding;
        record.generation = 2;
        record.last_cut = None;
    }
    let change = candidates(&state, true).remove(0);
    assert_eq!(
        withheld(&state, &change, fresh_heard(), TargetFencing::Fences),
        Some(Withheld::NotSettled)
    );
    assert!(manual(&state, &db(), None).is_ok());
}

/// Review of #3292, item 4: a home cordoned by hand, draining, or held by
/// an OS rollout or an upgrade is planned downtime, and waits; Smoker's
/// node-drain fault isn't.
#[test]
fn a_planned_downtime_waits_rather_than_fail_over() {
    use crate::cluster::cordon::CordonReason;
    for reason in [
        CordonReason::Operator,
        CordonReason::Drain,
        CordonReason::Upgrade,
        CordonReason::OsRollout,
    ] {
        let mut state = current();
        state.cordons.set("a", reason, "someone", 1);
        let change = candidates(&state, true).remove(0);
        assert_eq!(
            withheld(&state, &change, fresh_heard(), TargetFencing::Fences),
            Some(Withheld::HomeCordoned("a".into())),
            "{reason:?}"
        );
    }
    let mut state = current();
    state.cordons.set("a", CordonReason::Fault, "smoker", 1);
    let change = candidates(&state, true).remove(0);
    assert_eq!(
        withheld(&state, &change, fresh_heard(), TargetFencing::Fences),
        None
    );
}

/// #3291: never onto a node that can't stop the app if its owner dies, or
/// hasn't said; a manual app is the operator's.
#[test]
fn the_leader_fails_over_only_onto_a_node_that_fences_and_never_a_manual_app() {
    let state = current();
    let change = candidates(&state, true).remove(0);
    assert_eq!(
        withheld(&state, &change, fresh_heard(), TargetFencing::CannotFence),
        Some(Withheld::TargetCannotFence("b".into()))
    );
    // #3363: no report yet holds the failover back too, but as a wait.
    assert_eq!(
        withheld(
            &state,
            &change,
            fresh_heard(),
            TargetFencing::NotReportedYet
        ),
        Some(Withheld::TargetNotReported("b".into()))
    );
    let mut manual_app = current();
    manual_app
        .apps
        .get_mut(&db())
        .unwrap()
        .standby
        .as_mut()
        .unwrap()
        .failover = crate::standby::FailoverMode::Manual;
    let change = candidates(&manual_app, false).remove(0);
    assert_eq!(
        withheld(&manual_app, &change, fresh_heard(), TargetFencing::Fences),
        Some(Withheld::Manual)
    );
}

/// #3363: a leader that hasn't heard the standby's node yet waits for its
/// report and says so; only a node that says it can't fence, or a reason
/// the report won't change, is an operator's to act on.
#[test]
fn a_standby_not_heard_from_yet_is_a_wait_not_a_refusal() {
    let state = current();
    let change = candidates(&state, true).remove(0);
    let waiting = withheld(
        &state,
        &change,
        fresh_heard(),
        TargetFencing::NotReportedYet,
    )
    .unwrap();
    assert!(waiting.waits_for_report());
    let said = waiting.to_string();
    assert!(said.contains("hasn't reported yet"), "{said}");
    assert!(!said.contains("hasn't said it can"), "{said}");
    let refused = withheld(&state, &change, fresh_heard(), TargetFencing::CannotFence).unwrap();
    assert!(!refused.waits_for_report());
    assert!(
        refused.to_string().contains("b can't stop the app"),
        "{refused}"
    );
    assert!(!Withheld::Manual.waits_for_report());
}

/// Review of #3363: a node alive in gossip whose reports never reach the
/// leader isn't waited for silently forever. Past its grace it's a
/// problem to look into, named as one, and still no failover onto it.
#[test]
fn a_standby_whose_reports_are_overdue_is_named_as_a_problem() {
    let state = current();
    let change = candidates(&state, true).remove(0);
    let overdue = withheld(
        &state,
        &change,
        fresh_heard(),
        TargetFencing::Overdue { overdue_secs: 95 },
    )
    .unwrap();
    assert_eq!(
        overdue,
        Withheld::TargetReportOverdue {
            node: "b".into(),
            overdue_secs: 95
        }
    );
    assert!(!overdue.waits_for_report());
    assert!(!overdue.by_hand_possible());
    let said = overdue.to_string();
    assert!(
        said.contains("b hasn't sent the leader its capability report"),
        "{said}"
    );
    assert!(said.contains("1m 35s"), "{said}");
    assert!(said.contains("check its Bun"), "{said}");
    // Every fencing reason holds the manual path back too; the others
    // don't.
    for blocks in [
        Withheld::TargetCannotFence("b".into()),
        Withheld::TargetNotReported("b".into()),
    ] {
        assert!(!blocks.by_hand_possible(), "{blocks}");
    }
    assert!(Withheld::Manual.by_hand_possible());
    assert!(Withheld::HomeCordoned("a".into()).by_hand_possible());
}

/// Review of #3363: what the leader's reports say of each node's fencing.
/// A capability report wins; a node with none past its deadline is
/// overdue by how long; any other node hasn't reported yet.
#[test]
fn the_fencing_map_reads_reports_and_their_deadlines() {
    let now = tokio::time::Instant::now();
    let mut reports = crate::reporting::aggregator::AggregatedState::default();
    for (node, fences) in [("a", true), ("b", false)] {
        reports.capabilities.insert(
            NodeId::new(node),
            crate::reporting::types::NodeCapabilityReport {
                node_id: NodeId::new(node),
                capabilities: crate::meat::cluster_state::NodeCapabilities {
                    writer_lease: fences,
                    ..Default::default()
                },
                egress_enforcement: Vec::new(),
                egress_degraded: false,
                egress_affected_workloads: Vec::new(),
            },
        );
    }
    reports
        .capability_overdue_since
        .insert(NodeId::new("c"), now - Duration::from_secs(12));
    let known = fencing_map(&reports, now);
    let of = |node: &str| TargetFencing::of(&known, &NodeId::new(node));
    assert_eq!(of("a"), TargetFencing::Fences);
    assert_eq!(of("b"), TargetFencing::CannotFence);
    assert_eq!(of("c"), TargetFencing::Overdue { overdue_secs: 12 });
    assert_eq!(of("d"), TargetFencing::NotReportedYet);
}

/// Review of #3363: `relish wtf`'s `failover-withheld` reads this. A
/// standby that can't fence, or whose reports are overdue, is named; one
/// not heard from yet within its grace is a wait, and isn't.
#[test]
fn failover_evidence_names_a_standby_that_cant_fence() {
    let state = current();
    let with = |fencing: TargetFencing| {
        let known = std::collections::HashMap::from([(NodeId::new("b"), fencing)]);
        crate::standby::evidence::failover_evidence(&state, &db(), fresh_heard(), &known, None)
            .withheld
    };
    assert_eq!(with(TargetFencing::Fences), None);
    assert!(
        with(TargetFencing::CannotFence)
            .unwrap()
            .contains("b can't stop the app")
    );
    assert!(
        with(TargetFencing::Overdue { overdue_secs: 60 })
            .unwrap()
            .contains("check its Bun")
    );
    assert_eq!(with(TargetFencing::NotReportedYet), None);

    // What a failover by hand would be told, by the same rules.
    let by_hand = |state: &DesiredState, fencing: TargetFencing, live: &[&str]| {
        let known = std::collections::HashMap::from([(NodeId::new("b"), fencing)]);
        let live = live.iter().map(ToString::to_string).collect();
        crate::standby::evidence::failover_evidence(
            state,
            &db(),
            fresh_heard(),
            &known,
            Some(&live),
        )
        .no_failover
    };
    assert_eq!(by_hand(&state, TargetFencing::Fences, &["b"]), None);
    assert!(
        by_hand(&state, TargetFencing::CannotFence, &["b"])
            .unwrap()
            .contains("b can't stop the app")
    );
    assert!(
        by_hand(&state, TargetFencing::Fences, &["c"])
            .unwrap()
            .contains("b, which holds the copy, is out of the cluster")
    );
    let mut elsewhere = state.clone();
    elsewhere.scheduling.get_mut(&db()).unwrap()[0].node_id = NodeId::new("c");
    assert!(
        by_hand(&elsewhere, TargetFencing::Fences, &["b", "c"])
            .unwrap()
            .contains("its standby copies a, not c")
    );
}

/// `current()` after a planned move of `db` from `a` to `c` was cancelled:
/// the replica is back on `a` at epoch 1, and the standby record re-seeds
/// there, on `b` again, keeping the whole copy of epoch 0.
fn after_a_cancelled_move() -> DesiredState {
    let mut state = current();
    let mut cancelled = state.moves.latest_for(&replica()).cloned();
    assert!(cancelled.is_none());
    state.moves.last_id += 1;
    let id = crate::moves::MoveId(state.moves.last_id);
    let template = {
        let mut probe = current();
        probe.moves.record_failover(
            &replica(),
            &node("a"),
            &node("c"),
            0,
            String::new(),
            vec!["/data".into()],
            false,
            "alice",
            crate::moves::types::FailoverFacts {
                cut: StandbyCut {
                    name: "x".into(),
                    sequence: 1,
                    taken_at_unix_ms: 0,
                    recorded_at_unix_ms: 0,
                    epoch: 0,
                    bytes: 0,
                    volume_ids: Default::default(),
                },
                generation: 1,
                automatic: false,
                max_loss_ms: 0,
                cut_age_ms: 0,
                loss_bound_ms: 0,
                home_dead_for_ms: None,
            },
            1,
        );
        probe.moves.latest_for(&replica()).cloned().unwrap()
    };
    cancelled = Some(crate::moves::MoveRecord {
        id,
        mode: MoveMode::Cold,
        phase: MovePhase::Cancelled,
        cause: crate::moves::MoveCause::Drain { node: "a".into() },
        failover: None,
        ..template
    });
    state.moves.records.insert(id, cancelled.unwrap());
    state.moves.epochs.insert(replica(), 1);
    let record = state.standbys.records.get_mut(&db()).unwrap();
    record.epoch = 1;
    record.generation = 2;
    record.phase = StandbyPhase::Seeding;
    record.last_cut = None;
    state
}

/// Review of #3292, H1: a home that dies after a drain's move was
/// cancelled still fails over onto the copy of the volume it never left,
/// automatically and by hand. A move that activated in between breaks the
/// bridge.
#[test]
fn a_cancelled_move_leaves_the_copy_usable() {
    let state = after_a_cancelled_move();
    let found = candidates(&state, true);
    assert_eq!(found.len(), 1, "{found:?}");
    let change = &found[0];
    assert_eq!((change.epoch, change.cut.as_str()), (1, "g1-2"));
    assert_eq!(
        withheld(&state, change, fresh_heard(), TargetFencing::Fences),
        None
    );
    assert!(manual(&state, &db(), None).is_ok());
    let mut state = state;
    apply(&mut state, change).unwrap();
    assert_eq!(state.moves.epoch(&replica()), 2);

    let mut activated = after_a_cancelled_move();
    let id = activated.moves.latest_for(&replica()).unwrap().id;
    activated.moves.records.get_mut(&id).unwrap().phase = MovePhase::Completed;
    assert!(candidates(&activated, false).is_empty());
    let refused = manual(&activated, &db(), None).unwrap_err().to_string();
    assert!(refused.contains("epoch 0"), "{refused}");
    assert!(!refused.contains("no node holds"), "{refused}");
}

/// Review of #3292, item 3: a failover whose new home never starts the
/// copy (the cut gone, a disk fault) is held for recovery after the move's
/// start deadline, like any move past activation. It then counts no more
/// against [`MAX_FAILOVERS_AT_ONCE`], holds the replica until an operator
/// resolves it, and `relish wtf` names it.
#[test]
fn a_failover_that_never_starts_needs_recovery_and_stops_counting() {
    let mut state = current();
    apply(&mut state, &change()).unwrap();
    state.scheduling.insert(
        db(),
        vec![Placement {
            node_id: node("b"),
            resources: Resources::default(),
            ordinal: 0,
        }],
    );
    assert_eq!(in_flight(&state), 1);
    let record = state.moves.latest_for(&replica()).cloned().unwrap();
    let reports = std::collections::BTreeSet::new();
    let context = |waited_ms| crate::moves::plan::Context {
        reports: &reports,
        spec_fingerprint: Some(record.spec_fingerprint.as_str()),
        placed_on: Some(&record.target),
        source: crate::moves::plan::NodeHealth::Down,
        target: crate::moves::plan::NodeHealth::Up,
        waited_ms,
        now_unix_ms: 2_000_000,
        import: None,
        hashing: None,
        app_stopped: false,
        transfer: None,
        writer_lease: None,
    };
    assert_eq!(crate::moves::plan::next(&record, context(60_000)), None);
    let held =
        crate::moves::plan::next(&record, context(crate::moves::plan::START_DEADLINE_MS + 1))
            .unwrap();
    assert!(
        matches!(held, crate::moves::MoveChange::RecoveryRequired { .. }),
        "{held:?}"
    );
    state
        .moves
        .apply(&held, &crate::moves::types::tests_admission())
        .unwrap();
    assert_eq!(in_flight(&state), 0);
    assert!(
        candidates(&state, false).is_empty(),
        "the move holds the replica"
    );
    let evidence = crate::standby::evidence::failover_evidence(
        &state,
        &db(),
        2_000_000,
        &Default::default(),
        None,
    );
    assert!(evidence.no_failover.is_some());
    let stuck = evidence.stuck.unwrap();
    assert_eq!(stuck.target, "b");
    assert!(stuck.reason.unwrap().contains("hasn't said it started"));
}

/// Gate lanes' review: what a failover loses is the writes between the
/// cut and the home's last contact with the leader, both on the leader's
/// clock, not the cut's age at activation, which includes the two minutes
/// spent waiting for the home to be called dead, when nothing was written.
/// A 3-minute window kept is not flagged over it.
#[test]
fn the_loss_is_judged_up_to_the_homes_last_contact_not_the_activation() {
    let mut state = current();
    state
        .apps
        .get_mut(&db())
        .unwrap()
        .standby
        .as_mut()
        .unwrap()
        .max_loss = "3m".parse().unwrap();
    // The cut at 1 000 000; the home last heard from 60 s later; the
    // failover four minutes after that.
    let late = FailoverChange {
        home_heard_unix_ms: Some(1_060_000),
        at_unix_ms: 1_300_000,
        ..change()
    };
    apply(&mut state, &late).unwrap();
    let facts = state
        .moves
        .latest_for(&replica())
        .unwrap()
        .failover
        .clone()
        .unwrap();
    // Up to the home's last word, plus what it may still have written
    // under its last lease before its owner killed the app.
    assert_eq!(facts.loss_bound_ms, 60_000 + LEASE.as_millis() as u64);
    assert_eq!(facts.cut_age_ms, 300_000);
    assert!(!facts.over_window());
    // Without a last contact (a leader that never heard the home), the
    // bound is the age at activation.
    let mut state = current();
    apply(
        &mut state,
        &FailoverChange {
            home_heard_unix_ms: None,
            ..change()
        },
    )
    .unwrap();
    let facts = state
        .moves
        .latest_for(&replica())
        .unwrap()
        .failover
        .clone()
        .unwrap();
    assert_eq!(facts.loss_bound_ms, facts.cut_age_ms);
}
