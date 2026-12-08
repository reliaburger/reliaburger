//! The leader's ACME loop (#1667).
//!
//! Every node runs it; only the leader acts. Each tick, the leader:
//!
//! 1. seeds the cluster's ACME settings from its own `[ingress]` section when
//!    the cluster has none, as GitOps seeds `[gitops]`;
//! 2. withdraws challenges that expired (a leader that died mid-order left
//!    them) and forgets hosts no route asks for any more;
//! 3. when an app has a `tls = "acme"` route, makes sure the cluster has an
//!    account with the configured CA, creating one and storing its sealed
//!    credentials in council state, or recording why it can't;
//! 4. asks the CA for renewal windows (ARI) and orders a certificate for the
//!    first `acme` host that needs one, storing the chain and its sealed key,
//!    or the failure and when to try again. One order at a time for the
//!    whole cluster, and none while the CA says it's rate-limiting us.
//!
//! Backoff lives in council state, so a new leader honours it, and in this
//! struct too, so a write that fails or is refused never turns into a CA
//! request every tick (review M1).
//!
//! Followers only warn when their own `[ingress]` disagrees with the
//! cluster's settings: the cluster's win.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::council::{CouncilNode, CouncilResponse, RaftRequest};
use crate::wrapper::acme::client::{RetryAfterHint, create_account, open_account};
use crate::wrapper::acme::order::{IssuedCertificate, order_certificate, renewal_window};
use crate::wrapper::acme::schedule::{MAX_ORDER_BACKOFF, MIN_ORDER_BACKOFF, backoff, needs_order};
use crate::wrapper::acme::state::{
    AcmeAccount, AcmeCertificate, AcmeHostStatus, CERTIFICATE_KEY_WRAP_INFO,
    CHALLENGE_LIFETIME_SECS, CaPause,
};
use crate::wrapper::acme::{AcmeChange, AcmeSettings};

/// How often the loop looks at council state.
pub const ACME_TICK: Duration = Duration::from_secs(5);

/// The shortest wait after a failed account creation; it doubles per
/// failure up to [`MAX_ACCOUNT_BACKOFF`].
const MIN_ACCOUNT_BACKOFF: Duration = Duration::from_secs(30);

/// The longest wait between account attempts. Let's Encrypt allows ten new
/// accounts per address every three hours.
const MAX_ACCOUNT_BACKOFF: Duration = Duration::from_secs(60 * 60);

/// A host's or the account's failures in a row, and when it may try again.
#[derive(Debug, Clone, Copy, Default)]
struct Backoff {
    failures: u32,
    retry_at: i64,
}

/// The open account, and what it was opened with: a settings change (new
/// roots, say) opens it again.
struct OpenAccount {
    url: String,
    settings: AcmeSettings,
    account: instant_acme::Account,
}

/// The leader's working state between ticks. Council state holds what a
/// new leader needs; this holds what keeps a failing write from becoming a
/// CA request every tick.
pub struct AcmeLeader {
    council: Arc<CouncilNode>,
    /// This node's `[ingress]` ACME settings, if it names a contact.
    local: Option<AcmeSettings>,
    /// The account opened from council state, so the directory isn't
    /// fetched every tick.
    account: Option<OpenAccount>,
    /// An account the CA created whose record didn't reach council state
    /// yet: written again before anything else, never created twice.
    unstored_account: Option<(instant_acme::Account, AcmeAccount)>,
    /// Account failures in a row, and when the next attempt may start.
    account_backoff: Backoff,
    /// Each host's failures in a row and next attempt, beside council
    /// state's record. The later of the two wins.
    host_backoff: HashMap<String, Backoff>,
    /// The CA is rate-limiting us until then, beside council state's pause.
    ca_paused_until: i64,
    /// The last line logged, so a repeating failure is logged once.
    last_logged: Option<String>,
    /// The CA's latest `Retry-After`, recorded by the account's transport.
    retry_after: RetryAfterHint,
    /// Checks each node's ingress answers a challenge before the CA is told
    /// to validate (review M6).
    probe: Option<IngressProbe>,
}

/// What the leader reads from council state at the start of a tick.
struct TickView {
    settings: Option<AcmeSettings>,
    account: Option<AcmeAccount>,
    account_failing: bool,
    routed: std::collections::BTreeSet<String>,
    expired_challenges: Vec<String>,
    unrouted: Vec<String>,
    ca_paused_until: i64,
}

