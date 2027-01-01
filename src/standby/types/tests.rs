use super::*;
use proptest::prelude::*;

fn db() -> AppId {
    AppId::new("db", "default")
}

fn node(name: &str) -> NodeId {
    NodeId(name.into())
}

/// The app has a standby and its replica 0 is on `home` at `epoch`.
fn on(home: &str, epoch: u64) -> StandbyAdmission {
    StandbyAdmission {
        has_standby: true,
        placed_on: Some(node(home)),
        epoch,
        volumes: vec!["/data".to_string()],
    }
}

fn assign(home: &str, standby: &str, epoch: u64, at: u64) -> StandbyChange {
    StandbyChange::Assign {
        app: db(),
        home: node(home),
        ordinal: 0,
        epoch,
        node: node(standby),
        fits: true,
        base: None,
        reason: None,
        at_unix_ms: at,
    }
}

fn a_cut(sequence: u64, taken_at: u64, epoch: u64) -> StandbyCut {
    StandbyCut {
        name: format!("g-{sequence}"),
        sequence,
        taken_at_unix_ms: taken_at,
        recorded_at_unix_ms: 0,
        epoch,
        bytes: 10,
        volume_ids: BTreeMap::from([("/data".to_string(), "v1".to_string())]),
    }
}

fn cut(generation: u64, standby: &str, sequence: u64, at: u64) -> StandbyChange {
    StandbyChange::Cut {
        app: db(),
        generation,
        node: node(standby),
        cut: a_cut(sequence, at, 0),
        at_unix_ms: at + 5,
    }
}

fn seeded() -> Standbys {
    let mut standbys = Standbys::default();
    standbys
        .apply(&assign("a", "b", 0, 100), &on("a", 0))
        .unwrap();
    standbys
}

/// Where the record says the app was started afresh, once its replica is
/// placed on `home` at `epoch`.
fn afresh(standbys: &Standbys, home: &str, epoch: u64) -> Option<NodeId> {
    let mut standbys = standbys.clone();
    standbys.note_placement(&db(), &node(home), epoch, &Default::default());
    standbys.get(&db()).unwrap().new_volume_on.clone()
}

/// Review of #3288: a replica on another node at no later epoch runs on a
/// new volume, so a node holding a whole copy keeps it, whatever the
/// record's phase; the same home, or no whole copy anywhere, isn't that.
#[test]
fn a_replica_elsewhere_at_the_same_epoch_runs_on_a_new_volume() {
    let mut standbys = seeded();
    assert_eq!(afresh(&standbys, "c", 0), None);
    standbys.apply(&cut(1, "b", 1, 10), &on("a", 0)).unwrap();
    assert_eq!(afresh(&standbys, "c", 0), Some(node("c")));
    assert_eq!(afresh(&standbys, "b", 0), Some(node("b")));
    // At a later epoch whose move the council has forgotten: it can't tell,
    // so it keeps the copy (#3473).
    assert_eq!(afresh(&standbys, "c", 1), Some(node("c")));
    assert_eq!(afresh(&standbys, "a", 0), None);
    // Re-seeding on c, or lost: b's whole cut still counts.
    standbys
        .apply(&assign("a", "c", 0, 20), &on("a", 0))
        .unwrap();
    assert_eq!(afresh(&standbys, "d", 0), Some(node("d")));
    standbys
        .apply(&lose("nothing ready", 30), &on("a", 0))
        .unwrap();
    assert_eq!(afresh(&standbys, "d", 0), Some(node("d")));
}

