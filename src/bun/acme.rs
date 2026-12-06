//! The leader's ACME loop (#1667).
//!
//! Every node runs it; only the leader acts. Each tick, the leader:
//!
//! 1. seeds the cluster's ACME settings from its own `[ingress]` section when
//!    the cluster has none, as GitOps seeds `[gitops]`;
//! 2. when an app has a `tls = "acme"` route, makes sure the cluster has an
//!    account with the configured CA, creating one and storing its sealed
//!    credentials in council state.
//!
//! Followers only warn when their own `[ingress]` disagrees with the
//! cluster's settings: the cluster's win.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::council::{CouncilNode, CouncilResponse, RaftRequest};
use crate::wrapper::acme::client::{create_account, open_account};
use crate::wrapper::acme::{AcmeChange, AcmeSettings};

/// How often the loop looks at council state.
pub const ACME_TICK: Duration = Duration::from_secs(5);

/// The shortest wait after a failed account creation; it doubles per
/// failure up to [`MAX_ACCOUNT_BACKOFF`].
const MIN_ACCOUNT_BACKOFF: Duration = Duration::from_secs(30);

/// The longest wait between account attempts. Let's Encrypt allows ten new
/// accounts per address every three hours.
const MAX_ACCOUNT_BACKOFF: Duration = Duration::from_secs(60 * 60);

/// The leader's working state between ticks. Nothing here is needed for
/// correctness after a leader change: council state holds it all.
pub struct AcmeLeader {
    council: Arc<CouncilNode>,
    /// This node's `[ingress]` ACME settings, if it names a contact.
    local: Option<AcmeSettings>,
    /// The account opened from council state, keyed by its URL, so the
    /// directory isn't fetched every tick.
    account: Option<(String, instant_acme::Account)>,
    /// Failed account attempts in a row, and when the next may start.
    account_failures: u32,
    account_retry_at: i64,
    /// The last line logged, so a repeating failure is logged once.
    last_logged: Option<String>,
}

impl AcmeLeader {
    /// A loop for `council`, seeding from `local` when the cluster has no
    /// settings.
    pub fn new(council: Arc<CouncilNode>, local: Option<AcmeSettings>) -> Self {
        Self {
            council,
            local,
            account: None,
            account_failures: 0,
            account_retry_at: 0,
            last_logged: None,
        }
    }

    /// One pass, as of `now_unix`. Does nothing on a follower.
    pub async fn tick(&mut self, now_unix: i64) {
        // One round: the loop asks again next tick (#1393).
        if !self.council.is_leader().await {
            self.account = None;
            return;
        }
        let (settings, account, wants_acme) = self
            .council
            .read_desired(|desired| {
                let ingresses = desired
                    .apps
                    .values()
                    .filter_map(|spec| spec.ingress.as_ref());
                (
                    desired.acme.settings.clone(),
                    desired.acme.account.clone(),
                    !crate::wrapper::routing::acme_hosts(ingresses).is_empty(),
                )
            })
            .await;
        let Some(settings) = settings else {
            self.seed().await;
            return;
        };
        if self.local.as_ref().is_some_and(|local| *local != settings) {
            self.log_once(format!(
                "acme: this node's [ingress] ACME settings differ from the cluster's; the \
                 cluster's are used ({} for {})",
                settings.directory, settings.contact
            ));
        }
        if !wants_acme {
            return;
        }
        let Some(wrapping_key) = self.council.wrapping_ikm().copied() else {
            self.log_once(
                "acme: this node has no cluster wrapping key ([security] master_key_path), so it \
                 can't seal an ACME account; no certificates are ordered while it leads"
                    .to_string(),
            );
            return;
        };
        if let Err(error) = self
            .ensure_account(&settings, account, &wrapping_key, now_unix)
            .await
        {
            self.log_once(format!("acme: {error}"));
        }
    }

    /// Write this node's settings as the cluster's, unless another node's
    /// got there first.
    async fn seed(&mut self) {
        let Some(local) = self.local.clone() else {
            return;
        };
        let request = RaftRequest::Acme(Box::new(AcmeChange::Settings {
            settings: local.clone(),
            seed: true,
        }));
        match self.council.write(request).await {
            Ok(CouncilResponse::Refused { reason }) => {
                self.log_once(format!(
                    "acme: not seeding the cluster's settings: {reason}"
                ));
            }
            Ok(_) => crate::diag_stdout!(
                "acme: seeded the cluster's ACME settings from this node's [ingress] ({} for {})",
                local.directory,
                local.contact
            ),
            Err(error) => self.log_once(format!("acme: could not seed the settings: {error}")),
        }
    }

