//! A node's move fence: for each replica the node gave up in a move, the
//! highest ownership epoch it gave up (#657).
//!
//! The node writes the fence *before* it stops the replica, and stops the
//! replica before it tells the leader. A replica runs on a node only when
//! the council hands it an epoch above the node's fence for it, so neither a
//! Bun restart nor an assignment that arrives late can start it again.
//!
//! It's a small JSON file, written whole through a synced temporary file and
//! a rename, as `applied-placements.json` is. Moves are rare, so one write
//! per move is cheap.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::types::Replica;

/// The fence's file name in the node's state directory.
pub const FILE_NAME: &str = "move-fence.json";

const SCHEMA: u32 = 1;
const MAX_FENCE_BYTES: u64 = 16 * 1024 * 1024;

/// How many councils a fence remembers having left. A recovery or a
/// restore is rare, so a handful covers any real history.
pub const LEFT_KEPT: usize = 16;

/// Whether council generation `candidate` is provably older than `bound`
/// in the same council's history (#3099 review, round 2): the same root
/// CA and a lower recovery epoch, or the same root, epoch and recovery id
/// but no council id where `bound` has one (the council before its first
/// move). Only a leader whose state lags serves such an answer, and
/// following it would undo the fence: it may place a replica back on a
/// source at an epoch the fence gave up, while the target runs it. A
/// generation that doesn't parse, or differs in root, or has an equal
/// epoch with another recovery id, isn't provably older: that is #694's
/// two recoveries, which no order settles.
///
/// Generations are [`crate::moves::council_generation`]'s
/// `root:recovery_epoch:recovery_id:council_id`, with `-` for an id that
/// isn't set.
pub fn provably_older(candidate: &str, bound: &str) -> bool {
    fn parts(generation: &str) -> Option<(&str, u64, &str, &str)> {
        let mut parts = generation.split(':');
        let root = parts.next()?;
        let epoch = parts.next()?.parse().ok()?;
        let recovery = parts.next()?;
        let council = parts.next()?;
        parts
            .next()
            .is_none()
            .then_some((root, epoch, recovery, council))
    }
    let (Some(candidate), Some(bound)) = (parts(candidate), parts(bound)) else {
        return false;
    };
    let (root, epoch, recovery, council) = candidate;
    let (bound_root, bound_epoch, bound_recovery, bound_council) = bound;
    root == bound_root
        && (epoch < bound_epoch
            || (epoch == bound_epoch
                && recovery == bound_recovery
                && council == "-"
                && bound_council != "-"))
}

/// How long the node must go on hearing one council the fence has left
/// before it follows that council anyway ([`MoveFence::rebind`]). A lagging
/// answer comes from a leader that hasn't applied the latest entry yet, which
/// takes it seconds.
///
/// It's time spent hearing answers, not a number of them, nor the time since
/// the first: a node that stalls and then polls in a burst hears one moment
/// of a lagging leader many times over (#3448).
/// [`MoveGuard::admit`](crate::cluster::move_guard::MoveGuard::admit) counts
/// it.
pub const STALE_REBIND_AFTER: Duration = Duration::from_secs(60);

/// What [`MoveFence::bind`] made of a council generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binding {
    /// The fence already follows this council.
    Same,
    /// The fence now follows this council. It dropped this many entries
    /// that belonged to the council it followed before.
    Bound {
        /// Entries dropped.
        dropped: usize,
    },
    /// The fence left this council already: the answer that named it came
    /// from state older than what the node has seen. Nothing changed, and
    /// the node must not act on it.
    Stale,
}

/// The fence: each replica the node gave up, and the epoch it gave it up at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoveFence {
    /// The council whose epochs these are ([`crate::moves::council_generation`]).
    /// A fence from another council (one restored from an older backup, or
    /// another cluster the node's data directory came from) says nothing
    /// about this one's epochs.
    generation: Option<String>,
    /// The councils the fence followed before, oldest first. Binding is
    /// one-way: the fence never goes back to one of these.
    left: Vec<String>,
    retired: BTreeMap<Replica, u64>,
}

impl MoveFence {
    /// The epoch the node gave the replica up at, if it ever did.
    pub fn retired_at(&self, replica: &Replica) -> Option<u64> {
        self.retired.get(replica).copied()
    }