/// #3453: once the app was started afresh, the record holds the old copy
/// wherever the app goes next: no later placement, assignment or loss ends
/// it, and no cut is recorded over it, back on the old home included. It
/// goes with the record.
#[test]
fn a_fresh_start_is_remembered_until_the_record_goes() {
    let mut standbys = seeded();
    standbys.apply(&cut(1, "b", 1, 10), &on("a", 0)).unwrap();
    for (home, epoch) in [("c", 0), ("d", 1), ("a", 2), ("a", 0)] {
        standbys.note_placement(&db(), &node(home), epoch, &Default::default());
        let record = standbys.get(&db()).unwrap();
        assert_eq!(record.new_volume_on, Some(node("c")), "on {home}@{epoch}");
        assert!(record.held_back());
    }
    let mut stored = serde_json::to_value(standbys.get(&db()).unwrap()).unwrap();
    assert!(serde_json::from_value::<StandbyRecord>(stored.clone()).is_ok());
    stored.as_object_mut().unwrap().remove("new_volume_on");
    let missing = serde_json::from_value::<StandbyRecord>(stored).unwrap_err();
    assert!(missing.to_string().contains("new_volume_on"), "{missing}");
    let refused = standbys
        .apply(&cut(1, "b", 2, 20), &on("a", 0))
        .unwrap_err();
    assert!(
        matches!(refused, StandbyRefusal::StartedAfresh { .. }),
        "{refused}"
    );
    let said = refused.to_string();
    let out = said.find("copy the old volume's files out").expect(&said);
    assert!(out < said.find("drop `[standby]`").expect(&said), "{said}");
    standbys
        .apply(&assign("a", "c", 0, 30), &on("a", 0))
        .unwrap();
    standbys
        .apply(&lose("nothing ready", 40), &on("a", 0))
        .unwrap();
    let record = standbys.get(&db()).unwrap();
    assert_eq!(record.new_volume_on, Some(node("c")));
    assert_eq!(record.last_whole_cut.as_ref().unwrap().cut.name, "g-1");
    assert!(standbys.forget(&db()));
    standbys
        .apply(&assign("c", "b", 0, 50), &on("c", 0))
        .unwrap();
    assert!(!standbys.get(&db()).unwrap().held_back());
}

/// Review of #3288: the newest whole cut and its node outlive a new
/// assignment and a loss, so a failover can still find it, and the record
/// is settled only once the current generation's standby holds one.
#[test]
fn the_last_whole_cut_outlives_a_reseed_and_a_loss() {
    let mut standbys = seeded();
    assert!(!standbys.get(&db()).unwrap().settled());
    standbys.apply(&cut(1, "b", 1, 10), &on("a", 0)).unwrap();
    let record = standbys.get(&db()).unwrap();
    assert!(record.settled());
    assert_eq!(
        record.usable_cut().map(|(node, _)| node.clone()),
        Some(node("b"))
    );

    standbys
        .apply(&assign("a", "c", 0, 20), &on("a", 0))
        .unwrap();
    let reseeding = standbys.get(&db()).unwrap();
    assert!(!reseeding.settled());
    assert_eq!(reseeding.last_cut, None);
    let whole = reseeding.last_whole_cut.clone().unwrap();
    assert_eq!((whole.node, whole.generation), (node("b"), 1));
    assert_eq!(
        reseeding.usable_cut().map(|(node, _)| node.clone()),
        Some(node("b"))
    );

    standbys
        .apply(&lose("nothing ready", 30), &on("a", 0))
        .unwrap();
    let lost = standbys.get(&db()).unwrap();
    assert!(!lost.settled());
    assert_eq!(
        lost.last_whole_cut.as_ref().map(|whole| whole.node.clone()),
        Some(node("b"))
    );

    standbys
        .apply(&assign("a", "c", 0, 40), &on("a", 0))
        .unwrap();
    standbys.apply(&cut(4, "c", 1, 50), &on("a", 0)).unwrap();
    let replaced = standbys.get(&db()).unwrap();
    assert!(replaced.settled());
    assert_eq!(
        replaced
            .last_whole_cut
            .as_ref()
            .map(|whole| whole.node.clone()),
        Some(node("c"))
    );
}