    /// Open the cluster's account, creating it at the CA first if council
    /// state has none for this directory.
    async fn ensure_account(
        &mut self,
        settings: &AcmeSettings,
        stored: Option<crate::wrapper::acme::state::AcmeAccount>,
        wrapping_key: &[u8; 32],
        now_unix: i64,
    ) -> Result<(), String> {
        if let Some(stored) = stored.filter(|stored| stored.directory == settings.directory) {
            if self
                .account
                .as_ref()
                .is_some_and(|(url, _)| *url == stored.account_url)
            {
                return Ok(());
            }
            let account = open_account(settings, &stored, wrapping_key)
                .await
                .map_err(|error| format!("opening the cluster's ACME account: {error}"))?;
            self.account = Some((stored.account_url, account));
            return Ok(());
        }
        if now_unix < self.account_retry_at {
            return Ok(());
        }
        match create_account(settings, wrapping_key, now_unix).await {
            Ok((account, record)) => {
                let url = record.account_url.clone();
                let response = self
                    .council
                    .write(RaftRequest::Acme(Box::new(AcmeChange::Account(record))))
                    .await
                    .map_err(|error| format!("storing the new ACME account: {error}"))?;
                if let CouncilResponse::Refused { reason } = response {
                    return Err(format!("storing the new ACME account: {reason}"));
                }
                crate::diag_stdout!(
                    "acme: created the cluster's account {url} with {}",
                    settings.directory
                );
                self.account = Some((url, account));
                self.account_failures = 0;
                self.account_retry_at = 0;
                Ok(())
            }
            Err(error) => {
                self.account_failures = self.account_failures.saturating_add(1);
                let wait = backoff(
                    self.account_failures,
                    MIN_ACCOUNT_BACKOFF,
                    MAX_ACCOUNT_BACKOFF,
                );
                self.account_retry_at = now_unix.saturating_add(wait.as_secs() as i64);
                Err(format!(
                    "creating an account with {}: {error}; retrying in {}s",
                    settings.directory,
                    wait.as_secs()
                ))
            }
        }
    }

    fn log_once(&mut self, line: String) {
        if self.last_logged.as_ref() != Some(&line) {
            crate::diag!("{line}");
            self.last_logged = Some(line);
        }
    }

    /// The account this leader has open, for the issuer and for tests.
    pub fn account(&self) -> Option<&instant_acme::Account> {
        self.account.as_ref().map(|(_, account)| account)
    }
}

/// How long a challenge stays answerable if the leader never withdraws it,
/// say because it lost leadership mid-order.
const CHALLENGE_LIFETIME: Duration = Duration::from_secs(10 * 60);

/// The longest the leader waits for every voter to hold a challenge before
/// telling the CA anyway. A voter that slow is probably down, and the CA
/// asks whichever node the host's DNS names.
const CHALLENGE_REPLICATION_WAIT: Duration = Duration::from_secs(10);

/// Followers apply an entry once a heartbeat tells them it committed; this
/// covers that last step after their logs hold it.
const FOLLOWER_APPLY_GRACE: Duration = Duration::from_millis(500);

/// Puts challenges in council state for every node to answer (#1667).
///
/// Commit, then act: `publish` returns once every voter's log holds the
/// challenge (or [`CHALLENGE_REPLICATION_WAIT`] passes), so the CA is told
/// to validate only when the nodes can answer, the order the CA rotation
/// uses too.
pub struct CouncilChallengePublisher {
    council: Arc<CouncilNode>,
}

impl CouncilChallengePublisher {
    /// A publisher writing through `council`, which must be the leader.
    pub fn new(council: Arc<CouncilNode>) -> Self {
        Self { council }
    }

