//! What's wrong with the node that holds an app's managed volume (#3485).
//!
//! A replica with a managed volume runs where its data is, or nowhere. When
//! that node can't take it, the scheduler leaves it waiting, and only the
//! leader's scheduling pass knows why: it's the one that looked. So the pass
//! keeps what it found here, in the leader's memory, and
//! `GET /v1/diagnostics/apps` reads it from there. Nothing is written to the
//! council: a new leader finds the same out within seconds.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::app::AppSpec;
use crate::council::types::DesiredState;
use crate::meat::NodeId;
use crate::meat::types::AppId;

/// How old the leader's last look may be and still be believed.
///
/// The leader plans a pass every two seconds (`RECONCILE_INTERVAL` in
/// `orchestrate.rs`), whether or not anything changed, so on a healthy
/// cluster, however quiet, the look is two seconds old plus the time one
/// pass takes. Thirty seconds is fifteen passes missed in a row. It's also longer than a pass whose every
/// placement write runs into its five-second limit and is tried again, so a
/// slow leader isn't taken for one whose loop has stopped.
pub const MAX_AGE: Duration = Duration::from_secs(30);

/// Whether something is wrong with a node holding one of an app's managed
/// volumes, as the leader last saw it.
///
/// It says nothing about whether the app waits: a reader sees that from its
/// placements. An app can have a problem and every placement, when the node
/// it's placed on is out of the cluster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum VolumeHomeProblem {
    /// The leader looked and found nothing wrong, or the app has no managed
    /// volume anywhere, or is stopped.
    None,
    /// Something is wrong.
    Problem(HomeProblem),
    /// Nobody can say: the leader hasn't looked yet in its term, its last
    /// look is older than [`MAX_AGE`], or it didn't cover this app. A status
    /// this binary doesn't know reads as this one too. Never take it for
    /// [`None`](Self::None).
    #[serde(other)]
    Unknown,
}

/// The home with a problem whose replica has the lowest ordinal.
///
/// A later release may add fields here, and this one ignores them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeProblem {
    /// The ordinal of the replica whose volume it is.
    pub replica: u32,
    /// The node that holds the volume.
    pub node: String,
    /// What's wrong with the node.
    pub code: HomeProblemCode,
    /// The same in words, to follow "waits for NODE, which holds its volume:
    /// ". Only Reliaburger's own words, never an app's: a reader may print
    /// it as it is, and prints it for a `code` it doesn't know.
    pub message: String,
    /// How many seconds this leader has seen this problem for, up to its
    /// last look: the same `code`, at the same `node`, for the same
    /// `replica` of the app, in every pass since. It's "at least": another
    /// leader may have seen it before, and a new leader or term starts again
    /// at 0, as does a pass that didn't judge the app or a gap between two
    /// passes longer than [`MAX_AGE`].
    pub for_secs: u64,
    /// How many more of the app's replicas have a home with a problem.
    pub more: u32,
}

/// Why a replica can't start on the node that holds its volume.
///
/// A later release may add codes. [`Other`](Self::Other) keeps the word of
/// one this binary doesn't know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HomeProblemCode {
    /// The node is out of the cluster: suspected, Left, Dead or forgotten by
    /// gossip. That's usually a restart or a reboot, with the data still on
    /// its disk (#423). Only decommissioning it says the data is gone.
    Away,
    /// The node is back in the cluster but hasn't said what its labels are,
    /// and the app requires one. Gossip relays that a node is alive before
    /// the node's own first datagram brings its labels (#3454).
    LabelsUnheard,
    /// The node has said what its labels are, and lacks one the app
    /// requires: someone changed its `[node] labels` or the app's
    /// `placement.required`. Neither says where the data should be (#3457).
    LabelsDiffer,
    /// The node is alive but this leader has no fresh report from it: a new
    /// leader, or a report worker that stalled long enough to go stale.
    Unreported,
    /// The node reported it isn't ready, or lacks a capability the app
    /// needs.
    NotReady,
    /// The cordon record holds the node (#2106): it takes no new work, and
    /// starting the app again there is new work.
    Cordoned,
    /// The node is ready but short of room.
    NoRoom,
    /// A code from a later release, as it was written.
    #[serde(untagged)]
    Other(String),
}

