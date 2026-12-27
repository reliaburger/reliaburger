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
    let state = current();
    let before = state.standbys.get(&db()).unwrap();
    assert!(!before.new_volume_elsewhere(&node("b"), 1));
    assert!(before.new_volume_elsewhere(&node("b"), 0));
    let mut state = state;
    apply(&mut state, &change()).unwrap();
    let after = state.standbys.get(&db()).unwrap();
    assert!(!after.new_volume_elsewhere(&node("b"), 1));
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
    assert!(usable_for(after, &node("b"), 1).is_none());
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
