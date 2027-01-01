//! Post-boot evidence that a swapped-in replacement is back in its cluster.
//!
//! Local health alone can't prove that: a replacement whose gossip never
//! reaches anyone still answers on its own API. So a node that had peers
//! when the upgrade started commits only once one of them acknowledges the
//! new process. A node that was alone at the start has nobody to ask; it
//! proves itself by leading its own council instead (#2607).

use std::time::Duration;
use tokio::sync::watch;

use crate::cluster::directory::MetricsReceiver;
use crate::meat::NodeId;
use crate::mustard::membership::MembershipSnapshot;

use super::marker::MembershipAtStart;

/// What proves a replacement rejoined its cluster.
pub enum RejoinEvidence {
    /// No cluster runtime: the workload check is the whole verification.
    Standalone,
    /// A fresh gossip acknowledgement from a peer, to this process.
    PeerAck(watch::Receiver<bool>),
    /// A peer's acknowledgement, or this node leading its own council.
    /// Only for a node that was the sole live member when the upgrade
    /// started: a one-node cluster has no peer to answer.
    PeerAckOrOwnLeadership {
        peer_ack: watch::Receiver<bool>,
        metrics: MetricsReceiver,
    },
}

impl RejoinEvidence {
    /// Pick the evidence for a replacement, from the membership its marker
    /// recorded before the swap. What the replacement sees after its boot
    /// doesn't count: a node partitioned mid-upgrade sees no peers either,
    /// and must not commit blind.
    ///
    /// A sole member without a council has no leadership to show, so it
    /// still waits for a peer.
    pub fn for_marker(
        membership: MembershipAtStart,
        peer_ack: Option<watch::Receiver<bool>>,
        metrics: Option<MetricsReceiver>,
    ) -> Self {
        let Some(peer_ack) = peer_ack else {
            return Self::Standalone;
        };
        match (membership, metrics) {
            (MembershipAtStart::SoleMember, Some(metrics)) => {
                Self::PeerAckOrOwnLeadership { peer_ack, metrics }
            }
            _ => Self::PeerAck(peer_ack),
        }
    }
}

/// Classify gossip's live membership as an upgrade starts. `members` is the
/// live-only view (alive and suspect), which includes this node itself; a
/// suspect peer counts as a peer, so a doubt never relaxes the check.
pub fn membership_at_start(local: &NodeId, members: &[MembershipSnapshot]) -> MembershipAtStart {
    if members.iter().any(|member| member.node_id != *local) {
        MembershipAtStart::HadPeers
    } else {
        MembershipAtStart::SoleMember
    }
}

/// Wait for `evidence` within `timeout`. Standalone nodes have no gossip
/// and keep their workload-only check.
pub async fn wait_for_rejoin(evidence: RejoinEvidence, timeout: Duration) -> Result<(), String> {
    match evidence {
        RejoinEvidence::Standalone => Ok(()),
        RejoinEvidence::PeerAck(mut peer_ack) => {
            tokio::time::timeout(timeout, peer_ack.wait_for(|joined| *joined))
                .await
                .map_err(|_| format!("gossip did not rejoin within {} seconds", timeout.as_secs()))?
                .map_err(|_| "gossip stopped before rejoining".to_owned())?;
            Ok(())
        }
        RejoinEvidence::PeerAckOrOwnLeadership {
            mut peer_ack,
            mut metrics,
        } => {
            // Either proof will do. A channel that closes proves nothing,
            // so its branch waits on and the other still gets its chance.
            // Each `wait_for` keeps its channel's read lock in the `Ref` it
            // returns, so only a bool leaves the statement.
            let acknowledged = async {
                let acknowledged = peer_ack.wait_for(|joined| *joined).await.is_ok();
                if !acknowledged {
                    std::future::pending::<()>().await;
                }
            };
            let leading = async {
                let leading = metrics
                    .wait_for(|metrics| metrics.current_leader == Some(metrics.id))
                    .await
                    .is_ok();
                if !leading {
                    std::future::pending::<()>().await;
                }
            };
            tokio::time::timeout(timeout, async {
                tokio::select! {
                    () = acknowledged => {}
                    () = leading => {}
                }
            })
            .await
            .map_err(|_| {
                format!(
                    "neither a gossip peer nor its own council leadership confirmed the \
                     replacement within {} seconds",
                    timeout.as_secs()
                )
            })
        }
    }
}

