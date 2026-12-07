//! The leader's ACME loop (#1667).
//!
//! Every node runs it; only the leader acts. Each tick, the leader:
//!
//! 1. seeds the cluster's ACME settings from its own `[ingress]` section when
//!    the cluster has none, as GitOps seeds `[gitops]`;
//! 2. when an app has a `tls = "acme"` route, makes sure the cluster has an
//!    account with the configured CA, creating one and storing its sealed
//!    credentials in council state;
//! 3. orders a certificate for the first `acme` host that needs one, and
//!    stores the chain and its sealed key, or the failure and when to try
//!    again. One order at a time for the whole cluster.
//!
//! Followers only warn when their own `[ingress]` disagrees with the
//! cluster's settings: the cluster's win.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::council::{CouncilNode, CouncilResponse, RaftRequest};
use crate::wrapper::acme::client::{RetryAfterHint, create_account, open_account};
use crate::wrapper::acme::order::{IssuedCertificate, order_certificate, renewal_window};
use crate::wrapper::acme::schedule::{MAX_ORDER_BACKOFF, MIN_ORDER_BACKOFF, backoff, needs_order};
use crate::wrapper::acme::state::{AcmeCertificate, AcmeHostStatus, CERTIFICATE_KEY_WRAP_INFO};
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
    /// The CA's latest `Retry-After`, recorded by the account's transport.
    retry_after: RetryAfterHint,
    /// How long a node with no Raft seat may take to see a challenge.
    worker_grace: Duration,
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
            retry_after: RetryAfterHint::default(),
            worker_grace: Duration::ZERO,
        }
    }

    /// Give nodes with no Raft seat `grace` to fetch each challenge in the
    /// leader's security view before the CA is told to validate (#2751).
    pub fn with_worker_grace(mut self, grace: Duration) -> Self {
        self.worker_grace = grace;
        self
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
            return;
        }
        self.refresh_renewal_info(&settings, now_unix).await;
        self.issue_next(&settings, &wrapping_key, now_unix).await;
    }

    /// Ask the CA for the renewal window of the first certificate due a
    /// check (RFC 9773), and record what it says.
    async fn refresh_renewal_info(&mut self, settings: &AcmeSettings, now_unix: i64) {
        let due = self
            .council
            .read_desired(|desired| {
                desired
                    .acme
                    .certificates
                    .iter()
                    .find(|(_, certificate)| {
                        certificate.directory == settings.directory
                            && certificate
                                .ari_next_check_unix
                                .is_some_and(|next| next <= now_unix)
                    })
                    .map(|(host, certificate)| {
                        (
                            host.clone(),
                            certificate.chain_pem.clone(),
                            certificate.renewal_window,
                        )
                    })
            })
            .await;
        let Some((host, chain_pem, current)) = due else {
            return;
        };
        let Some(account) = self.account().cloned() else {
            return;
        };
        let (window, next_check_unix) = match renewal_window(&account, &chain_pem).await {
            Ok(Some((window, retry))) => {
                let wait = retry.clamp(MIN_ARI_RECHECK, MAX_ARI_RECHECK);
                (
                    Some(window),
                    Some(now_unix.saturating_add(wait.as_secs() as i64)),
                )
            }
            // No ARI at this CA: two-thirds it is, and no more asking.
            Ok(None) => (None, None),
            Err(error) => {
                self.log_once(format!(
                    "acme: asking the CA when to renew {host}: {error}; keeping what it said \
                     last, or two-thirds of the certificate's life"
                ));
                (
                    current,
                    Some(now_unix.saturating_add(ARI_ERROR_RECHECK.as_secs() as i64)),
                )
            }
        };
        let change = AcmeChange::RenewalInfo {
            host: host.clone(),
            window,
            next_check_unix,
        };
        if let Err(error) = self
            .council
            .write(RaftRequest::Acme(Box::new(change)))
            .await
        {
            crate::diag!("acme: could not record {host}'s renewal window: {error}");
        }
    }

    /// Order for the first `acme` host that needs a certificate, if any.
    async fn issue_next(
        &mut self,
        settings: &AcmeSettings,
        wrapping_key: &[u8; 32],
        now_unix: i64,
    ) {
        let due = self
            .council
            .read_desired(|desired| {
                let ingresses = desired
                    .apps
                    .values()
                    .filter_map(|spec| spec.ingress.as_ref());
                crate::wrapper::routing::acme_hosts(ingresses)
                    .into_iter()
                    .find(|host| {
                        needs_order(
                            desired.acme.certificates.get(host),
                            desired.acme.failing.get(host),
                            &settings.directory,
                            now_unix,
                        )
                    })
                    .map(|host| {
                        let failures = desired.acme.failing.get(&host).map_or(0, |f| f.failures);
                        // A renewal names the certificate it replaces when
                        // the CA speaks ARI.
                        let replaces = desired
                            .acme
                            .certificates
                            .get(&host)
                            .filter(|held| {
                                held.directory == settings.directory
                                    && held.renewal_window.is_some()
                            })
                            .map(|held| held.chain_pem.clone());
                        (host, failures, replaces)
                    })
            })
            .await;
        let Some((host, failures, replaces)) = due else {
            return;
        };
        let Some(account) = self.account().cloned() else {
            return;
        };
        crate::diag_stdout!(
            "acme: ordering a certificate for {host} from {}",
            settings.directory
        );
        let mut publisher = CouncilChallengePublisher::new(Arc::clone(&self.council))
            .with_worker_grace(self.worker_grace);
        let outcome = order_certificate(&account, &host, replaces.as_deref(), &mut publisher)
            .await
            .map_err(|error| error.to_string())
            .and_then(|issued| {
                seal_certificate(issued, wrapping_key, &settings.directory, now_unix)
            });
        let change = match outcome {
            Ok(certificate) => {
                crate::diag_stdout!(
                    "acme: stored a certificate for {host}, valid until {}",
                    unix_to_rfc3339(certificate.not_after_unix)
                );
                AcmeChange::Certificate {
                    host: host.clone(),
                    certificate,
                }
            }
            Err(error) => {
                let failures = failures.saturating_add(1);
                let backoff_until = now_unix.saturating_add(
                    backoff(failures, MIN_ORDER_BACKOFF, MAX_ORDER_BACKOFF).as_secs() as i64,
                );
                // A rate-limited CA says when to come back; never sooner.
                let next_attempt_unix = self
                    .retry_after
                    .take()
                    .map_or(backoff_until, |until| until.max(backoff_until));
                let wait =
                    Duration::from_secs(next_attempt_unix.saturating_sub(now_unix).max(0) as u64);
                crate::diag!(
                    "acme: the order for {host} failed ({failures} in a row), retrying in {}s: {error}",
                    wait.as_secs()
                );
                AcmeChange::Failed {
                    host: host.clone(),
                    status: AcmeHostStatus {
                        failures,
                        last_error: error,
                        last_failure_unix: now_unix,
                        next_attempt_unix,
                    },
                }
            }
        };
        match self
            .council
            .write(RaftRequest::Acme(Box::new(change)))
            .await
        {
            Ok(CouncilResponse::Refused { reason }) => {
                crate::diag!("acme: council state refused the outcome for {host}: {reason}");
            }
            Ok(_) => {}
            Err(error) => {
                crate::diag!("acme: could not record the outcome for {host}: {error}");
            }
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
            let account = open_account(settings, &stored, wrapping_key, &self.retry_after)
                .await
                .map_err(|error| format!("opening the cluster's ACME account: {error}"))?;
            self.account = Some((stored.account_url, account));
            return Ok(());
        }
        if now_unix < self.account_retry_at {
            return Ok(());
        }
        match create_account(settings, wrapping_key, now_unix, &self.retry_after).await {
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
                let backoff_until = now_unix.saturating_add(
                    backoff(
                        self.account_failures,
                        MIN_ACCOUNT_BACKOFF,
                        MAX_ACCOUNT_BACKOFF,
                    )
                    .as_secs() as i64,
                );
                self.account_retry_at = self
                    .retry_after
                    .take()
                    .map_or(backoff_until, |until| until.max(backoff_until));
                let wait = Duration::from_secs(
                    self.account_retry_at.saturating_sub(now_unix).max(0) as u64,
                );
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

/// The soonest the leader asks the CA about a certificate's renewal window
/// again, whatever the CA's `Retry-After` says.
const MIN_ARI_RECHECK: Duration = Duration::from_secs(60);

/// The longest the leader goes without asking. RFC 9773 has the CA say, in
/// `Retry-After`; Let's Encrypt says six hours.
const MAX_ARI_RECHECK: Duration = Duration::from_secs(24 * 60 * 60);

/// How long the leader waits to ask again after the CA's renewal
/// information couldn't be read.
const ARI_ERROR_RECHECK: Duration = Duration::from_secs(60 * 60);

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
    worker_grace: Duration,
}

impl CouncilChallengePublisher {
    /// A publisher writing through `council`, which must be the leader.
    pub fn new(council: Arc<CouncilNode>) -> Self {
        Self {
            council,
            worker_grace: Duration::ZERO,
        }
    }

    /// Also wait `grace` once the voters hold a challenge: how long a node
    /// with no Raft seat may take to fetch the leader's security view, which
    /// is how the challenge reaches it (#2751). Bun passes its security
    /// refresh interval and a second.
    pub fn with_worker_grace(mut self, grace: Duration) -> Self {
        self.worker_grace = grace;
        self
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
                tokio::time::sleep(self.worker_grace).await;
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

/// Seal an issued certificate's key for council state. The plaintext key
/// goes no further than this function.
fn seal_certificate(
    issued: IssuedCertificate,
    wrapping_key: &[u8; 32],
    directory: &str,
    now_unix: i64,
) -> Result<AcmeCertificate, String> {
    let sealed_key = crate::sesame::crypto::wrap_key(
        wrapping_key,
        &issued.key_pkcs8_der,
        CERTIFICATE_KEY_WRAP_INFO,
    )
    .map_err(|error| format!("sealing the certificate key: {error}"))?;
    Ok(AcmeCertificate {
        chain_pem: issued.chain_pem,
        sealed_key,
        not_before_unix: issued.not_before_unix,
        not_after_unix: issued.not_after_unix,
        issued_at_unix: now_unix,
        directory: directory.to_string(),
        renewal_window: None,
        // Ask the CA for its renewal window on the next tick.
        ari_next_check_unix: Some(now_unix),
    })
}

/// A Unix time as RFC 3339, for log lines.
fn unix_to_rfc3339(unix: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(unix)
        .ok()
        .and_then(|at| {
            at.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| unix.to_string())
}

/// Run [`AcmeLeader::tick`] every [`ACME_TICK`] until `shutdown`.
pub async fn run_acme_loop(
    council: Arc<CouncilNode>,
    local: Option<AcmeSettings>,
    worker_grace: Duration,
    shutdown: CancellationToken,
) {
    let mut leader = AcmeLeader::new(council, local).with_worker_grace(worker_grace);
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

    /// A sealed certificate unseals and serves with the same key, and its
    /// record never holds the key in clear.
    #[test]
    fn a_sealed_certificate_round_trips_to_the_listener() {
        let mut params =
            rcgen::CertificateParams::new(vec!["shop.example.com".to_string()]).unwrap();
        params.not_before = time::OffsetDateTime::from_unix_timestamp(1_000).unwrap();
        params.not_after = time::OffsetDateTime::from_unix_timestamp(4_000_000_000).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let leaf = params.self_signed(&key).unwrap();
        let issued = IssuedCertificate {
            chain_pem: leaf.pem(),
            key_pkcs8_der: key.serialize_der(),
            not_before_unix: 1_000,
            not_after_unix: 4_000_000_000,
        };
        let wrapping_key = [8; 32];
        let stored = seal_certificate(issued, &wrapping_key, "https://ca/dir", 2_000).unwrap();
        assert_eq!(stored.issued_at_unix, 2_000);
        let json = serde_json::to_string(&stored).unwrap();
        let der_text = format!("{:?}", key.serialize_der());
        assert!(!json.contains(&der_text[1..40]), "the key is sealed");

        let mut state = crate::wrapper::acme::AcmeState::default();
        state
            .apply(&AcmeChange::Certificate {
                host: "shop.example.com".to_string(),
                certificate: stored,
            })
            .unwrap();
        let served = crate::wrapper::acme::AcmeCertificates::default();
        assert!(served.load(&state, &wrapping_key).is_empty());
        assert!(served.get("shop.example.com", 3_000).is_some());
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