impl HomeProblemCode {
    /// Whether the wait normally ends by itself within seconds: the node is
    /// starting, or the leader is new. So how long it has lasted says whether
    /// to worry. Every other code waits for somebody, or for work that ends
    /// its own cordon.
    pub fn usually_ends_by_itself(&self) -> bool {
        match self {
            Self::LabelsUnheard | Self::Unreported | Self::NotReady => true,
            Self::Away | Self::LabelsDiffer | Self::Cordoned | Self::NoRoom | Self::Other(_) => {
                false
            }
        }
    }

    /// What [`HomeProblem::message`] says for this code.
    fn words(&self) -> String {
        match self {
            Self::Away => "it is out of the cluster",
            Self::LabelsUnheard => "it hasn't said yet which labels it has",
            Self::LabelsDiffer => "it doesn't have the labels the app requires",
            Self::Unreported => "it hasn't reported fresh state",
            Self::NotReady => "it isn't ready, or can't run the app",
            Self::Cordoned => "it is cordoned",
            Self::NoRoom => "it doesn't have room for the app",
            Self::Other(word) => word,
        }
        .to_string()
    }
}

/// The homes of one app that have a problem, by the ordinal of the replica
/// whose volume each holds.
pub(crate) type HomeProblems = BTreeMap<u32, (NodeId, HomeProblemCode)>;

impl HomeProblem {
    /// `code` at `node`, which holds the volume of `replica`.
    pub(crate) fn new(replica: u32, node: &str, code: HomeProblemCode) -> Self {
        Self {
            replica,
            node: node.to_string(),
            message: code.words(),
            code,
            for_secs: 0,
            more: 0,
        }
    }

    /// `waits for node-2, which holds its volume: it is cordoned`, as every
    /// reader says it. An app with more than one replica has the replica
    /// named, and how many more wait. A wait that normally ends by itself
    /// says how long it has lasted.
    pub fn describe(&self) -> String {
        let whose = if self.replica > 0 || self.more > 0 {
            format!("the volume of its replica {}", self.replica)
        } else {
            "its volume".to_string()
        };
        let lasted = if self.for_secs > 0 && self.code.usually_ends_by_itself() {
            format!(
                " (for at least {})",
                crate::standby::evidence::short_duration(self.for_secs)
            )
        } else {
            String::new()
        };
        let more = match self.more {
            0 => String::new(),
            1 => ", and 1 more of its replicas waits too".to_string(),
            more => format!(", and {more} more of its replicas wait too"),
        };
        format!(
            "waits for {}, which holds {whose}: {}{lasted}{more}",
            self.node, self.message
        )
    }
}

/// What a reader says about an app short of replicas when nobody can say
/// whether it waits for a home.
const CANT_TELL: &str = "may wait for the node that holds its volume: the leader can't say yet; \
                         ask again in a few seconds";

impl VolumeHomeProblem {
    /// The sentence a reader shows about the app, or `None` when there's
    /// nothing to say. `short` is whether fewer replicas run than the app
    /// wants: only then is "nobody can say" worth a line.
    pub fn explain(&self, short: bool) -> Option<String> {
        match self {
            Self::Problem(problem) => Some(problem.describe()),
            Self::Unknown if short => Some(CANT_TELL.to_string()),
            Self::None | Self::Unknown => None,
        }
    }

    /// The problem, when there is one.
    pub fn problem(&self) -> Option<&HomeProblem> {
        match self {
            Self::Problem(problem) => Some(problem),
            Self::None | Self::Unknown => None,
        }
    }
}

/// What a scheduling pass found about the homes of each app it judged. An app
/// with no problem has an empty entry; one it didn't reach has none.
pub(crate) type Judged = BTreeMap<AppId, HomeProblems>;

/// A problem at one home, and when this leader first saw it.
#[derive(Debug, Clone)]
struct Seen {
    node: NodeId,
    code: HomeProblemCode,
    since: Instant,
}

/// What the leader's last scheduling pass found, kept in its memory only.
#[derive(Debug, Clone)]
pub struct LastLook {
    /// The Raft term the pass was made in. What another term's leader found
    /// isn't this one's to repeat.
    term: u64,
    /// When the pass was made.
    at: Instant,
    /// Every app with a managed volume that the pass judged, with its
    /// problems by the replica's ordinal. One it didn't reach isn't here.
    apps: BTreeMap<AppId, BTreeMap<u32, Seen>>,
}

