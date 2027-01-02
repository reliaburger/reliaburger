//! EXPERIMENT: a council member that notices by itself that it applied
//! something its council later replaced.
//!
//! Raft promises that an applied entry is never replaced. A voter that loses
//! its data directory and votes again under its old id breaks the promise:
//! the council can elect a leader without an accepted entry, and a member
//! that applied that entry keeps different state for good. openraft checks
//! for it with a `debug_assert!` only (`has_log_id`); a release build
//! answers "I have that entry" for every index at or below its commit point.
//!
//! So the member compares before openraft sees the message. It needs no log
//! read, only its own committed log id `c` and the log ids the leader names:
//!
//! - at `c`'s own index, another log id is a conflict;
//! - below it, a log id ordered *after* `c` is one. Log ids only grow along
//!   a log, first by term and leader and then by index, so a log that holds
//!   `c` can't hold a greater id at a lower index.
//!
//! Every leader that lacks `c` trips one of the two. Its log ends in an
//! entry of its own, newer term. If that entry sits below `c`'s index, the
//! second rule sees it; otherwise the leader has to send or name `c`'s
//! index on the way there, and the first rule does.

use openraft::raft::{AppendEntriesRequest, InstallSnapshotRequest, VoteRequest};
use openraft::{LogId, Raft, Vote};
use serde::{Deserialize, Serialize};

use super::types::TypeConfig;

/// Proof that this member applied an entry its council replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Divergence {
    /// The last log id this member committed.
    pub ours: LogId<u64>,
    /// The leader's log id, at the same index or below, that can't be in
    /// one log with it.
    pub theirs: LogId<u64>,
}

/// The first of `offered`, in log order, that contradicts `committed`.
fn conflict(
    committed: LogId<u64>,
    offered: impl IntoIterator<Item = LogId<u64>>,
) -> Option<Divergence> {
    offered
        .into_iter()
        .take_while(|theirs| theirs.index <= committed.index)
        .find(|theirs| {
            *theirs > committed || (theirs.index == committed.index && *theirs != committed)
        })
        .map(|theirs| Divergence {
            ours: committed,
            theirs,
        })
}

/// Check an append against what this member committed.
pub async fn check_append(
    raft: &Raft<TypeConfig>,
    request: &AppendEntriesRequest<TypeConfig>,
) -> Option<Divergence> {
    let committed = committed_under(raft, request.vote).await?;
    let entries = request.entries.iter().map(|entry| entry.log_id);
    let found = conflict(committed, request.prev_log_id.into_iter().chain(entries));
    if found.is_some() {
        // For the experiment: which append gave it away.
        crate::diag!(
            "raft: this append contradicts our log: previous {:?}, {} entries, from {:?} to {:?}",
            request.prev_log_id.map(|id| id.to_string()),
            request.entries.len(),
            request
                .entries
                .first()
                .map(|entry| entry.log_id.to_string()),
            request.entries.last().map(|entry| entry.log_id.to_string()),
        );
    }
    found
}

/// Check a snapshot against what this member committed. A snapshot that
/// ends above our commit point proves nothing either way.
pub async fn check_snapshot(
    raft: &Raft<TypeConfig>,
    request: &InstallSnapshotRequest<TypeConfig>,
) -> Option<Divergence> {
    let committed = committed_under(raft, request.vote).await?;
    conflict(committed, request.meta.last_log_id)
}

/// Whether a candidate's last log id contradicts what this member committed.
/// Such a candidate mustn't win, or it would fence every member that holds
/// what it lacks, a majority perhaps.
///
/// Only an id *after* ours at our index or below counts. An older one there
/// is ordinary: a deposed leader campaigning on an entry that lost. And it
/// says nothing about who is right, so this member refuses its vote and
/// carries on. A candidate whose log reaches past our commit point shows
/// nothing here, and can still win.
pub async fn check_candidate(
    raft: &Raft<TypeConfig>,
    request: &VoteRequest<u64>,
) -> Option<Divergence> {
    let theirs = request.last_log_id?;
    let ours = raft.with_raft_state(|state| state.committed).await.ok()??;
    (theirs.index <= ours.index && theirs > ours).then_some(Divergence { ours, theirs })
}