    async fn wait_for_voters(&self, log_index: u64) {
        let deadline = tokio::time::Instant::now() + CHALLENGE_REPLICATION_WAIT;
        let mut metrics = self.council.metrics();
        loop {
            // Copy what's needed out of the borrow in one statement.
            let behind = {
                let current = metrics.borrow_and_update();
                let voters: Vec<u64> = current.membership_config.membership().voter_ids().collect();
                let replication = current.replication.clone();
                let own = current.id;
                voters.into_iter().any(|voter| {
                    voter != own
                        && replication
                            .as_ref()
                            .and_then(|replication| replication.get(&voter).copied().flatten())
                            .is_none_or(|matched| matched.index < log_index)
                })
            };
            if !behind {
                tokio::time::sleep(FOLLOWER_APPLY_GRACE).await;
                return;
            }
            if tokio::time::timeout_at(deadline, metrics.changed())
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

impl crate::wrapper::acme::order::ChallengePublisher for CouncilChallengePublisher {
    async fn publish(
        &mut self,
        host: &str,
        token: &str,
        key_authorization: &str,
    ) -> Result<(), String> {
        let expires_at_unix =
            time::OffsetDateTime::now_utc().unix_timestamp() + CHALLENGE_LIFETIME.as_secs() as i64;
        let request = RaftRequest::Acme(Box::new(AcmeChange::AddChallenge {
            token: token.to_string(),
            challenge: crate::wrapper::acme::state::AcmeChallenge {
                host: host.to_string(),
                key_authorization: key_authorization.to_string(),
                expires_at_unix,
            },
        }));
        match self.council.write(request).await {
            Ok(CouncilResponse::Applied { log_index }) => {
                self.wait_for_voters(log_index).await;
                Ok(())
            }
            Ok(CouncilResponse::Refused { reason }) => {
                Err(format!("council state refused the challenge: {reason}"))
            }
            Ok(other) => Err(format!("unexpected council answer {other:?}")),
            Err(error) => Err(format!("writing the challenge: {error}")),
        }
    }

    async fn withdraw(&mut self, token: &str) {
        let request = RaftRequest::Acme(Box::new(AcmeChange::RemoveChallenge {
            token: token.to_string(),
        }));
        if let Err(error) = self.council.write(request).await {
            // It expires by itself; nodes stop answering it then.
            crate::diag!("acme: could not withdraw a challenge, it will expire: {error}");
        }
    }
}

/// `min` doubled per failure after the first, capped at `max`.
pub fn backoff(failures: u32, min: Duration, max: Duration) -> Duration {
    let doublings = failures.saturating_sub(1).min(20);
    min.saturating_mul(1 << doublings).min(max)
}

/// Run [`AcmeLeader::tick`] every [`ACME_TICK`] until `shutdown`.
pub async fn run_acme_loop(
    council: Arc<CouncilNode>,
    local: Option<AcmeSettings>,
    shutdown: CancellationToken,
) {
    let mut leader = AcmeLeader::new(council, local);
    let mut ticker = tokio::time::interval(ACME_TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            _ = ticker.tick() => {}
        }
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            _ = leader.tick(now) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_from_the_minimum_to_the_cap() {
        let min = Duration::from_secs(30);
        let max = Duration::from_secs(3600);
        assert_eq!(backoff(0, min, max), min);
        assert_eq!(backoff(1, min, max), min);
        assert_eq!(backoff(2, min, max), Duration::from_secs(60));
        assert_eq!(backoff(4, min, max), Duration::from_secs(240));
        assert_eq!(backoff(8, min, max), max);
        assert_eq!(backoff(u32::MAX, min, max), max);
    }

    async fn leader_council() -> Arc<CouncilNode> {
        use crate::council::log_store::MemLogStore;
        use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
        use crate::council::state_machine::CouncilStateMachine;
        use crate::council::types::{CouncilConfig, CouncilNodeInfo};

        let raft_router = InMemoryRaftRouter::new();
        let node = CouncilNode::new(
            1,
            CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(1, raft_router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            Some([3; 32]),
        )
        .await
        .unwrap();
        raft_router.register(1, &node).await;
        node.initialize(std::collections::BTreeMap::from([(
            1,
            CouncilNodeInfo {
                addr: "127.0.0.1:9444".parse().unwrap(),
                name: "node-1".into(),
            },
        )]))
        .await
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !node.is_leader().await {
            assert!(tokio::time::Instant::now() < deadline, "no leader");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Arc::new(node)
    }

    fn settings(contact: &str) -> AcmeSettings {
        AcmeSettings {
            directory: "https://127.0.0.1:1/dir".to_string(),
            contact: contact.to_string(),
            directory_roots_pem: None,
        }
    }

    #[tokio::test]
    async fn the_leader_seeds_the_cluster_settings_once() {
        let council = leader_council().await;
        let mut first = AcmeLeader::new(Arc::clone(&council), Some(settings("a@example.com")));
        first.tick(0).await;
        let seeded = council
            .read_desired(|desired| desired.acme.settings.clone())
            .await;
        assert_eq!(seeded, Some(settings("a@example.com")));

        // Another node's section never replaces them.
        let mut second = AcmeLeader::new(Arc::clone(&council), Some(settings("b@example.com")));
        second.tick(0).await;
        let kept = council
            .read_desired(|desired| desired.acme.settings.clone())
            .await;
        assert_eq!(kept, Some(settings("a@example.com")));
        council.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn no_account_is_made_while_no_route_asks_for_acme() {
        let council = leader_council().await;
        let mut leader = AcmeLeader::new(Arc::clone(&council), Some(settings("a@example.com")));
        leader.tick(0).await;
        // The directory doesn't answer; with no `acme` route, nothing tries.
        leader.tick(0).await;
        assert_eq!(leader.account_failures, 0);
        assert!(
            council
                .read_desired(|desired| desired.acme.account.is_none())
                .await
        );
        council.shutdown().await.unwrap();
    }
}