    /// Whether the node may run the replica at `epoch`: only above the
    /// epoch it gave the replica up at.
    pub fn allows(&self, replica: &Replica, epoch: u64) -> bool {
        self.retired_at(replica)
            .is_none_or(|retired| epoch > retired)
    }

    /// Fence the replica at `epoch`. Returns whether the fence changed: it
    /// never moves down.
    pub fn retire(&mut self, replica: &Replica, epoch: u64) -> bool {
        match self.retired.get(replica) {
            Some(current) if *current >= epoch => false,
            _ => {
                self.retired.insert(replica.clone(), epoch);
                true
            }
        }
    }

    /// Whether the fence names nothing.
    pub fn is_empty(&self) -> bool {
        self.retired.is_empty()
    }

    /// The council the fence's epochs belong to, once it has one.
    pub fn generation(&self) -> Option<&str> {
        self.generation.as_deref()
    }

    /// Bind the fence to `generation`. A fence bound to another council is
    /// emptied: its epochs mean nothing here. Binding is one-way: a council
    /// the fence has left is [`Binding::Stale`], so an answer from lagging
    /// state can't empty the fence twice (#3099).
    pub fn bind(&mut self, generation: &str) -> Binding {
        if self.generation.as_deref() == Some(generation) {
            return Binding::Same;
        }
        if self.left.iter().any(|left| left == generation) {
            return Binding::Stale;
        }
        // A fence that never had a council wrote its entries for this one.
        let Some(previous) = self.generation.replace(generation.to_string()) else {
            return Binding::Bound { dropped: 0 };
        };
        self.left.push(previous);
        if self.left.len() > LEFT_KEPT {
            self.left.remove(0);
        }
        Binding::Bound {
            dropped: std::mem::take(&mut self.retired).len(),
        }
    }

    /// Whether the fence may ever follow `generation` after leaving it: not
    /// when it's [`provably_older`] than the council the fence follows.
    pub fn may_follow(&self, generation: &str) -> bool {
        self.generation
            .as_deref()
            .is_none_or(|bound| !provably_older(generation, bound))
    }

    /// Bind the fence to `generation` even though it left that council
    /// once, and empty it. For a node whose answers have named a council
    /// it left for [`STALE_REBIND_AFTER`]: that is no
    /// lagging answer but the council the cluster now runs (two recoveries
    /// at one epoch, say, #694), and following it forever as stale would
    /// leave the node acting on nothing. Returns how many entries it
    /// dropped.
    ///
    /// Never call it for a generation [`provably_older`] than the bound
    /// one: see [`MoveFence::may_follow`].
    pub fn rebind(&mut self, generation: &str) -> usize {
        debug_assert!(self.may_follow(generation));
        self.left.retain(|left| left != generation);
        match self.bind(generation) {
            Binding::Bound { dropped } => dropped,
            Binding::Same | Binding::Stale => 0,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FenceFile {
    schema: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    left: Vec<String>,
    retired: Vec<Entry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    replica: Replica,
    epoch: u64,
}

/// Why a node's move fence keeps its placement reconciler from acting: what
/// `relish wtf` reports (#3099 review F1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FenceProblem {
    /// The fence file can't be read, so the node acts on nothing: reading
    /// it as empty could start a replica the node gave up.
    Unreadable,
    /// The leader's answers name a council the fence has left. The node
    /// skips them, and follows that council anyway after
    /// [`STALE_REBIND_AFTER`] of hearing nothing else.
    StaleCouncil,
}

// Each node's fence problem and since when (Unix seconds), keyed by node
// name because a test process runs several nodes side by side. The placement
// reconciler records it and the diagnostics endpoint reads it, as
// `moves::serving` does for a source's moves. A `std::sync::Mutex` held only
// for a map lookup or insert, never across an `.await`.
static PROBLEMS: std::sync::LazyLock<std::sync::Mutex<BTreeMap<String, (FenceProblem, u64)>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(BTreeMap::new()));

/// Record how `node`'s fence stands at `now` (Unix seconds): a problem
/// starts (or continues, keeping when it started) a record, `None` ends it.
pub fn record_problem(node: &str, problem: Option<FenceProblem>, now: u64) {
    let mut problems = PROBLEMS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match problem {
        None => {
            problems.remove(node);
        }
        Some(problem) => {
            let since = match problems.get(node) {
                Some((same, since)) if *same == problem => *since,
                _ => now,
            };
            problems.insert(node.to_string(), (problem, since));
        }
    }
}

/// `node`'s fence problem and since when, if it has one.
pub fn problem(node: &str) -> Option<(FenceProblem, u64)> {
    PROBLEMS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(node)
        .copied()
}

/// The fence's path in a node's state directory.
pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(FILE_NAME)
}