/// Review of #3288, C, and its follow-up: a cut of a volume recreated in
/// place (another identity at the same epoch) never replaces the whole cut
/// of the old one. The council notes it on the record, so the standby stops
/// copying, and every later cut is held back too until the record goes.
#[test]
fn a_cut_of_a_volume_recreated_in_place_is_held_back() {
    let mut standbys = seeded();
    standbys.apply(&cut(1, "b", 1, 10), &on("a", 0)).unwrap();
    let mut wiped = a_cut(2, 20, 0);
    wiped.volume_ids.insert("/data".into(), "v2".into());
    let report = |cut: StandbyCut, generation| StandbyChange::Cut {
        app: db(),
        generation,
        node: node("b"),
        cut,
        at_unix_ms: 25,
    };
    assert!(matches!(
        standbys.apply(&report(wiped.clone(), 1), &on("a", 0)),
        Ok(StandbyApplied::HeldBack(StandbyRefusal::OtherVolume { volume, .. })) if volume == "/data"
    ));
    let record = standbys.get(&db()).unwrap();
    assert_eq!(record.last_cut.as_ref().unwrap().sequence, 1);
    assert_eq!(
        record.new_volume_in_place,
        Some(NewVolumeInPlace {
            node: node("a"),
            volume: "/data".into(),
            at_unix_ms: 25
        })
    );
    assert!(record.held_back());
    // Any later cut is held back, even one of the old identity.
    assert!(matches!(
        standbys.apply(&report(a_cut(3, 30, 0), 1), &on("a", 0)),
        Err(StandbyRefusal::HeldBack { .. })
    ));
    // A new standby keeps the note.
    standbys
        .apply(&assign("a", "c", 0, 40), &on("a", 0))
        .unwrap();
    assert!(standbys.get(&db()).unwrap().new_volume_in_place.is_some());
}

/// A move carries the volume and hands the replica a new epoch: its new
/// identity on the target is the same data.
#[test]
fn a_moved_volume_s_new_identity_is_recorded() {
    let mut standbys = seeded();
    standbys.apply(&cut(1, "b", 1, 10), &on("a", 0)).unwrap();
    standbys
        .apply(&assign("c", "b", 1, 30), &on("c", 1))
        .unwrap();
    let mut moved = a_cut(1, 40, 1);
    moved.volume_ids.insert("/data".into(), "v3".into());
    standbys
        .apply(
            &StandbyChange::Cut {
                app: db(),
                generation: 2,
                node: node("b"),
                cut: moved,
                at_unix_ms: 45,
            },
            &on("c", 1),
        )
        .unwrap();
    let record = standbys.get(&db()).unwrap();
    assert!(record.settled());
    assert_eq!(record.new_volume_in_place, None);
}

/// Follow-up to #3288: a cut that leaves out a volume the last whole cut
/// has is refused, unless the spec no longer declares it.
#[test]
fn a_cut_missing_a_declared_volume_is_refused() {
    let mut standbys = seeded();
    standbys.apply(&cut(1, "b", 1, 10), &on("a", 0)).unwrap();
    let mut partial = a_cut(2, 20, 0);
    partial.volume_ids.clear();
    let report = StandbyChange::Cut {
        app: db(),
        generation: 1,
        node: node("b"),
        cut: partial,
        at_unix_ms: 25,
    };
    assert!(matches!(
        standbys.apply(&report, &on("a", 0)),
        Err(StandbyRefusal::MissingVolume { volume, .. }) if volume == "/data"
    ));
    let mut dropped = on("a", 0);
    dropped.volumes.clear();
    standbys.apply(&report, &dropped).unwrap();
}

#[test]
fn the_seed_deadline_adds_an_hour_to_the_window() {
    assert_eq!(seed_deadline_ms(300_000), 300_000 + 3_600_000);
    assert_eq!(seed_deadline_ms(u64::MAX), u64::MAX);
}

#[test]
fn a_first_assignment_seeds_generation_one() {
    let standbys = seeded();
    let record = standbys.get(&db()).unwrap();
    assert_eq!(record.generation, 1);
    assert_eq!(standbys.last_generation, 1);
    assert_eq!(record.phase, StandbyPhase::Seeding);
    assert_eq!((record.ordinal, record.epoch), (0, 0));
    assert!(record.fits);
    assert_eq!(record.state(1_000_000, 300_000), StandbyState::Seeding);
    assert_eq!(record.usable_cut(), None);
}