impl AcmeLeader {
    /// A loop for `council`, seeding from `local` when the cluster has no
    /// settings.
    pub fn new(council: Arc<CouncilNode>, local: Option<AcmeSettings>) -> Self {
        Self {
            council,
            local,
            account: None,
            unstored_account: None,
            account_backoff: Backoff::default(),
            host_backoff: HashMap::new(),
            ca_paused_until: 0,
            last_logged: None,
            retry_after: RetryAfterHint::default(),
            probe: None,
        }
    }

    /// Before telling the CA to validate, check that every ingress node
    /// `probe` names answers the challenge.
    pub fn with_ingress_probe(mut self, probe: IngressProbe) -> Self {
        self.probe = Some(probe);
        self
    }

    /// One pass, as of `now_unix`. Does nothing on a follower.
    pub async fn tick(&mut self, now_unix: i64) {
        // One round: the loop asks again next tick (#1393).
        if !self.council.is_leader().await {
            self.account = None;
            return;
        }
        let view = self
            .council
            .read_desired(|desired| {
                let ingresses = desired
                    .apps
                    .values()
                    .filter_map(|spec| spec.ingress.as_ref());
                let routed = crate::wrapper::routing::acme_hosts(ingresses);
                // Hosts no route asks for: their failure records at once,
                // their certificates once expired (review L1). A route
                // that comes back within a certificate's life keeps it.
                let unrouted = desired
                    .acme
                    .failing
                    .keys()
                    .filter(|host| !routed.contains(*host))
                    .chain(
                        desired
                            .acme
                            .certificates
                            .iter()
                            .filter(|(host, certificate)| {
                                !routed.contains(*host) && certificate.not_after_unix <= now_unix
                            })
                            .map(|(host, _)| host),
                    )
                    .cloned()
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect();
                TickView {
                    settings: desired.acme.settings.clone(),
                    account: desired.acme.account.clone(),
                    account_failing: desired.acme.account_failing.is_some(),
                    expired_challenges: desired.acme.expired_challenges(now_unix),
                    unrouted,
                    ca_paused_until: desired
                        .acme
                        .ca_paused
                        .as_ref()
                        .map_or(0, |pause| pause.until_unix),
                    routed,
                }
            })
            .await;
        let Some(settings) = view.settings.clone() else {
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
        self.tidy(&view).await;
        if view.routed.is_empty() {
            return;
        }
        if now_unix < self.ca_paused_until.max(view.ca_paused_until) {
            return;
        }
        let Some(wrapping_key) = self.council.wrapping_ikm().copied() else {
            self.account_failed(
                "this node has no cluster wrapping key ([security] master_key_path), so it \
                 can't seal or open the ACME account"
                    .to_string(),
                now_unix,
            )
            .await;
            return;
        };
        if !self
            .ensure_account(&settings, &view, &wrapping_key, now_unix)
            .await
        {
            return;
        }
        self.refresh_renewal_info(&settings, now_unix).await;
        self.issue_next(&settings, &wrapping_key, now_unix).await;
    }

    /// Withdraw expired challenges and forget unrouted hosts.
    async fn tidy(&mut self, view: &TickView) {
        let changes = view
            .expired_challenges
            .iter()
            .map(|token| AcmeChange::RemoveChallenge {
                token: token.clone(),
            })
            .chain(
                view.unrouted
                    .iter()
                    .map(|host| AcmeChange::Forget { host: host.clone() }),
            );
        for change in changes {
            if let Err(error) = self
                .council
                .write(RaftRequest::Acme(Box::new(change)))
                .await
            {
                self.log_once(format!("acme: could not tidy council state: {error}"));
                return;
            }
        }
        for host in &view.unrouted {
            self.host_backoff.remove(host);
        }
    }

    /// Take the CA's `Retry-After`, if it sent one, and pause every request
    /// to it until then, cluster-wide (review M5). Returns the time.
    async fn note_rate_limit(&mut self, reason: &str) -> Option<i64> {
        let until = self.retry_after.take()?;
        self.ca_paused_until = self.ca_paused_until.max(until);
        crate::diag!(
            "acme: the CA is rate-limiting the cluster; no requests to it until {}: {reason}",
            unix_to_rfc3339(until)
        );
        let change = AcmeChange::PauseCa {
            pause: Some(CaPause {
                until_unix: until,
                reason: reason.to_string(),
            }),
        };
        if let Err(error) = self
            .council
            .write(RaftRequest::Acme(Box::new(change)))
            .await
        {
            crate::diag!("acme: could not record the CA's pause: {error}");
        }
        Some(until)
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
                let error = error.to_string();
                let paused = self.note_rate_limit(&error).await;
                self.log_once(format!(
                    "acme: asking the CA when to renew {host}: {error}; keeping what it said \
                     last, or two-thirds of the certificate's life"
                ));
                let recheck = now_unix.saturating_add(ARI_ERROR_RECHECK.as_secs() as i64);
                (
                    current,
                    Some(paused.map_or(recheck, |until| until.max(recheck))),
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
        let backoff_now = &self.host_backoff;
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
                        backoff_now
                            .get(host)
                            .is_none_or(|held| held.retry_at <= now_unix)
                            && needs_order(
                                desired.acme.certificates.get(host),
                                desired.acme.failing.get(host),
                                &settings.directory,
                                now_unix,
                            )
                    })
                    .map(|host| {
                        let failures = desired
                            .acme
                            .failing
                            .get(&host)
                            .map_or(0, |f| f.failures)
                            .max(backoff_now.get(&host).map_or(0, |held| held.failures));
                        // A renewal names the certificate it replaces when
                        // the CA speaks ARI, and the certificate hasn't
                        // expired: an expired one isn't being replaced, and
                        // naming it can only get the order refused (H1).
                        let replaces = desired
                            .acme
                            .certificates
                            .get(&host)
                            .filter(|held| {
                                held.directory == settings.directory
                                    && held.renewal_window.is_some()
                                    && held.not_after_unix > now_unix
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
        let mut publisher = CouncilChallengePublisher::new(Arc::clone(&self.council));
        if let Some(probe) = &self.probe {
            publisher = publisher.with_ingress_probe(probe.clone());
        }
        let outcome = order_certificate(&account, &host, replaces.as_deref(), &mut publisher)
            .await
            .map_err(|error| error.to_string());
        // An order can take minutes: back off from when it ended (L2).
        let ended = time::OffsetDateTime::now_utc()
            .unix_timestamp()
            .max(now_unix);
        let outcome = outcome
            .and_then(|issued| seal_certificate(issued, wrapping_key, &settings.directory, ended));
        let (change, failed) = match outcome {
            Ok(certificate) => {
                crate::diag_stdout!(
                    "acme: stored a certificate for {host}, valid until {}",
                    unix_to_rfc3339(certificate.not_after_unix)
                );
                (
                    AcmeChange::Certificate {
                        host: host.clone(),
                        certificate,
                    },
                    false,
                )
            }
            Err(error) => {
                let failures = failures.saturating_add(1);
                let backoff_until = ended.saturating_add(
                    backoff(failures, MIN_ORDER_BACKOFF, MAX_ORDER_BACKOFF).as_secs() as i64,
                );
                // A rate-limited CA says when to come back; never sooner.
                let next_attempt_unix = self
                    .note_rate_limit(&error)
                    .await
                    .map_or(backoff_until, |until| until.max(backoff_until));
                self.host_backoff.insert(
                    host.clone(),
                    Backoff {
                        failures,
                        retry_at: next_attempt_unix,
                    },
                );
                crate::diag!(
                    "acme: the order for {host} failed ({failures} in a row), retrying in {}s: {error}",
                    next_attempt_unix.saturating_sub(ended).max(0)
                );
                (
                    AcmeChange::Failed {
                        host: host.clone(),
                        status: AcmeHostStatus {
                            failures,
                            last_error: error,
                            last_failure_unix: ended,
                            next_attempt_unix,
                        },
                    },
                    true,
                )
            }
        };
        let written = match self
            .council
            .write(RaftRequest::Acme(Box::new(change)))
            .await
        {
            Ok(CouncilResponse::Refused { reason }) => {
                crate::diag!("acme: council state refused the outcome for {host}: {reason}");
                false
            }
            Ok(_) => true,
            Err(error) => {
                crate::diag!("acme: could not record the outcome for {host}: {error}");
                false
            }
        };
        if !failed && written {
            self.host_backoff.remove(&host);
        } else if !failed {
            // A certificate council state didn't take: the CA issued it, so
            // ordering again at once would only spend the CA's duplicate
            // limit. Back off as for a failure (review M1).
            let held = self.host_backoff.entry(host).or_default();
            held.failures = held.failures.saturating_add(1);
            held.retry_at = ended.saturating_add(
                backoff(held.failures, MIN_ORDER_BACKOFF, MAX_ORDER_BACKOFF).as_secs() as i64,
            );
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

    /// Record that the account couldn't be created or opened, in memory
    /// and in council state, and back off.
    async fn account_failed(&mut self, error: String, now_unix: i64) {
        if now_unix < self.account_backoff.retry_at {
            return;
        }
        let failures = self.account_backoff.failures.saturating_add(1);
        let backoff_until = now_unix.saturating_add(
            backoff(failures, MIN_ACCOUNT_BACKOFF, MAX_ACCOUNT_BACKOFF).as_secs() as i64,
        );
        let retry_at = self
            .note_rate_limit(&error)
            .await
            .map_or(backoff_until, |until| until.max(backoff_until));
        self.account_backoff = Backoff { failures, retry_at };
        self.log_once(format!(
            "acme: {error}; trying again in {}s",
            retry_at.saturating_sub(now_unix).max(0)
        ));
        let change = AcmeChange::AccountFailed {
            status: AcmeHostStatus {
                failures,
                last_error: error,
                last_failure_unix: now_unix,
                next_attempt_unix: retry_at,
            },
        };
        if let Err(error) = self
            .council
            .write(RaftRequest::Acme(Box::new(change)))
            .await
        {
            crate::diag!("acme: could not record the account failure: {error}");
        }
    }

    /// Store an account record, clearing any recorded account failure.
    async fn store_account(&mut self, record: &AcmeAccount) -> Result<(), String> {
        match self
            .council
            .write(RaftRequest::Acme(Box::new(AcmeChange::Account(
                record.clone(),
            ))))
            .await
        {
            Ok(CouncilResponse::Refused { reason }) => Err(reason),
            Ok(_) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Make sure the cluster's account is open: open the stored one, store
    /// one the CA created but council state didn't take, or create one.
    /// Returns whether it's open. Failures are recorded and backed off.
    async fn ensure_account(
        &mut self,
        settings: &AcmeSettings,
        view: &TickView,
        wrapping_key: &[u8; 32],
        now_unix: i64,
    ) -> bool {
        if let Some(stored) = view
            .account
            .clone()
            .filter(|stored| stored.directory == settings.directory)
        {
            self.unstored_account = None;
            let open = self
                .account
                .as_ref()
                .is_some_and(|open| open.url == stored.account_url && open.settings == *settings);
            if !open {
                if now_unix < self.account_backoff.retry_at {
                    return false;
                }
                match open_account(settings, &stored, wrapping_key, &self.retry_after).await {
                    Ok(account) => {
                        self.account = Some(OpenAccount {
                            url: stored.account_url.clone(),
                            settings: settings.clone(),
                            account,
                        });
                        self.account_backoff = Backoff::default();
                    }
                    Err(error) => {
                        self.account = None;
                        self.account_failed(
                            format!("opening the cluster's ACME account: {error}"),
                            now_unix,
                        )
                        .await;
                        return false;
                    }
                }
            }
            self.update_contact(settings, &stored, view.account_failing)
                .await;
            return true;
        }
        if now_unix < self.account_backoff.retry_at {
            return false;
        }
        // The CA made it already; only council state is missing it.
        if let Some((account, record)) = self.unstored_account.take() {
            return self
                .adopt_new_account(settings, account, record, now_unix)
                .await;
        }
        match create_account(settings, wrapping_key, now_unix, &self.retry_after).await {
            Ok((account, record)) => {
                self.adopt_new_account(settings, account, record, now_unix)
                    .await
            }
            Err(error) => {
                self.account_failed(
                    format!("creating an account with {}: {error}", settings.directory),
                    now_unix,
                )
                .await;
                false
            }
        }
    }

    async fn adopt_new_account(
        &mut self,
        settings: &AcmeSettings,
        account: instant_acme::Account,
        record: AcmeAccount,
        now_unix: i64,
    ) -> bool {
        if let Err(error) = self.store_account(&record).await {
            let url = record.account_url.clone();
            self.unstored_account = Some((account, record));
            // Not a CA failure: keep the account, retry the write later.
            let failures = self.account_backoff.failures.saturating_add(1);
            self.account_backoff = Backoff {
                failures,
                retry_at: now_unix.saturating_add(
                    backoff(failures, MIN_ACCOUNT_BACKOFF, MAX_ACCOUNT_BACKOFF).as_secs() as i64,
                ),
            };
            self.log_once(format!(
                "acme: the CA created account {url}, but council state didn't store it yet: {error}"
            ));
            return false;
        }
        crate::diag_stdout!(
            "acme: created the cluster's account {} with {}",
            record.account_url,
            settings.directory
        );
        self.account = Some(OpenAccount {
            url: record.account_url,
            settings: settings.clone(),
            account,
        });
        self.account_backoff = Backoff::default();
        true
    }

    /// Bring the CA's contact for the account in line with the settings
    /// (review L5), and clear a stale account failure.
    async fn update_contact(
        &mut self,
        settings: &AcmeSettings,
        stored: &AcmeAccount,
        failing: bool,
    ) {
        let Some(open) = &self.account else {
            return;
        };
        if stored.contact != settings.contact {
            let contact = format!("mailto:{}", settings.contact);
            if let Err(error) = open.account.update_contacts(&[contact.as_str()]).await {
                self.log_once(format!(
                    "acme: could not change the account's contact to {}: {error}",
                    settings.contact
                ));
                return;
            }
        } else if !failing {
            return;
        }
        let record = AcmeAccount {
            contact: settings.contact.clone(),
            ..stored.clone()
        };
        if let Err(error) = self.store_account(&record).await {
            self.log_once(format!(
                "acme: could not update the account record: {error}"
            ));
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
        self.account.as_ref().map(|open| &open.account)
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

/// The longest the leader waits for every voter to hold a challenge before
/// telling the CA anyway. A voter that slow is probably down, and the CA
/// asks whichever node the host's DNS names.
const CHALLENGE_REPLICATION_WAIT: Duration = Duration::from_secs(10);

/// Followers apply an entry once a heartbeat tells them it committed; this
/// covers that last step after their logs hold it, when there's no probe.
const FOLLOWER_APPLY_GRACE: Duration = Duration::from_millis(500);

/// The longest the leader waits for every ingress node to answer a
/// challenge. A node with no Raft seat fetches it in the leader's view
/// every five seconds, and a fetch can take ten.
const INGRESS_PROBE_DEADLINE: Duration = Duration::from_secs(20);

/// How long one probe request may take.
const INGRESS_PROBE_REQUEST: Duration = Duration::from_secs(2);

/// Checks that each ingress node answers a challenge (review M6).
///
/// A node with no Raft seat sees a challenge only once it has fetched the
/// leader's security view, which no Raft metric shows. So the leader asks
/// every node's plain listener for the challenge, with the real `Host`,
/// until each answers it. A node that refuses the connection has no
/// ingress (or is down) and is left out; the CA can't reach it either.
#[derive(Clone)]
pub struct IngressProbe {
    addresses: Arc<dyn Fn() -> Vec<SocketAddr> + Send + Sync>,
    client: reqwest::Client,
}

impl std::fmt::Debug for IngressProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngressProbe").finish_non_exhaustive()
    }
}

impl IngressProbe {
    /// A probe asking the plain listeners `addresses` names, when asked.
    pub fn new(
        addresses: impl Fn() -> Vec<SocketAddr> + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let client = crate::http_client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(INGRESS_PROBE_REQUEST)
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            addresses: Arc::new(addresses),
            client,
        })
    }

    /// Wait until every node answers `token` for `host` with
    /// `key_authorization`, or [`INGRESS_PROBE_DEADLINE`] passes. Returns
    /// the nodes that still didn't.
    pub async fn wait_until_answered(
        &self,
        host: &str,
        token: &str,
        key_authorization: &str,
    ) -> Vec<SocketAddr> {
        let deadline = tokio::time::Instant::now() + INGRESS_PROBE_DEADLINE;
        let mut pending = (self.addresses)();
        let path = format!(
            "{}{token}",
            crate::wrapper::acme::state::CHALLENGE_PATH_PREFIX
        );
        loop {
            let mut still = Vec::new();
            for address in pending {
                let answer = self
                    .client
                    .get(format!("http://{address}{path}"))
                    .header(reqwest::header::HOST, host)
                    .send()
                    .await;
                match answer {
                    Ok(response) if response.status().is_success() => {
                        if response.text().await.ok().as_deref() != Some(key_authorization) {
                            still.push(address);
                        }
                    }
                    Ok(_) => still.push(address),
                    // No listener there: no ingress, or a node that's down.
                    Err(error) if error.is_connect() => {}
                    Err(_) => still.push(address),
                }
            }
            if still.is_empty() || tokio::time::Instant::now() >= deadline {
                return still;
            }
            pending = still;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

/// Puts challenges in council state for every node to answer (#1667).
///
/// Commit, then act: `publish` returns once every voter's log holds the
/// challenge (or [`CHALLENGE_REPLICATION_WAIT`] passes) and, with a probe,
/// once every ingress node answers it, so the CA is told to validate only
/// when the nodes can answer, the order the CA rotation uses too.
pub struct CouncilChallengePublisher {
    council: Arc<CouncilNode>,
    probe: Option<IngressProbe>,
}

impl CouncilChallengePublisher {
    /// A publisher writing through `council`, which must be the leader.
    pub fn new(council: Arc<CouncilNode>) -> Self {
        Self {
            council,
            probe: None,
        }
    }

    /// Also wait until every ingress node `probe` names answers each
    /// challenge, which covers nodes with no Raft seat (#2751).
    pub fn with_ingress_probe(mut self, probe: IngressProbe) -> Self {
        self.probe = Some(probe);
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
            time::OffsetDateTime::now_utc().unix_timestamp() + CHALLENGE_LIFETIME_SECS;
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
                match &self.probe {
                    Some(probe) => {
                        let silent = probe
                            .wait_until_answered(host, token, key_authorization)
                            .await;
                        if !silent.is_empty() {
                            crate::diag!(
                                "acme: telling the CA to validate {host} although {silent:?} \
                                 didn't answer the challenge in time"
                            );
                        }
                    }
                    None => tokio::time::sleep(FOLLOWER_APPLY_GRACE).await,
                }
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
            // It expires by itself, and the leader's sweep removes it then.
            crate::diag!("acme: could not withdraw a challenge, it will expire: {error}");
        }
    }

    async fn still_leads(&mut self) -> bool {
        // One round, before each step that costs at the CA (#1393).
        self.council.is_leader().await
    }
}

/// Seal an issued certificate's key for council state. The plaintext key
/// goes no further than this function, and is wiped when it's dropped.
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
    probe: Option<IngressProbe>,
    shutdown: CancellationToken,
) {
    let mut leader = AcmeLeader::new(council, local);
    if let Some(probe) = probe {
        leader = leader.with_ingress_probe(probe);
    }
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
            key_pkcs8_der: zeroize::Zeroizing::new(key.serialize_der()),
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

    /// Apply one app with a `tls = "acme"` route for `host`.
    async fn route(council: &CouncilNode, host: &str) {
        let config = crate::config::Config::parse(&format!(
            "[app.shop]\nimage = \"shop:v1\"\nport = 8080\n[app.shop.ingress]\nhost = \"{host}\"\ntls = \"acme\"\n"
        ))
        .unwrap();
        council
            .write(RaftRequest::AppSpec {
                app_id: crate::meat::AppId::new("shop", "default"),
                spec: Box::new(config.app["shop"].clone()),
            })
            .await
            .unwrap();
    }

    /// Review gap: a CA that rate-limits account creation (429 with
    /// Retry-After) leaves an account failure and a cluster-wide pause in
    /// council state, and isn't asked again before the pause ends.
    #[tokio::test]
    async fn a_rate_limited_account_pauses_the_ca_and_is_recorded() {
        use crate::wrapper::acme::fake_ca::{Answer, FakeCa};
        let ca = FakeCa::start(
            Answer::RateLimited {
                retry_after_secs: 3600,
            },
            Answer::Fail,
        )
        .await;
        let council = leader_council().await;
        route(&council, "shop.example.com").await;
        let mut leader = AcmeLeader::new(Arc::clone(&council), Some(ca.settings()));
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        leader.tick(now).await; // seeds
        leader.tick(now).await; // asks the CA, which says wait an hour
        assert_eq!(ca.account_requests(), 1);
        let (failing, pause) = council
            .read_desired(|desired| {
                (
                    desired.acme.account_failing.clone(),
                    desired.acme.ca_paused.clone(),
                )
            })
            .await;
        let failing = failing.expect("the account failure is recorded");
        assert!(failing.last_error.contains("rateLimited"), "{failing:?}");
        let pause = pause.expect("the CA is paused");
        assert!(pause.until_unix >= now + 3600, "{pause:?}");

        // Neither this leader nor a new one asks again during the pause.
        leader.tick(now + 60).await;
        let mut successor = AcmeLeader::new(Arc::clone(&council), Some(ca.settings()));
        successor.tick(now + 60).await;
        assert_eq!(ca.account_requests(), 1);
        council.shutdown().await.unwrap();
    }

    /// Review gap: a failed order is recorded with its backoff, and the CA
    /// isn't asked again until the backoff ends, even when council state
    /// lost the record (review M1).
    #[tokio::test]
    async fn a_failed_order_backs_off_even_when_its_record_is_lost() {
        use crate::wrapper::acme::fake_ca::{Answer, FakeCa};
        let ca = FakeCa::start(Answer::Grant, Answer::Fail).await;
        let council = leader_council().await;
        route(&council, "shop.example.com").await;
        let mut leader = AcmeLeader::new(Arc::clone(&council), Some(ca.settings()));
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        leader.tick(now).await; // seeds
        leader.tick(now).await; // account, then the order the CA refuses
        assert_eq!(ca.account_requests(), 1);
        assert_eq!(ca.order_requests(), 1);
        let failing = council
            .read_desired(|desired| desired.acme.failing.get("shop.example.com").cloned())
            .await
            .expect("the failure is recorded");
        assert_eq!(failing.failures, 1);
        assert!(failing.last_error.contains("serverInternal"), "{failing:?}");
        assert!(failing.next_attempt_unix >= now + 60);

        // Lose the record, as a write that never landed would.
        council
            .write(RaftRequest::Acme(Box::new(AcmeChange::Forget {
                host: "shop.example.com".to_string(),
            })))
            .await
            .unwrap();
        leader.tick(now + 5).await;
        leader.tick(now + 10).await;
        assert_eq!(ca.order_requests(), 1, "the in-memory backoff holds");

        // Once it ends, the next order goes out and counts the failure.
        leader.tick(now + 3_600).await;
        assert_eq!(ca.order_requests(), 2);
        council.shutdown().await.unwrap();
    }

    /// Review M2: the leader withdraws challenges a dead leader leaked.
    #[tokio::test]
    async fn the_leader_sweeps_expired_challenges() {
        let council = leader_council().await;
        let mut leader = AcmeLeader::new(Arc::clone(&council), Some(settings("a@example.com")));
        leader.tick(0).await; // seeds
        council
            .write(RaftRequest::Acme(Box::new(AcmeChange::AddChallenge {
                token: "evaGxfADs6pSRb2LAv9IZf17Dt3juxGJ-PCt92wr-oA".to_string(),
                challenge: crate::wrapper::acme::state::AcmeChallenge {
                    host: "shop.example.com".to_string(),
                    key_authorization: "x".to_string(),
                    expires_at_unix: 100,
                },
            })))
            .await
            .unwrap();
        leader.tick(99).await;
        assert_eq!(
            council
                .read_desired(|desired| desired.acme.challenges.len())
                .await,
            1
        );
        leader.tick(100).await;
        assert!(
            council
                .read_desired(|desired| desired.acme.challenges.is_empty())
                .await
        );
        council.shutdown().await.unwrap();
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
        assert_eq!(leader.account_backoff.failures, 0);
        assert!(
            council
                .read_desired(|desired| desired.acme.account.is_none())
                .await
        );
        council.shutdown().await.unwrap();
    }
}