impl LastLook {
    /// What the pass of `term` found at `at`. A problem that `before`, the
    /// look this one replaces, had as well keeps the time it was first seen:
    /// the same app, replica, node and code. A `before` of another term, or
    /// one too old to answer from, says nothing about the time in between,
    /// so every problem counts from now.
    pub(crate) fn new(term: u64, at: Instant, judged: Judged, before: Option<&Self>) -> Self {
        let before = before.filter(|look| look.holds(term, at));
        let apps = judged
            .into_iter()
            .map(|(app, problems)| {
                let known = before.and_then(|look| look.apps.get(&app));
                let seen = problems
                    .into_iter()
                    .map(|(replica, (node, code))| {
                        let since = known
                            .and_then(|known| known.get(&replica))
                            .filter(|seen| seen.node == node && seen.code == code)
                            .map_or(at, |seen| seen.since);
                        (replica, Seen { node, code, since })
                    })
                    .collect();
                (app, seen)
            })
            .collect();
        Self { term, at, apps }
    }

    /// Whether a leader of `term` may still answer from it at `now`.
    pub(crate) fn holds(&self, term: u64, now: Instant) -> bool {
        self.term == term && now.saturating_duration_since(self.at) <= MAX_AGE
    }

    /// The problem a reader is told about for `app`: the lowest ordinal's, so
    /// every leader answers the same from the same state, with a count of the
    /// others. `Some(None)` when nothing was wrong, and `None` when the pass
    /// didn't judge the app.
    pub(crate) fn problem(&self, app: &AppId) -> Option<Option<HomeProblem>> {
        let problems = self.apps.get(app)?;
        Some(
            problems
                .first_key_value()
                .map(|(replica, seen)| HomeProblem {
                    for_secs: self.at.saturating_duration_since(seen.since).as_secs(),
                    more: u32::try_from(problems.len() - 1).unwrap_or(u32::MAX),
                    ..HomeProblem::new(*replica, &seen.node.0, seen.code.clone())
                }),
        )
    }

    /// A line for the leader's log for each app whose problem is new or has
    /// changed since `before`: the pass runs every two seconds, and a wait
    /// can last for days.
    pub(crate) fn news(&self, before: Option<&Self>) -> Vec<String> {
        let told = |app: &AppId, problem: &HomeProblem| {
            before
                .and_then(|look| look.problem(app)?)
                .is_some_and(|known| {
                    (known.replica, known.node, known.code, known.more)
                        == (
                            problem.replica,
                            problem.node.clone(),
                            problem.code.clone(),
                            problem.more,
                        )
                })
        };
        self.apps
            .keys()
            .filter_map(|app| Some((app, self.problem(app)??)))
            .filter(|(app, problem)| !told(app, problem))
            .map(|(app, problem)| format!("{app} {}", problem.describe()))
            .collect()
    }
}