#[test]
fn the_same_assignment_changes_nothing_but_its_fit() {
    let mut standbys = seeded();
    standbys.apply(&cut(1, "b", 1, 1_000), &on("a", 0)).unwrap();
    let before = standbys.clone();
    assert_eq!(
        standbys.apply(&assign("a", "b", 0, 9_999), &on("a", 0)),
        Ok(StandbyApplied::Unchanged)
    );
    assert_eq!(standbys, before);
    let mut tight = assign("a", "b", 0, 9_999);
    if let StandbyChange::Assign { fits, .. } = &mut tight {
        *fits = false;
    }
    assert_eq!(
        standbys.apply(&tight, &on("a", 0)),
        Ok(StandbyApplied::Recorded)
    );
    let record = standbys.get(&db()).unwrap();
    assert!(!record.fits);
    assert_eq!(record.generation, 1, "a refit isn't a re-seed");
    assert!(record.last_cut.is_some());
}

#[test]
fn an_assignment_must_match_where_the_replica_is_placed_and_its_epoch() {
    let mut standbys = Standbys::default();
    for admission in [on("c", 0), on("a", 1)] {
        assert!(matches!(
            standbys.apply(&assign("a", "b", 0, 1), &admission),
            Err(StandbyRefusal::NotPlaced { .. })
        ));
    }
    let unplaced = StandbyAdmission {
        has_standby: true,
        placed_on: None,
        epoch: 0,
        volumes: vec!["/data".to_string()],
    };
    assert!(standbys.apply(&assign("a", "b", 0, 1), &unplaced).is_err());
    assert!(standbys.records.is_empty());
    assert_eq!(standbys.last_generation, 0);
}

#[test]
fn a_cut_makes_it_current_and_ages_into_stale_before_it_is_too_old() {
    let mut standbys = seeded();
    assert_eq!(
        standbys.apply(&cut(1, "b", 1, 1_000), &on("a", 0)),
        Ok(StandbyApplied::Recorded)
    );
    let record = standbys.get(&db()).unwrap();
    assert_eq!(record.phase, StandbyPhase::Current);
    assert_eq!(record.last_cut.as_ref().unwrap().recorded_at_unix_ms, 1_005);
    assert_eq!(record.cut_age_ms(61_000), Some(60_000));
    // #3385: in a 5m window a copy is late at 2m 50s, before the 4m it's
    // still good for.
    assert_eq!(record.state(171_000, 300_000), StandbyState::Current);
    assert_eq!(record.state(171_001, 300_000), StandbyState::Stale);
    let (holder, usable) = record.usable_cut().unwrap();
    assert_eq!(holder, &node("b"));
    assert_eq!(usable.sequence, 1);
}

/// Review of #3259: a home clock a day ahead can't make its cut look fresh,
/// or block the cuts after it.
#[test]
fn a_home_clock_ahead_is_clamped_and_cuts_order_by_sequence() {
    let mut standbys = seeded();
    let day = 86_400_000;
    let ahead = StandbyChange::Cut {
        app: db(),
        generation: 1,
        node: node("b"),
        cut: a_cut(1, 10_000 + day, 0),
        at_unix_ms: 10_000,
    };
    standbys.apply(&ahead, &on("a", 0)).unwrap();
    let recorded = standbys.get(&db()).unwrap().last_cut.clone().unwrap();
    assert_eq!(recorded.taken_at_unix_ms, 10_000);
    // The next cut, with an honest clock, still lands.
    standbys
        .apply(&cut(1, "b", 2, 20_000), &on("a", 0))
        .unwrap();
    assert_eq!(
        standbys
            .get(&db())
            .unwrap()
            .last_cut
            .as_ref()
            .unwrap()
            .sequence,
        2
    );
}

#[test]
fn a_new_node_home_or_epoch_starts_a_new_generation_from_nothing() {
    for (home, standby, epoch) in [("a", "c", 0), ("c", "b", 0), ("a", "b", 1)] {
        let mut standbys = seeded();
        standbys.apply(&cut(1, "b", 1, 1_000), &on("a", 0)).unwrap();
        standbys
            .apply(&assign(home, standby, epoch, 2_000), &on(home, epoch))
            .unwrap();
        let record = standbys.get(&db()).unwrap();
        assert_eq!(record.generation, 2, "{home} {standby} {epoch}");
        assert_eq!(record.phase, StandbyPhase::Seeding);
        assert_eq!(record.last_cut, None);
    }
}