/// Decide whether a freshly swapped-in replacement may commit: wait out the
/// boot grace and the rejoin deadline, both measured from the moment the
/// replacement can answer for itself.
///
/// `answerable` resolves once the node can report what it runs (Bun passes
/// its running-binary hash, which `/v1/version` reports). Starting the clock
/// at boot instead let a slow hash of a large binary eat the window: under
/// load a debug Bun spent the whole five-second rejoin deadline unable to
/// answer, so nobody could see it before it reverted (#771). A replacement
/// that never becomes answerable starts the clock after one `rejoin_timeout`
/// anyway, so a stuck hash still ends in a verdict rather than a marker
/// left in flight.
///
/// Evidence that arrives before the clock starts still counts. The grace
/// and the rejoin deadline run at the same time, as in [`wait_for_rejoin`].
pub async fn verify_after_answerable<F>(
    answerable: F,
    grace: Duration,
    evidence: RejoinEvidence,
    rejoin_timeout: Duration,
) -> Result<(), String>
where
    F: std::future::Future,
{
    // Only the delay matters here, so a timeout is as good as the answer.
    let _ = tokio::time::timeout(rejoin_timeout, answerable).await;
    let (_, rejoin) = tokio::join!(
        tokio::time::sleep(grace),
        wait_for_rejoin(evidence, rejoin_timeout),
    );
    rejoin
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn local_health_without_a_peer_expires_at_the_configured_deadline() {
        let (_sender, receiver) = watch::channel(false);
        let started = tokio::time::Instant::now();
        assert!(
            wait_for_rejoin(RejoinEvidence::PeerAck(receiver), Duration::from_secs(7))
                .await
                .is_err()
        );
        assert_eq!(started.elapsed(), Duration::from_secs(7));
    }

    #[tokio::test]
    async fn peer_acknowledgement_allows_verification() {
        let (sender, receiver) = watch::channel(false);
        let pending = tokio::spawn(wait_for_rejoin(
            RejoinEvidence::PeerAck(receiver),
            Duration::from_secs(7),
        ));
        sender.send(true).unwrap();
        assert!(pending.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn stopped_gossip_cannot_commit() {
        let (sender, receiver) = watch::channel(false);
        drop(sender);
        assert!(
            wait_for_rejoin(RejoinEvidence::PeerAck(receiver), Duration::from_secs(7))
                .await
                .is_err()
        );
    }

    // #771: the verification clock measured the replacement's first
    // seconds of hashing its own binary, not its time to rejoin.
    #[tokio::test(start_paused = true)]
    async fn the_clock_starts_once_the_replacement_can_answer() {
        let (_sender, receiver) = watch::channel(false);
        let started = tokio::time::Instant::now();
        let verdict = verify_after_answerable(
            tokio::time::sleep(Duration::from_secs(3)),
            Duration::from_secs(2),
            RejoinEvidence::PeerAck(receiver),
            Duration::from_secs(5),
        )
        .await;
        assert!(verdict.is_err());
        assert_eq!(started.elapsed(), Duration::from_secs(8));
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_that_never_becomes_answerable_starts_the_clock_after_one_rejoin_period()
    {
        let (_sender, receiver) = watch::channel(false);
        let started = tokio::time::Instant::now();
        let verdict = verify_after_answerable(
            std::future::pending::<()>(),
            Duration::from_secs(2),
            RejoinEvidence::PeerAck(receiver),
            Duration::from_secs(5),
        )
        .await;
        assert!(verdict.is_err());
        assert_eq!(started.elapsed(), Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_acknowledgement_before_the_clock_starts_still_counts() {
        let (sender, receiver) = watch::channel(false);
        sender.send(true).unwrap();
        let started = tokio::time::Instant::now();
        let verdict = verify_after_answerable(
            tokio::time::sleep(Duration::from_secs(3)),
            Duration::from_secs(2),
            RejoinEvidence::PeerAck(receiver),
            Duration::from_secs(5),
        )
        .await;
        assert!(verdict.is_ok());
        // The boot grace still runs in full after the node can answer.
        assert_eq!(started.elapsed(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn standalone_waits_out_the_grace_after_it_can_answer() {
        let started = tokio::time::Instant::now();
        let verdict = verify_after_answerable(
            tokio::time::sleep(Duration::from_secs(1)),
            Duration::from_secs(2),
            RejoinEvidence::Standalone,
            Duration::from_secs(5),
        )
        .await;
        assert!(verdict.is_ok());
        assert_eq!(started.elapsed(), Duration::from_secs(3));
    }

    #[tokio::test]
    async fn standalone_has_no_gossip_requirement() {
        assert!(
            wait_for_rejoin(RejoinEvidence::Standalone, Duration::ZERO)
                .await
                .is_ok()
        );
    }

    // -- #2607: a one-node cluster --------------------------------------

    use crate::council::types::CouncilNodeInfo;
    use crate::mustard::membership::MembershipTable;

    fn metrics(
        own_id: u64,
    ) -> (
        watch::Sender<openraft::RaftMetrics<u64, CouncilNodeInfo>>,
        MetricsReceiver,
    ) {
        watch::channel(openraft::RaftMetrics::new_initial(own_id))
    }

    fn lead(sender: &watch::Sender<openraft::RaftMetrics<u64, CouncilNodeInfo>>, leader: u64) {
        sender.send_modify(|metrics| metrics.current_leader = Some(leader));
    }

    fn members(names: &[&str]) -> Vec<MembershipSnapshot> {
        let mut table = MembershipTable::new();
        for (port, name) in (7000u16..).zip(names) {
            table.add_node(
                NodeId::new(*name),
                std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                1,
                std::collections::BTreeMap::new(),
                std::time::Instant::now(),
            );
        }
        table.snapshot()
    }

    #[test]
    fn a_node_alone_in_gossip_is_the_sole_member() {
        assert_eq!(
            membership_at_start(&NodeId::new("n0"), &members(&["n0"])),
            MembershipAtStart::SoleMember
        );
    }

    #[test]
    fn a_node_with_a_live_peer_had_peers() {
        assert_eq!(
            membership_at_start(&NodeId::new("n0"), &members(&["n0", "n1"])),
            MembershipAtStart::HadPeers
        );
    }

    #[test]
    fn a_suspect_peer_still_counts_as_a_peer() {
        let mut table = MembershipTable::new();
        for (port, name) in [(7000u16, "n0"), (7001, "n1")] {
            table.add_node(
                NodeId::new(name),
                std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                1,
                std::collections::BTreeMap::new(),
                std::time::Instant::now(),
            );
        }
        table.suspect(&NodeId::new("n1"));
        assert_eq!(
            membership_at_start(&NodeId::new("n0"), &table.snapshot()),
            MembershipAtStart::HadPeers
        );
    }

    #[test]
    fn a_dead_peer_leaves_the_node_the_sole_member() {
        let mut table = MembershipTable::new();
        for (port, name) in [(7000u16, "n0"), (7001, "n1")] {
            table.add_node(
                NodeId::new(name),
                std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                1,
                std::collections::BTreeMap::new(),
                std::time::Instant::now(),
            );
        }
        table.declare_dead(&NodeId::new("n1"));
        assert_eq!(
            membership_at_start(&NodeId::new("n0"), &table.snapshot()),
            MembershipAtStart::SoleMember
        );
    }

    #[tokio::test]
    async fn a_sole_member_commits_once_it_leads_its_own_council() {
        let (_peer, peer_ack) = watch::channel(false);
        let (sender, metrics) = metrics(1);
        let evidence = RejoinEvidence::for_marker(
            MembershipAtStart::SoleMember,
            Some(peer_ack),
            Some(metrics),
        );
        let pending = tokio::spawn(wait_for_rejoin(evidence, Duration::from_secs(7)));
        lead(&sender, 1);
        assert!(pending.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn a_sole_member_also_accepts_a_peer_acknowledgement() {
        let (peer, peer_ack) = watch::channel(false);
        let (_sender, metrics) = metrics(1);
        let evidence = RejoinEvidence::for_marker(
            MembershipAtStart::SoleMember,
            Some(peer_ack),
            Some(metrics),
        );
        let pending = tokio::spawn(wait_for_rejoin(evidence, Duration::from_secs(7)));
        peer.send(true).unwrap();
        assert!(pending.await.unwrap().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_sole_member_that_follows_another_leader_reverts() {
        let (_peer, peer_ack) = watch::channel(false);
        let (sender, metrics) = metrics(1);
        lead(&sender, 2);
        let evidence = RejoinEvidence::for_marker(
            MembershipAtStart::SoleMember,
            Some(peer_ack),
            Some(metrics),
        );
        let started = tokio::time::Instant::now();
        assert!(
            wait_for_rejoin(evidence, Duration::from_secs(7))
                .await
                .is_err()
        );
        assert_eq!(started.elapsed(), Duration::from_secs(7));
    }

    #[tokio::test(start_paused = true)]
    async fn a_sole_member_with_stopped_gossip_can_still_prove_its_leadership() {
        let (peer, peer_ack) = watch::channel(false);
        drop(peer);
        let (sender, metrics) = metrics(1);
        lead(&sender, 1);
        let evidence = RejoinEvidence::for_marker(
            MembershipAtStart::SoleMember,
            Some(peer_ack),
            Some(metrics),
        );
        assert!(
            wait_for_rejoin(evidence, Duration::from_secs(7))
                .await
                .is_ok()
        );
    }

    // The partition guard: a node that had peers when the upgrade started
    // and leads its own council (a one-voter council with workers) still
    // needs a peer to see the replacement.
    #[tokio::test(start_paused = true)]
    async fn a_node_that_had_peers_ignores_its_own_leadership() {
        let (_peer, peer_ack) = watch::channel(false);
        let (sender, metrics) = metrics(1);
        lead(&sender, 1);
        let evidence =
            RejoinEvidence::for_marker(MembershipAtStart::HadPeers, Some(peer_ack), Some(metrics));
        assert!(matches!(evidence, RejoinEvidence::PeerAck(_)));
        let started = tokio::time::Instant::now();
        assert!(
            wait_for_rejoin(evidence, Duration::from_secs(7))
                .await
                .is_err()
        );
        assert_eq!(started.elapsed(), Duration::from_secs(7));
    }

    #[test]
    fn a_sole_member_without_a_council_still_waits_for_a_peer() {
        let (_peer, peer_ack) = watch::channel(false);
        let evidence =
            RejoinEvidence::for_marker(MembershipAtStart::SoleMember, Some(peer_ack), None);
        assert!(matches!(evidence, RejoinEvidence::PeerAck(_)));
    }

    #[test]
    fn a_node_without_gossip_is_standalone_whatever_the_marker_says() {
        let (_sender, metrics) = metrics(1);
        for membership in [MembershipAtStart::HadPeers, MembershipAtStart::SoleMember] {
            assert!(matches!(
                RejoinEvidence::for_marker(membership, None, Some(metrics.clone())),
                RejoinEvidence::Standalone
            ));
        }
    }
}