/// This member's committed log id, if Raft would accept a message sent under
/// `vote`. A leader that was deposed without noticing may still offer an
/// entry that lost fairly; Raft refuses it by its vote, and it's no evidence.
///
/// Asks the Raft core, not the metrics: those trail the commit point, and
/// name none until the core's first loop.
async fn committed_under(raft: &Raft<TypeConfig>, vote: Vote<u64>) -> Option<LogId<u64>> {
    let (ours, committed) = raft
        .with_raft_state(|state| (*state.vote_ref(), state.committed))
        .await
        .ok()?;
    if vote >= ours { committed } else { None }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::net::SocketAddr;
    use std::path::Path;
    use std::time::Duration;

    use openraft::error::{InstallSnapshotError, RPCError, RaftError};
    use openraft::network::{RPCOption, RaftNetwork, RaftNetworkFactory};
    use openraft::raft::AppendEntriesResponse;
    use openraft::{CommittedLeaderId, Entry, EntryPayload, Membership};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::council::fence::{FenceState, RecoveryFence};
    use crate::council::network::{TcpRaftNetwork, TcpRaftNetworkFactory, serve_raft_rpc};
    use crate::council::node::CouncilNode;
    use crate::council::types::{CouncilConfig, CouncilNodeInfo, RaftRequest, RecoveryClaim};

    /// The member under test. Nodes 1 and 3 are leaders the test plays.
    const MEMBER: u64 = 2;

    fn id(term: u64, leader: u64, index: u64) -> LogId<u64> {
        LogId::new(CommittedLeaderId::new(term, leader), index)
    }

    #[test]
    fn a_log_id_conflicts_only_when_no_log_could_hold_both() {
        let ours = id(5, 1, 10);
        let found = |theirs| conflict(ours, [theirs]).is_some();
        assert!(!found(ours), "the same entry");
        assert!(!found(id(5, 1, 9)), "the entry before it");
        assert!(!found(id(3, 3, 9)), "an older leader's entry before it");
        assert!(!found(id(6, 3, 11)), "a newer leader's entry after it");
        assert!(
            !found(id(4, 3, 11)),
            "above our commit point: not ours to judge"
        );
        assert!(found(id(6, 3, 10)), "another entry at the same index");
        assert!(found(id(4, 3, 10)), "an older one at the same index");
        assert!(found(id(5, 3, 10)), "the same term, another leader");
        assert!(found(id(6, 3, 7)), "a newer leader's entry below ours");
    }

    /// How one leader's replication to one member ended.
    #[derive(Debug, PartialEq, Eq)]
    enum Outcome {
        Noticed { appends: usize },
        Healed,
        AcknowledgedTheLeadersOwnEntry,
    }

    /// openraft 0.9.26's search for where a member's log matches the
    /// leader's (`ProgressEntry::next_send`), against a member that answers
    /// as a release build does: yes to anything at or below its commit
    /// point. `leader` and `member` hold one log id per index.
    fn replicate(
        leader: &[LogId<u64>],
        purged: usize,
        batch: usize,
        member: &[LogId<u64>],
        committed: LogId<u64>,
    ) -> Outcome {
        let own_term = leader.last().unwrap().leader_id.term;
        // Both as "next index": 0 is nothing matched yet.
        let (mut matched, mut end) = (0, leader.len());
        for appends in 1.. {
            if end < purged {
                let snapshot = leader[purged - 1];
                return match conflict(committed, [snapshot]) {
                    Some(_) => Outcome::Noticed { appends },
                    None => Outcome::Healed,
                };
            }
            let start = (matched + (end - matched) / 16 * 8).max(purged);
            let stop = (start + batch).min(leader.len());
            let previous = start.checked_sub(1).map(|index| leader[index]);
            let sent = &leader[start..stop];
            if conflict(committed, previous.into_iter().chain(sent.iter().copied())).is_some() {
                return Outcome::Noticed { appends };
            }
            let has = |id: LogId<u64>| {
                id.index <= committed.index || member.get(id.index as usize) == Some(&id)
            };
            match previous {
                Some(previous) if !has(previous) => end = previous.index as usize,
                _ if leader[..stop].last().unwrap().leader_id.term == own_term => {
                    return Outcome::AcknowledgedTheLeadersOwnEntry;
                }
                _ => {
                    matched = stop;
                    end = end.max(matched);
                }
            }
        }
        unreachable!("the search ends")
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(20_000))]

        /// A commit needs acknowledgements of an entry of the leader's own
        /// term, so this is what matters: a member that lost an applied
        /// entry never gives one. It notices first, or a snapshot that ends
        /// above its commit point replaces its whole state.
        #[test]
        fn a_diverged_member_never_acknowledges_the_leaders_own_entry(
            shared in 1_usize..400,
            applied in 1_usize..400,
            not_committed in 0_usize..20,
            leader_is_on_the_older_branch: bool,
            inherited in 0_usize..400,
            own in 1_usize..400,
            purged_percent in 0_usize..100,
            batch in 1_usize..301,
        ) {
            let log = |tails: &[(u64, usize)]| {
                let terms = std::iter::repeat_n(1, shared)
                    .chain(tails.iter().flat_map(|(term, n)| std::iter::repeat_n(*term, *n)));
                terms.enumerate().map(|(at, term)| id(term, 1, at as u64)).collect::<Vec<_>>()
            };
            let (theirs, ours) = if leader_is_on_the_older_branch { (2, 3) } else { (3, 2) };
            let member = log(&[(ours, applied + not_committed)]);
            let leader = log(&[(theirs, inherited), (4, own)]);
            let committed = member[shared + applied - 1];
            let purged = leader.len() * purged_percent / 100;
            let outcome = replicate(&leader, purged, batch, &member, committed);
            proptest::prop_assert_ne!(outcome, Outcome::AcknowledgedTheLeadersOwnEntry);
        }
    }

    /// The append that gives it away needn't be the first one.
    #[test]
    fn a_long_log_takes_several_appends_to_notice() {
        let log = |term, n: u64| {
            (0..5_000)
                .map(|at| id(1, 1, at))
                .chain((5_000..5_000 + n).map(|at| id(term, 1, at)))
                .collect::<Vec<_>>()
        };
        let (member, leader) = (log(2, 1), log(3, 2));
        let outcome = replicate(&leader, 0, 300, &member, member[5_000]);
        assert_eq!(outcome, Outcome::Noticed { appends: 4 });
    }

    /// One member serving Raft on loopback from a data directory.
    struct Member {
        node: CouncilNode,
        fence: RecoveryFence,
        address: SocketAddr,
        shutdown: CancellationToken,
    }

    impl Member {
        async fn start(raft_dir: &Path) -> Self {
            let (log, fresh, state_machine) =
                crate::cluster::runtime::open_raft_storage(raft_dir, None)
                    .await
                    .unwrap();
            let claim = RecoveryClaim { epoch: 0, id: None };
            let fence = RecoveryFence::load(raft_dir, claim, !fresh, fresh)
                .await
                .unwrap();
            fence.finish_probe();
            let config = CouncilConfig {
                election_timeout_min_ms: 60_000,
                election_timeout_max_ms: 120_000,
                ..CouncilConfig::default()
            };
            let factory = TcpRaftNetworkFactory::new(MEMBER);
            let node = CouncilNode::new(MEMBER, config, factory, log, state_machine, None)
                .await
                .unwrap()
                .with_recovery_fence(fence.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let shutdown = CancellationToken::new();
            tokio::spawn(serve_raft_rpc(
                listener,
                node.raft().clone(),
                shutdown.clone(),
                None,
                fence.clone(),
            ));
            Self {
                node,
                fence,
                address,
                shutdown,
            }
        }

        async fn leader(&self, id: u64) -> TcpRaftNetwork {
            let info = CouncilNodeInfo {
                addr: self.address,
                name: format!("n{MEMBER}"),
            };
            TcpRaftNetworkFactory::new(id)
                .new_client(MEMBER, &info)
                .await
        }

        async fn value(&self, key: &str) -> Option<String> {
            self.node.desired_state().await.config.get(key).cloned()
        }

        /// Wait until the member has applied up to `index`.
        async fn applied(&self, index: u64) {
            self.node
                .raft()
                .wait(Some(Duration::from_secs(30)))
                .applied_index_at_least(Some(index), "the leader's entries")
                .await
                .unwrap();
        }

        async fn stop(self) {
            self.shutdown.cancel();
            self.node.shutdown().await.unwrap();
        }
    }

    /// Entry 0 of every log here: the council's membership, with `MEMBER` a
    /// voter or only a learner.
    fn founding(voters: &[u64]) -> Entry<TypeConfig> {
        let nodes: BTreeMap<u64, CouncilNodeInfo> = [1, 2, 3]
            .into_iter()
            .map(|id| {
                let info = CouncilNodeInfo {
                    addr: "127.0.0.1:9".parse().unwrap(),
                    name: format!("n{id}"),
                };
                (id, info)
            })
            .collect();
        let voters: BTreeSet<u64> = voters.iter().copied().collect();
        Entry {
            log_id: id(1, 1, 0),
            payload: EntryPayload::Membership(Membership::new(vec![voters], nodes)),
        }
    }

    fn write(log_id: LogId<u64>, value: &str) -> Entry<TypeConfig> {
        Entry {
            log_id,
            payload: EntryPayload::Normal(RaftRequest::ConfigSet {
                key: format!("at-{}", log_id.index),
                value: value.to_string(),
            }),
        }
    }

    /// `entries` from leader `leader` of `term`, following `prev`, with
    /// everything up to `commit` committed.
    fn append(
        (term, leader): (u64, u64),
        prev: Option<LogId<u64>>,
        entries: Vec<Entry<TypeConfig>>,
        commit: LogId<u64>,
    ) -> AppendEntriesRequest<TypeConfig> {
        AppendEntriesRequest {
            vote: Vote::new_committed(term, leader),
            prev_log_id: prev,
            entries,
            leader_commit: Some(commit),
        }
    }

    type Answer =
        Result<AppendEntriesResponse<u64>, RPCError<u64, CouncilNodeInfo, RaftError<u64>>>;

    // The error is openraft's own type.
    #[allow(clippy::result_large_err)]
    async fn send(
        leader: &mut TcpRaftNetwork,
        request: AppendEntriesRequest<TypeConfig>,
    ) -> Answer {
        leader
            .append_entries(request, RPCOption::new(Duration::from_secs(10)))
            .await
    }

    /// A member that applied entries 0 to `last` of leader 1's first term.
    async fn member_that_applied(raft_dir: &Path, last: u64, voters: &[u64]) -> Member {
        let member = Member::start(raft_dir).await;
        let mut leader = member.leader(1).await;
        let mut entries = vec![founding(voters)];
        entries.extend((1..=last).map(|index| write(id(1, 1, index), "accepted")));
        let answer = send(&mut leader, append((1, 1), None, entries, id(1, 1, last))).await;
        assert!(
            matches!(answer, Ok(AppendEntriesResponse::Success)),
            "{answer:?}"
        );
        member.applied(last).await;
        member
    }

    fn diverged(ours: LogId<u64>, theirs: LogId<u64>) -> FenceState {
        FenceState::Diverged(Divergence { ours, theirs })
    }

    #[tokio::test]
    async fn a_member_whose_applied_entry_was_replaced_stops_for_good() {
        let dir = tempfile::tempdir().unwrap();
        let member = member_that_applied(dir.path(), 5, &[1, 2, 3]).await;

        // Leader 3 won a newer term without entry 5.
        let mut rival = member.leader(3).await;
        let request = append(
            (2, 3),
            Some(id(1, 1, 4)),
            vec![write(id(2, 3, 5), "replacement")],
            id(2, 3, 5),
        );
        assert!(send(&mut rival, request.clone()).await.is_err());

        let expected = diverged(id(1, 1, 5), id(2, 3, 5));
        assert_eq!(member.fence.snapshot().state, expected);
        assert!(
            member.node.raft().metrics().borrow().running_state.is_ok(),
            "the append reached openraft"
        );
        assert!(
            member.fence.outbound_claim().is_none(),
            "it can still campaign"
        );
        assert!(member.node.desired_state_linearizable().await.is_err());

        // Not even the leader it agreed with is served again.
        let mut old = member.leader(1).await;
        let heartbeat = append((3, 1), Some(id(1, 1, 5)), vec![], id(1, 1, 5));
        assert!(send(&mut old, heartbeat.clone()).await.is_err());
        member.stop().await;

        let member = Member::start(dir.path()).await;
        assert_eq!(member.fence.snapshot().state, expected);
        let mut old = member.leader(1).await;
        assert!(send(&mut old, heartbeat).await.is_err());
        assert_eq!(member.value("at-5").await.as_deref(), Some("accepted"));
        member.stop().await;
    }

    /// The member is well ahead of the leader that replaced its entries: the
    /// leader never names the member's last index.
    #[tokio::test]
    async fn a_replaced_entry_below_the_last_applied_one_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let member = member_that_applied(dir.path(), 9, &[1, 2, 3]).await;
        let mut rival = member.leader(3).await;
        let request = append(
            (2, 3),
            Some(id(1, 1, 4)),
            vec![write(id(2, 3, 5), "replacement")],
            id(1, 1, 4),
        );
        assert!(send(&mut rival, request).await.is_err());
        assert_eq!(
            member.fence.snapshot().state,
            diverged(id(1, 1, 9), id(2, 3, 5))
        );
        member.stop().await;
    }

    /// A leader that has been replaced and doesn't know it yet still offers
    /// its own entry for an index the council filled without it. That's
    /// ordinary Raft, and the member is the one that's right.
    #[tokio::test]
    async fn a_deposed_leaders_conflicting_append_is_no_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let member = member_that_applied(dir.path(), 4, &[1, 2, 3]).await;
        let mut current = member.leader(3).await;
        let request = append(
            (2, 3),
            Some(id(1, 1, 4)),
            vec![write(id(2, 3, 5), "committed")],
            id(2, 3, 5),
        );
        assert!(send(&mut current, request).await.is_ok());
        member.applied(5).await;

        let mut deposed = member.leader(1).await;
        let request = append(
            (1, 1),
            Some(id(1, 1, 4)),
            vec![write(id(1, 1, 5), "never accepted")],
            id(1, 1, 4),
        );
        let answer = send(&mut deposed, request).await;
        assert!(
            matches!(answer, Ok(AppendEntriesResponse::HigherVote(_))),
            "{answer:?}"
        );
        assert!(!member.fence.is_fenced());
        member.stop().await;
    }

    #[tokio::test]
    async fn an_entry_that_was_never_committed_is_replaced_without_a_word() {
        let dir = tempfile::tempdir().unwrap();
        let member = member_that_applied(dir.path(), 4, &[1, 2, 3]).await;
        let mut leader = member.leader(1).await;
        let tail = append(
            (1, 1),
            Some(id(1, 1, 4)),
            vec![write(id(1, 1, 5), "not committed")],
            id(1, 1, 4),
        );
        assert!(send(&mut leader, tail).await.is_ok());

        let mut next = member.leader(3).await;
        let request = append(
            (2, 3),
            Some(id(1, 1, 4)),
            vec![write(id(2, 3, 5), "committed")],
            id(2, 3, 5),
        );
        assert!(send(&mut next, request).await.is_ok());
        member.applied(5).await;
        assert_eq!(member.value("at-5").await.as_deref(), Some("committed"));
        assert!(!member.fence.is_fenced());
        member.stop().await;
    }

    #[tokio::test]
    async fn a_learner_notices_too() {
        let dir = tempfile::tempdir().unwrap();
        let member = member_that_applied(dir.path(), 5, &[1, 3]).await;
        let mut rival = member.leader(3).await;
        let request = append((2, 3), Some(id(2, 3, 5)), vec![], id(2, 3, 5));
        assert!(send(&mut rival, request).await.is_err());
        assert!(member.fence.is_fenced());
        member.stop().await;
    }

    /// What no comparison of log ids can see: a leader that lost its data
    /// directory, its vote with it, and led the same term again under the
    /// same id gives a second entry the first one's log id.
    #[tokio::test]
    async fn a_reused_log_id_with_other_content_goes_unnoticed() {
        let dir = tempfile::tempdir().unwrap();
        let member = member_that_applied(dir.path(), 5, &[1, 2, 3]).await;
        let mut again = member.leader(1).await;
        let request = append(
            (1, 1),
            Some(id(1, 1, 4)),
            vec![write(id(1, 1, 5), "replacement")],
            id(1, 1, 5),
        );
        assert!(send(&mut again, request).await.is_ok());
        assert!(!member.fence.is_fenced());
        assert_eq!(member.value("at-5").await.as_deref(), Some("accepted"));
        member.stop().await;
    }

    /// The state the check exists to prevent, met too late: this member and
    /// the leader differ at index 5 and agree at 6, so the leader's whole
    /// log passes. The check has to run before index 6 arrives, never after.
    #[tokio::test]
    async fn a_split_that_has_already_been_papered_over_goes_unnoticed() {
        let dir = tempfile::tempdir().unwrap();
        let member = member_that_applied(dir.path(), 4, &[1, 2, 3]).await;
        let mut third = member.leader(3).await;
        let request = append(
            (2, 3),
            Some(id(1, 1, 4)),
            vec![write(id(2, 3, 5), "ours"), write(id(2, 3, 6), "shared")],
            id(2, 3, 6),
        );
        assert!(send(&mut third, request).await.is_ok());
        member.applied(6).await;

        let mut split = member.leader(1).await;
        let request = append(
            (3, 1),
            Some(id(1, 1, 4)),
            vec![
                write(id(1, 1, 5), "the leader's"),
                write(id(2, 3, 6), "shared"),
                write(id(3, 1, 7), "new"),
            ],
            id(3, 1, 7),
        );
        assert!(send(&mut split, request).await.is_ok());
        member.applied(7).await;
        assert!(!member.fence.is_fenced());
        assert_eq!(member.value("at-5").await.as_deref(), Some("ours"));
        member.stop().await;
    }

    #[tokio::test]
    async fn a_candidate_that_contradicts_our_log_gets_no_vote() {
        let dir = tempfile::tempdir().unwrap();
        let member = member_that_applied(dir.path(), 5, &[1, 2, 3]).await;
        let raft = member.node.raft();
        let verdict = |last| async move {
            let request = VoteRequest::new(Vote::new(3, 3), Some(last));
            check_candidate(raft, &request).await.is_some()
        };
        assert!(
            verdict(id(2, 3, 5)).await,
            "another entry at our last index"
        );
        assert!(verdict(id(2, 3, 4)).await, "a newer leader's shorter log");
        assert!(!verdict(id(2, 3, 6)).await, "a longer log shows nothing");
        assert!(!verdict(id(1, 1, 5)).await, "our own log");
        assert!(!verdict(id(0, 3, 5)).await, "a deposed leader's leftover");

        let mut candidate = member.leader(3).await;
        let request = VoteRequest::new(Vote::new(3, 3), Some(id(2, 3, 5)));
        let answer = candidate
            .vote(request, RPCOption::new(Duration::from_secs(10)))
            .await;
        assert!(answer.is_err(), "{answer:?}");
        assert!(
            !member.fence.is_fenced(),
            "a candidate proves nothing about us"
        );
        member.stop().await;
    }

    type SnapshotAnswer = Result<
        openraft::raft::InstallSnapshotResponse<u64>,
        RPCError<u64, CouncilNodeInfo, RaftError<u64, InstallSnapshotError>>,
    >;

    /// Leader 3's snapshot, in one chunk: `entries` after the founding one.
    // The error is openraft's own type.
    #[allow(clippy::result_large_err)]
    async fn send_snapshot(member: &Member, entries: Vec<Entry<TypeConfig>>) -> SnapshotAnswer {
        use openraft::storage::{RaftSnapshotBuilder, RaftStateMachine};
        let mut source = crate::council::state_machine::CouncilStateMachine::new();
        let mut all = vec![founding(&[1, 2, 3])];
        all.extend(entries);
        source.apply(all).await.unwrap();
        let snapshot = source
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let request = InstallSnapshotRequest {
            vote: Vote::new_committed(2, 3),
            meta: snapshot.meta,
            offset: 0,
            data: snapshot.snapshot.into_inner(),
            done: true,
        };
        member
            .leader(3)
            .await
            .install_snapshot(request, RPCOption::new(Duration::from_secs(10)))
            .await
    }

    #[tokio::test]
    async fn a_snapshot_of_a_replaced_entry_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let member = member_that_applied(dir.path(), 5, &[1, 2, 3]).await;
        let answer = send_snapshot(&member, vec![write(id(2, 3, 5), "replacement")]).await;
        assert!(answer.is_err());
        assert_eq!(
            member.fence.snapshot().state,
            diverged(id(1, 1, 5), id(2, 3, 5))
        );
        assert_eq!(member.value("at-5").await.as_deref(), Some("accepted"));
        member.stop().await;
    }

    /// A snapshot that ends above everything the member applied names no
    /// index they share. It replaces the member's whole state, so the member
    /// agrees with its council again, and nothing says that an accepted
    /// change went away.
    #[tokio::test]
    async fn a_snapshot_from_further_on_heals_the_member_and_hides_the_loss() {
        let dir = tempfile::tempdir().unwrap();
        let member = member_that_applied(dir.path(), 5, &[1, 2, 3]).await;
        let newer = vec![
            write(id(2, 3, 5), "replacement"),
            write(id(2, 3, 6), "later"),
        ];
        let answer = send_snapshot(&member, newer).await;
        assert!(answer.is_ok(), "{answer:?}");
        member.applied(6).await;
        assert!(!member.fence.is_fenced());
        assert_eq!(member.value("at-5").await.as_deref(), Some("replacement"));
        member.stop().await;
    }

    /// Prints what the check costs, for the design. Meaningful in release.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "experiment: a measurement, run by hand"]
    async fn the_cost_of_checking_one_append() {
        let dir = tempfile::tempdir().unwrap();
        let member = member_that_applied(dir.path(), 5, &[1, 2, 3]).await;
        let raft = member.node.raft();
        let heartbeat = append((1, 1), Some(id(1, 1, 5)), vec![], id(1, 1, 5));
        let batch = append(
            (1, 1),
            Some(id(1, 1, 5)),
            (6..306).map(|index| write(id(1, 1, index), "x")).collect(),
            id(1, 1, 5),
        );
        for (label, request) in [("heartbeat", &heartbeat), ("batch of 300", &batch)] {
            const ROUNDS: u32 = 20_000;
            let started = std::time::Instant::now();
            for _ in 0..ROUNDS {
                assert!(check_append(raft, request).await.is_none());
            }
            eprintln!("cost: check, {label}: {:?}", started.elapsed() / ROUNDS);
        }
        const ROUNDS: u32 = 20_000;
        let started = std::time::Instant::now();
        for _ in 0..ROUNDS {
            raft.append_entries(heartbeat.clone()).await.unwrap();
        }
        eprintln!(
            "cost: openraft's own heartbeat: {:?}",
            started.elapsed() / ROUNDS
        );
        const WIRE_ROUNDS: u32 = 2_000;
        let mut leader = member.leader(1).await;
        let started = std::time::Instant::now();
        for _ in 0..WIRE_ROUNDS {
            send(&mut leader, heartbeat.clone()).await.unwrap();
        }
        eprintln!(
            "cost: a whole heartbeat over plaintext loopback: {:?}",
            started.elapsed() / WIRE_ROUNDS
        );
        member.stop().await;
    }
}