#[test]
fn a_cut_for_an_older_generation_another_node_or_epoch_is_refused() {
    let mut standbys = seeded();
    standbys
        .apply(&assign("a", "c", 0, 200), &on("a", 0))
        .unwrap();
    let before = standbys.clone();
    for late in [
        cut(1, "b", 1, 1_000),
        cut(2, "b", 1, 1_000),
        cut(1, "c", 1, 1_000),
    ] {
        assert!(
            matches!(
                standbys.apply(&late, &on("a", 0)),
                Err(StandbyRefusal::Superseded { .. })
            ),
            "{late:?}"
        );
    }
    let mut other_epoch = cut(2, "c", 1, 1_000);
    if let StandbyChange::Cut { cut, .. } = &mut other_epoch {
        cut.epoch = 7;
    }
    assert!(matches!(
        standbys.apply(&other_epoch, &on("a", 0)),
        Err(StandbyRefusal::OtherEpoch { .. })
    ));
    // The replica moved on: its home's cuts don't count any more.
    assert!(matches!(
        standbys.apply(&cut(2, "c", 1, 1_000), &on("d", 1)),
        Err(StandbyRefusal::NotPlaced { .. })
    ));
    assert_eq!(standbys, before);
    assert!(standbys.apply(&cut(2, "c", 1, 1_000), &on("a", 0)).is_ok());
}

#[test]
fn a_cut_no_later_in_the_sequence_is_refused_and_a_repeat_is_a_no_op() {
    let mut standbys = seeded();
    standbys.apply(&cut(1, "b", 2, 1_000), &on("a", 0)).unwrap();
    assert_eq!(
        standbys.apply(&cut(1, "b", 2, 1_000), &on("a", 0)),
        Ok(StandbyApplied::Unchanged)
    );
    assert!(matches!(
        standbys.apply(&cut(1, "b", 1, 5_000), &on("a", 0)),
        Err(StandbyRefusal::NotNewer { .. })
    ));
    assert!(standbys.apply(&cut(1, "b", 3, 900), &on("a", 0)).is_ok());
}

#[test]
fn a_standby_is_never_assigned_to_its_home_or_to_an_app_without_one() {
    let mut standbys = Standbys::default();
    assert!(matches!(
        standbys.apply(&assign("a", "a", 0, 1), &on("a", 0)),
        Err(StandbyRefusal::OnItsHome { .. })
    ));
    let refused = StandbyAdmission {
        has_standby: false,
        ..on("a", 0)
    };
    assert!(matches!(
        standbys.apply(&assign("a", "b", 0, 1), &refused),
        Err(StandbyRefusal::NoStandby(_))
    ));
    assert!(standbys.records.is_empty());
}

fn lose(reason: &str, at: u64) -> StandbyChange {
    StandbyChange::Lose {
        app: db(),
        home: node("a"),
        ordinal: 0,
        epoch: 0,
        reason: reason.to_string(),
        at_unix_ms: at,
    }
}

#[test]
fn losing_forgets_the_node_and_cut_and_a_late_cut_lands_nowhere() {
    let mut standbys = seeded();
    standbys.apply(&cut(1, "b", 1, 1_000), &on("a", 0)).unwrap();
    let gone = lose("b is dead, and no other node can hold it", 3_000);
    standbys.apply(&gone, &on("a", 0)).unwrap();
    let record = standbys.get(&db()).unwrap();
    assert_eq!(record.phase, StandbyPhase::Lost);
    assert_eq!((record.node.clone(), record.last_cut.clone()), (None, None));
    assert_eq!(record.generation, 2);
    assert_eq!(record.state(3_000, 1), StandbyState::Lost);
    assert_eq!(
        standbys.apply(&gone, &on("a", 0)),
        Ok(StandbyApplied::Unchanged)
    );
    assert!(standbys.apply(&cut(1, "b", 2, 2_000), &on("a", 0)).is_err());
    standbys
        .apply(&assign("a", "c", 0, 4_000), &on("a", 0))
        .unwrap();
    assert_eq!(standbys.get(&db()).unwrap().generation, 3);
}