/// Read the fence. Only a missing file is an empty fence: a file that can't
/// be read refuses, since treating it as empty could start a replica the
/// node gave up. Blocking I/O.
pub fn load(path: &Path) -> std::io::Result<MoveFence> {
    let Some(file) = crate::durable::read_json_if_exists::<FenceFile>(
        path,
        MAX_FENCE_BYTES,
        crate::durable::Access::Regular,
    )?
    else {
        return Ok(MoveFence::default());
    };
    if file.schema != SCHEMA {
        return Err(std::io::Error::other(format!(
            "move fence {} has schema {}, not {SCHEMA}",
            path.display(),
            file.schema
        )));
    }
    let mut fence = MoveFence {
        generation: file.generation,
        left: file.left,
        ..MoveFence::default()
    };
    for entry in file.retired {
        if fence.retired.insert(entry.replica, entry.epoch).is_some() {
            return Err(std::io::Error::other(format!(
                "move fence {} names a replica twice",
                path.display()
            )));
        }
    }
    Ok(fence)
}

/// Write the fence durably: the file and its directory are synced before
/// this returns, so the node may act on it. Blocking I/O.
pub fn save(path: &Path, fence: &MoveFence) -> std::io::Result<()> {
    let file = FenceFile {
        schema: SCHEMA,
        generation: fence.generation.clone(),
        left: fence.left.clone(),
        retired: fence
            .retired
            .iter()
            .map(|(replica, epoch)| Entry {
                replica: replica.clone(),
                epoch: *epoch,
            })
            .collect(),
    };
    let bytes = serde_json::to_vec(&file)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(&bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    std::fs::File::open(parent)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::types::AppId;

    fn web(ordinal: u32) -> Replica {
        Replica {
            app: AppId::new("web", "default"),
            ordinal,
        }
    }

    #[test]
    fn a_node_with_no_fence_may_run_any_epoch() {
        let fence = MoveFence::default();
        assert!(fence.allows(&web(0), 0));
    }

    #[test]
    fn a_fenced_replica_runs_only_above_its_fence() {
        let mut fence = MoveFence::default();
        assert!(fence.retire(&web(0), 3));
        assert!(!fence.allows(&web(0), 2));
        assert!(!fence.allows(&web(0), 3));
        assert!(fence.allows(&web(0), 4));
        assert!(fence.allows(&web(1), 0), "other ordinals are untouched");
    }

    #[test]
    fn a_fence_never_moves_down() {
        let mut fence = MoveFence::default();
        assert!(fence.retire(&web(0), 5));
        assert!(!fence.retire(&web(0), 2));
        assert!(!fence.retire(&web(0), 5));
        assert_eq!(fence.retired_at(&web(0)), Some(5));
    }

    #[test]
    fn the_fence_survives_a_restart() {
        let root = tempfile::tempdir().unwrap();
        let path = path(root.path());
        let mut fence = MoveFence::default();
        fence.retire(&web(0), 1);
        fence.retire(&web(2), 7);
        save(&path, &fence).unwrap();
        assert_eq!(load(&path).unwrap(), fence);
    }

    #[test]
    fn a_missing_fence_is_empty() {
        let root = tempfile::tempdir().unwrap();
        assert!(load(&path(root.path())).unwrap().is_empty());
    }

    #[test]
    fn an_unreadable_fence_refuses_rather_than_reading_as_empty() {
        let root = tempfile::tempdir().unwrap();
        let path = path(root.path());
        std::fs::write(&path, b"{not json").unwrap();
        assert!(load(&path).is_err());
        std::fs::write(&path, br#"{"schema":99,"retired":[]}"#).unwrap();
        assert!(load(&path).is_err());
    }

    #[test]
    fn a_fence_from_another_council_is_dropped_and_this_one_kept() {
        let mut fence = MoveFence::default();
        assert_eq!(
            fence.bind("c1:0"),
            Binding::Bound { dropped: 0 },
            "an unbound fence binds"
        );
        fence.retire(&web(0), 4);
        assert_eq!(fence.bind("c1:0"), Binding::Same);
        assert_eq!(fence.retired_at(&web(0)), Some(4));
        // The council was recovered from an older backup: its epochs restart.
        assert_eq!(fence.bind("c1:1"), Binding::Bound { dropped: 1 });
        assert!(fence.allows(&web(0), 0));
        let root = tempfile::tempdir().unwrap();
        save(&path(root.path()), &fence).unwrap();
        assert_eq!(load(&path(root.path())).unwrap().generation(), Some("c1:1"));
    }

    /// #3099 (R2-2): an answer from a council the fence already left (a
    /// deposed leader's lagging state) changes nothing, and stays refused
    /// across a restart.
    #[test]
    fn binding_never_goes_back_to_a_council_it_left() {
        let mut fence = MoveFence::default();
        fence.bind("old");
        fence.bind("new");
        fence.retire(&web(0), 2);
        assert_eq!(fence.bind("old"), Binding::Stale);
        assert_eq!(fence.generation(), Some("new"));
        assert_eq!(fence.retired_at(&web(0)), Some(2), "nothing dropped");
        let root = tempfile::tempdir().unwrap();
        save(&path(root.path()), &fence).unwrap();
        let mut reloaded = load(&path(root.path())).unwrap();
        assert_eq!(reloaded.bind("old"), Binding::Stale);
        assert_eq!(reloaded.bind("new"), Binding::Same);
    }

    #[test]
    fn a_fence_remembers_only_the_last_councils_it_left() {
        let mut fence = MoveFence::default();
        for generation in 0..=LEFT_KEPT + 1 {
            fence.bind(&generation.to_string());
        }
        assert_eq!(fence.left.len(), LEFT_KEPT);
        assert_eq!(fence.bind("1"), Binding::Stale);
        assert!(
            matches!(fence.bind("0"), Binding::Bound { .. }),
            "forgotten"
        );
    }

    /// #3099 review F1: forcing a council the fence left empties the
    /// fence, follows that council, and remembers the one it left instead.
    #[test]
    fn rebinding_follows_a_council_the_fence_left_and_empties_it() {
        let mut fence = MoveFence::default();
        fence.bind("winner");
        fence.bind("loser");
        fence.retire(&web(0), 3);
        assert_eq!(fence.bind("winner"), Binding::Stale);
        assert_eq!(fence.rebind("winner"), 1);
        assert_eq!(fence.generation(), Some("winner"));
        assert!(fence.allows(&web(0), 0));
        assert_eq!(fence.bind("loser"), Binding::Stale);
        assert_eq!(fence.bind("winner"), Binding::Same);
    }

    #[test]
    fn a_fence_problem_keeps_when_it_started_until_it_ends() {
        let node = "fence-problem-test-node";
        record_problem(node, Some(FenceProblem::StaleCouncil), 10);
        record_problem(node, Some(FenceProblem::StaleCouncil), 20);
        assert_eq!(problem(node), Some((FenceProblem::StaleCouncil, 10)));
        record_problem(node, Some(FenceProblem::Unreadable), 30);
        assert_eq!(problem(node), Some((FenceProblem::Unreadable, 30)));
        record_problem(node, None, 40);
        assert_eq!(problem(node), None);
    }

    /// #3099 review round 2: a generation from earlier in the same
    /// council's history is provably older; one from a recovery at the same
    /// epoch, or another root, isn't.
    #[test]
    fn only_an_earlier_generation_of_the_same_council_is_provably_older() {
        let bound = "root:2:id:c1";
        assert!(provably_older("root:1:old:c1", bound), "a lower epoch");
        assert!(provably_older("root:1:-:-", bound), "a lower epoch");
        assert!(
            provably_older("root:2:id:-", bound),
            "before the first move"
        );
        assert!(!provably_older("root:2:other:c1", bound), "#694's split");
        assert!(!provably_older("root:2:id:c2", bound), "another council id");
        assert!(!provably_older("other:1:old:c1", bound), "another root");
        assert!(!provably_older("root:3:new:c1", bound), "newer");
        assert!(!provably_older("garbled", bound));
        let mut fence = MoveFence::default();
        fence.bind(bound);
        assert!(!fence.may_follow("root:1:old:c1"));
        assert!(fence.may_follow("root:2:other:c1"));
    }
}