/// The answer for `app`, given the leader's last look, or `None` when there
/// is none it may answer from.
pub(crate) fn answer(
    desired: &DesiredState,
    app: &AppId,
    spec: &AppSpec,
    look: Option<&LastLook>,
) -> VolumeHomeProblem {
    let homes = super::orchestrate::homes_by_ordinal(desired, app, spec);
    if homes.is_empty() || desired.stopped_apps.contains(app) {
        return VolumeHomeProblem::None;
    }
    match look.and_then(|look| look.problem(app)) {
        Some(None) => VolumeHomeProblem::None,
        // The home has changed since: a move, a failover or a decommission.
        Some(Some(problem))
            if homes
                .get(&problem.replica)
                .is_some_and(|node| node.0 == problem.node) =>
        {
            VolumeHomeProblem::Problem(problem)
        }
        Some(Some(_)) | None => VolumeHomeProblem::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bun::diagnostics::DesiredAppEvidence;

    const CODES: [(HomeProblemCode, &str); 7] = [
        (HomeProblemCode::Away, "away"),
        (HomeProblemCode::LabelsUnheard, "labels_unheard"),
        (HomeProblemCode::LabelsDiffer, "labels_differ"),
        (HomeProblemCode::Unreported, "unreported"),
        (HomeProblemCode::NotReady, "not_ready"),
        (HomeProblemCode::Cordoned, "cordoned"),
        (HomeProblemCode::NoRoom, "no_room"),
    ];

    fn row(problem: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "app": "db", "namespace": "prod", "desired_replicas": 1,
            "scheduled_replicas": 0, "placements": {}, "service_port": null,
            "volume_home_problem": problem,
        })
    }

    fn cordoned() -> serde_json::Value {
        serde_json::json!({
            "status": "problem", "replica": 0, "node": "node-2",
            "code": "cordoned", "message": "it is cordoned", "for_secs": 0, "more": 0,
        })
    }

    #[test]
    fn a_problem_reads_back_as_it_was_written() {
        for (code, word) in CODES {
            let problem = VolumeHomeProblem::Problem(HomeProblem::new(0, "node-2", code));
            let json = serde_json::to_value(&problem).unwrap();
            assert_eq!(json["code"], word);
            assert_eq!(json["status"], "problem");
            let back: VolumeHomeProblem = serde_json::from_value(json).unwrap();
            assert_eq!(back, problem);
        }
        let problem =
            VolumeHomeProblem::Problem(HomeProblem::new(0, "node-2", HomeProblemCode::Cordoned));
        assert_eq!(serde_json::to_value(problem).unwrap(), cordoned());
        let fine = serde_json::to_value(VolumeHomeProblem::None).unwrap();
        assert_eq!(fine, serde_json::json!({ "status": "none" }));
    }

    /// A later release may add a field at any level of the answer.
    #[test]
    fn a_field_this_release_doesnt_know_is_ignored_at_every_level() {
        let mut problem = cordoned();
        problem["since_unix_ms"] = 5.into();
        let mut later = row(problem);
        later["a_later_field"] = serde_json::json!({ "anything": [1] });
        let read: DesiredAppEvidence = serde_json::from_value(later).unwrap();
        let known: DesiredAppEvidence = serde_json::from_value(row(cordoned())).unwrap();
        assert_eq!(read, known);

        let fine = serde_json::json!({ "status": "none", "looked_at": 5 });
        let read: DesiredAppEvidence = serde_json::from_value(row(fine)).unwrap();
        assert_eq!(read.volume_home_problem, VolumeHomeProblem::None);
    }

    /// A later release may add a code or a status. The row still reads, its
    /// neighbours too, and neither one reads as "nothing is wrong".
    #[test]
    fn a_code_or_status_this_release_doesnt_know_never_reads_as_fine() {
        let mut code = cordoned();
        code["code"] = "disk_failing".into();
        code["message"] = "its disk is failing".into();
        let status = serde_json::json!({ "status": "migrating", "to": "node-3" });
        let rows = serde_json::json!([row(code.clone()), row(status), row(cordoned())]);
        let rows: Vec<DesiredAppEvidence> = serde_json::from_value(rows).unwrap();

        let eighth = rows[0].volume_home_problem.problem().unwrap();
        assert_eq!(eighth.code, HomeProblemCode::Other("disk_failing".into()));
        assert_eq!(
            eighth.describe(),
            "waits for node-2, which holds its volume: its disk is failing"
        );
        assert_eq!(
            serde_json::to_value(&rows[0]).unwrap()["volume_home_problem"],
            code
        );
        assert_eq!(rows[1].volume_home_problem, VolumeHomeProblem::Unknown);
        let known = rows[2].volume_home_problem.problem().unwrap();
        assert_eq!(known.code, HomeProblemCode::Cordoned);
    }

    /// The field has no default: a row without it isn't a row that says all
    /// is well.
    #[test]
    fn a_row_without_the_field_is_refused() {
        let mut without = row(cordoned());
        without
            .as_object_mut()
            .unwrap()
            .remove("volume_home_problem");
        assert!(serde_json::from_value::<DesiredAppEvidence>(without).is_err());
    }

    /// Readers print `message` outside `untrusted`, so no app can put words
    /// into it: whatever the app and its namespace are called, it's one of
    /// our sentences, and the sentence around it adds only the node's name.
    #[test]
    fn the_message_holds_only_our_own_words_and_the_nodes_name() {
        for (code, _) in CODES {
            let app = AppId::new("db", "prod");
            let found = HomeProblems::from([(0, (NodeId::new("node-2"), code.clone()))]);
            let judged = Judged::from([(app.clone(), found)]);
            let look = LastLook::new(1, Instant::now(), judged, None);
            let problem = look.problem(&app).unwrap().unwrap();
            assert!(!problem.message.contains("node-2"));
            assert!(
                problem
                    .message
                    .chars()
                    .all(|c| c.is_ascii_alphabetic() || " ',".contains(c)),
                "{}",
                problem.message
            );
            let words = problem.describe();
            assert_eq!(
                words,
                format!(
                    "waits for node-2, which holds its volume: {}",
                    problem.message
                )
            );
        }
    }

    #[test]
    fn the_sentence_names_the_replica_when_the_app_has_several() {
        let problem = |replica, more, for_secs| HomeProblem {
            more,
            for_secs,
            ..HomeProblem::new(replica, "node-2", HomeProblemCode::LabelsUnheard)
        };
        let all = [
            problem(0, 0, 75),
            problem(1, 0, 0),
            problem(0, 1, 4),
            problem(1, 2, 0),
        ]
        .map(|problem| problem.describe());
        assert_eq!(
            all,
            [
                "waits for node-2, which holds its volume: it hasn't said yet which labels it has \
                 (for at least 1m 15s)",
                "waits for node-2, which holds the volume of its replica 1: it hasn't said yet \
                 which labels it has",
                "waits for node-2, which holds the volume of its replica 0: it hasn't said yet \
                 which labels it has (for at least 4s), and 1 more of its replicas waits too",
                "waits for node-2, which holds the volume of its replica 1: it hasn't said yet \
                 which labels it has, and 2 more of its replicas wait too",
            ]
        );
    }

    /// Nobody can say why an app is short: that's worth a line. An app that
    /// runs in full has no use for it, and a real problem is always said.
    #[test]
    fn a_doubt_is_said_only_about_an_app_short_of_replicas() {
        let problem = HomeProblem::new(0, "node-2", HomeProblemCode::NoRoom);
        let known = VolumeHomeProblem::Problem(problem.clone());
        for short in [true, false] {
            assert_eq!(known.explain(short), Some(problem.describe()));
            assert_eq!(VolumeHomeProblem::None.explain(short), None);
        }
        assert_eq!(VolumeHomeProblem::Unknown.explain(false), None);
        let doubt = VolumeHomeProblem::Unknown.explain(true).unwrap();
        assert!(doubt.contains("the leader can't say yet"), "{doubt}");
    }

    /// A healthy leader looks every two seconds, whatever happens in the
    /// cluster, so its answer never comes near the limit.
    #[test]
    fn a_look_holds_for_its_own_term_until_it_is_too_old() {
        let at = Instant::now();
        let look = LastLook::new(4, at, Judged::new(), None);
        assert!(look.holds(4, at));
        assert!(look.holds(4, at + MAX_AGE));
        assert!(!look.holds(4, at + MAX_AGE + Duration::from_secs(1)));
        assert!(!look.holds(5, at), "another term's leader found it");
        assert!(MAX_AGE >= super::super::orchestrate::RECONCILE_INTERVAL * 10);
    }

    /// `code` at `node` for `replica`, as a pass finds it.
    fn found(replica: u32, node: &str, code: HomeProblemCode) -> HomeProblems {
        HomeProblems::from([(replica, (NodeId::new(node), code))])
    }

    /// `for_secs` is how long this leader has seen the same problem: the same
    /// app, replica, node and code. Every code has it, and a pass that finds
    /// the same again doesn't start it again.
    #[test]
    fn a_problem_counts_from_the_first_look_that_saw_it() {
        let app = AppId::new("db", "prod");
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        for (code, _) in CODES {
            let judged = || Judged::from([(app.clone(), found(0, "node-2", code.clone()))]);
            let mut look = LastLook::new(1, start, judged(), None);
            assert_eq!(look.problem(&app).unwrap().unwrap().for_secs, 0);
            for pass in 1..=40 {
                look = LastLook::new(1, at(pass * 2), judged(), Some(&look));
            }
            assert_eq!(
                look.problem(&app).unwrap().unwrap().for_secs,
                80,
                "{code:?}"
            );
        }
    }

    /// Anything else is another problem, and counts from its own first look.
    #[test]
    fn another_replica_node_or_code_is_another_problem() {
        let app = AppId::new("db", "prod");
        let start = Instant::now();
        let later = start + Duration::from_secs(20);
        let first = Judged::from([(app.clone(), found(0, "node-2", HomeProblemCode::NotReady))]);
        let look = LastLook::new(1, start, first, None);
        for changed in [
            found(1, "node-2", HomeProblemCode::NotReady),
            found(0, "node-3", HomeProblemCode::NotReady),
            found(0, "node-2", HomeProblemCode::Unreported),
        ] {
            let judged = Judged::from([(app.clone(), changed)]);
            let next = LastLook::new(1, later, judged, Some(&look));
            assert_eq!(next.problem(&app).unwrap().unwrap().for_secs, 0);
        }

        // The second home's problem keeps its own time while the first's is
        // the one shown, and once it's the only one left.
        let mut both = found(0, "node-2", HomeProblemCode::NotReady);
        both.extend(found(1, "node-3", HomeProblemCode::Cordoned));
        let look = LastLook::new(1, start, Judged::from([(app.clone(), both)]), None);
        let left = Judged::from([(app.clone(), found(1, "node-3", HomeProblemCode::Cordoned))]);
        let next = LastLook::new(1, later, left, Some(&look));
        let problem = next.problem(&app).unwrap().unwrap();
        assert_eq!((problem.replica, problem.for_secs), (1, 20));
    }

    /// A new leader hasn't seen what the last one did, and a leader that
    /// didn't look can't say the problem was there all along.
    #[test]
    fn a_new_term_or_a_gap_starts_the_count_again() {
        let app = AppId::new("db", "prod");
        let start = Instant::now();
        let judged = || Judged::from([(app.clone(), found(0, "node-2", HomeProblemCode::NoRoom))]);
        let secs = |look: &LastLook| look.problem(&app).unwrap().unwrap().for_secs;
        let look = LastLook::new(3, start, judged(), None);

        let soon = start + Duration::from_secs(10);
        assert_eq!(secs(&LastLook::new(3, soon, judged(), Some(&look))), 10);
        assert_eq!(secs(&LastLook::new(4, soon, judged(), Some(&look))), 0);
        let long_after = start + MAX_AGE + Duration::from_secs(1);
        assert_eq!(
            secs(&LastLook::new(3, long_after, judged(), Some(&look))),
            0
        );

        // A pass that didn't judge the app, and one that found it well.
        for between in [
            Judged::new(),
            Judged::from([(app.clone(), HomeProblems::new())]),
        ] {
            let gap = LastLook::new(3, soon, between, Some(&look));
            let next = LastLook::new(3, soon, judged(), Some(&gap));
            assert_eq!(secs(&next), 0);
        }
    }

    /// The leader's log gets a line when a problem is new or changes, not one
    /// every two seconds for as long as the app waits.
    #[test]
    fn a_problem_is_logged_when_it_changes_and_not_on_every_pass() {
        let app = AppId::new("db", "prod");
        let start = Instant::now();
        let look = |secs, problems, before| {
            let judged = Judged::from([(app.clone(), problems)]);
            LastLook::new(1, start + Duration::from_secs(secs), judged, before)
        };
        let unheard = look(0, found(0, "node-2", HomeProblemCode::LabelsUnheard), None);
        assert_eq!(unheard.news(None).len(), 1);
        let later = look(
            4,
            found(0, "node-2", HomeProblemCode::LabelsUnheard),
            Some(&unheard),
        );
        assert!(later.news(Some(&unheard)).is_empty());
        let differs = look(
            6,
            found(0, "node-2", HomeProblemCode::LabelsDiffer),
            Some(&later),
        );
        assert_eq!(
            differs.news(Some(&later)),
            [format!(
                "{app} waits for node-2, which holds its volume: it doesn't have the labels \
                 the app requires"
            )]
        );
        let well = look(8, HomeProblems::new(), Some(&differs));
        assert!(well.news(Some(&differs)).is_empty());
    }
}