#[test]
fn a_long_reason_is_cut_at_a_character_boundary_and_compares_cut() {
    let mut standbys = Standbys::default();
    let reason = "é".repeat(MAX_REASON_BYTES);
    standbys.apply(&lose(&reason, 1), &on("a", 0)).unwrap();
    let kept = standbys.get(&db()).unwrap().reason.clone().unwrap();
    assert!(kept.len() <= MAX_REASON_BYTES);
    assert_eq!(kept, bounded(&reason));
    assert_eq!(
        standbys.apply(&lose(&reason, 2), &on("a", 0)),
        Ok(StandbyApplied::Unchanged)
    );
}

#[test]
fn records_survive_a_json_round_trip_as_a_list() {
    let mut standbys = seeded();
    standbys.apply(&cut(1, "b", 1, 1_000), &on("a", 0)).unwrap();
    let json = serde_json::to_value(&standbys).unwrap();
    assert!(json["records"].is_array(), "{json}");
    assert_eq!(json["last_generation"], 1);
    let back: Standbys = serde_json::from_value(json).unwrap();
    assert_eq!(back, standbys);
}

#[test]
fn too_many_records_are_refused() {
    let mut standbys = Standbys::default();
    for index in 0..MAX_STANDBYS {
        let app = AppId::new(format!("db{index}"), "default");
        let mut record = seeded().get(&db()).cloned().unwrap();
        record.app = app.clone();
        standbys.records.insert(app, record);
    }
    assert!(matches!(
        standbys.apply(&assign("a", "b", 0, 1), &on("a", 0)),
        Err(StandbyRefusal::TooMany(_))
    ));
}

#[derive(Debug, Clone)]
enum Step {
    Assign(u8),
    Cut {
        generation: u64,
        node: u8,
        sequence: u64,
    },
    Lose,
    Clear,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        (0u8..3).prop_map(Step::Assign),
        (1u64..8, 0u8..3, 1u64..6).prop_map(|(generation, node, sequence)| Step::Cut {
            generation,
            node,
            sequence
        }),
        Just(Step::Lose),
        Just(Step::Clear),
    ]
}

proptest! {
    /// Review of #3259: however assignments, losses, clears (a dropped
    /// `[standby]`, a deleted app) and late or repeated cut reports
    /// interleave, a recorded cut is always one its standby received for
    /// the record's own generation, after the record was made, and a
    /// generation is never handed out twice.
    #[test]
    fn a_recorded_cut_always_belongs_to_the_records_generation(
        steps in proptest::collection::vec(step(), 1..40),
    ) {
        let mut standbys = Standbys::default();
        // Every (generation, node) the council has ever assigned, and the
        // cuts each one's node may have received.
        let mut assigned: Vec<(u64, NodeId)> = Vec::new();
        let mut seen_generations = std::collections::BTreeSet::new();
        for (at, step) in steps.into_iter().enumerate() {
            let at = at as u64 + 1;
            let change = match step {
                Step::Assign(target) => assign("a", ["b", "c", "d"][target as usize], 0, at),
                Step::Cut { generation, node: target, sequence } =>
                    cut(generation, ["b", "c", "d"][target as usize], sequence, at),
                Step::Lose => lose("none", at),
                Step::Clear => StandbyChange::Clear { app: db() },
            };
            let before = standbys.clone();
            if standbys.apply(&change, &on("a", 0)).is_err() {
                prop_assert_eq!(&standbys, &before);
            }
            if let Some(record) = standbys.get(&db()) {
                if record.generation != before.get(&db()).map_or(0, |r| r.generation) {
                    prop_assert!(seen_generations.insert(record.generation));
                    if let Some(node) = &record.node {
                        assigned.push((record.generation, node.clone()));
                    }
                }
                if let StandbyChange::Cut { generation, node, .. } = &change
                    && record.last_cut.is_some()
                    && record.last_cut != before.get(&db()).and_then(|r| r.last_cut.clone())
                {
                    prop_assert_eq!(*generation, record.generation);
                    prop_assert_eq!(Some(node), record.node.as_ref());
                    prop_assert!(assigned.contains(&(record.generation, node.clone())));
                }
            }
            prop_assert!(standbys.last_generation >= before.last_generation);
        }
    }
}
