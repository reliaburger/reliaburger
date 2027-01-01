//! What the cluster keeps about ACME in council state (#1667).
//!
//! Everything a node needs to answer a challenge or serve a certificate is
//! here, replicated by Raft, so any node can do either without asking the
//! leader. The leader is the only writer: it creates the account, places
//! orders, and records what came of them through [`AcmeChange`].
//!
//! Private keys never appear in clear. The account's credentials and each
//! certificate's key are sealed with the cluster's wrapping key, as the CA
//! keys and the GitOps credentials are.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::sesame::types::WrappedKey;

/// Let's Encrypt's production directory, the default CA.
pub const LETS_ENCRYPT_DIRECTORY: &str = "https://acme-v02.api.letsencrypt.org/directory";

/// Most challenges council state holds at once. One order per host runs at
/// a time and an HTTP-01 order for one name has one challenge, so this is
/// far above what a cluster needs; it stops a bug from filling the state.
pub const MAX_CHALLENGES: usize = 64;

/// Most hosts council state keeps certificates or order records for.
pub const MAX_HOSTS: usize = 1024;

/// Longest error text kept per host, in characters.
pub const MAX_ERROR_CHARS: usize = 512;

/// How long a challenge stays answerable if the leader never withdraws it,
/// in seconds: a leader that died mid-order, say. An expired challenge is
/// pruned when the next one is added, and by the leader's sweep.
pub const CHALLENGE_LIFETIME_SECS: i64 = 10 * 60;

/// HKDF info for the sealed account credentials.
pub const ACCOUNT_WRAP_INFO: &str = "reliaburger-acme-account-wrap-v1";

/// HKDF info for a sealed certificate key.
pub const CERTIFICATE_KEY_WRAP_INFO: &str = "reliaburger-acme-certificate-key-wrap-v1";

/// The cluster's ACME settings: which CA, and who it may write to.
///
/// Seeded from the first node whose `[ingress]` names a contact, and
/// changed with `RaftRequest::Acme` only. Every leader uses these, never its
/// own `node.toml`, so a leader change never switches CA.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcmeSettings {
    /// The ACME directory URL. Must be `https`.
    pub directory: String,
    /// The account's contact email, without `mailto:`.
    pub contact: String,
    /// Extra trust anchors, as PEM, for the TLS connection to the directory.
    /// `None` trusts the public web roots only. A test CA such as Pebble
    /// serves its directory with its own root, which goes here.
    pub directory_roots_pem: Option<String>,
}

impl AcmeSettings {
    /// Check the settings before they are written: an `https` directory, an
    /// email-shaped contact, and roots that parse as PEM certificates.
    pub fn validate(&self) -> Result<(), String> {
        let url = url::Url::parse(&self.directory).map_err(|error| {
            format!("acme_directory {:?} is not a URL: {error}", self.directory)
        })?;
        if url.scheme() != "https" {
            return Err(format!(
                "acme_directory {:?} must be an https URL",
                self.directory
            ));
        }
        // A user or password in the URL would be stored and shown in clear.
        if !url.username().is_empty() || url.password().is_some() {
            return Err("acme_directory must not carry a user name or password".to_string());
        }
        if url.host_str().is_none_or(str::is_empty) {
            return Err(format!("acme_directory {:?} names no host", self.directory));
        }
        validate_contact(&self.contact)?;
        if let Some(pem) = &self.directory_roots_pem {
            let roots = parse_pem_certificates(pem)?;
            if roots.is_empty() {
                return Err("acme_ca_root holds no PEM certificate".to_string());
            }
        }
        Ok(())
    }
}

/// An email address the CA can write to: one `@`, something either side,
/// no whitespace, and none of the characters a `mailto:` URL would split on.
fn validate_contact(contact: &str) -> Result<(), String> {
    let refuse = || {
        Err(format!(
            "acme_contact {contact:?} must be one email address, such as ops@example.com"
        ))
    };
    let Some((local, domain)) = contact.split_once('@') else {
        return refuse();
    };
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || !domain.contains('.')
        || contact.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, ',' | '?' | '&' | '<' | '>')
        })
    {
        return refuse();
    }
    Ok(())
}

/// Parse every `CERTIFICATE` block in `pem`.
pub fn parse_pem_certificates(pem: &str) -> Result<Vec<Vec<u8>>, String> {
    let blocks = ::pem::parse_many(pem).map_err(|error| format!("invalid PEM: {error}"))?;
    Ok(blocks
        .into_iter()
        .filter(|block| block.tag() == "CERTIFICATE")
        .map(|block| block.into_contents())
        .collect())
}

/// The cluster's account with one ACME CA.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcmeAccount {
    /// The directory the account belongs to. A settings change that names
    /// another directory drops the account, and the leader makes a new one.
    pub directory: String,
    /// The account's URL at the CA. Public: the CA names it in every
    /// order, and it says nothing about the key.
    pub account_url: String,
    /// instant-acme's serialised `AccountCredentials`, sealed with the
    /// cluster's wrapping key under [`ACCOUNT_WRAP_INFO`].
    pub sealed_credentials: WrappedKey,
    /// When the leader created the account, in Unix seconds.
    pub created_at_unix: i64,
    /// The contact the CA has on file for the account. When the cluster's
    /// settings name another, the leader updates the account at the CA.
    pub contact: String,
}

/// The whole CA paused after it said it's rate-limiting the account
/// (`Retry-After` on a 429 or 503). Let's Encrypt's limits are per account
/// and per registered domain, so one host's limit is everyone's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaPause {
    /// No order, account request or ARI check before this, in Unix seconds.
    pub until_unix: i64,
    /// What the CA said. At most [`MAX_ERROR_CHARS`] characters.
    pub reason: String,
}

/// One HTTP-01 challenge every node answers on port 80 until it's removed.
///
/// The key authorisation isn't a secret: the CA fetches it in the clear,
/// and it proves only that whoever serves it holds the account key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcmeChallenge {
    /// The host the challenge is for, lower case and without a port. A
    /// request for the token under any other host gets no answer.
    pub host: String,
    /// The body to answer `GET /.well-known/acme-challenge/<token>` with.
    pub key_authorization: String,
    /// After this, in Unix seconds, nodes stop answering it even if the
    /// leader never removed it.
    pub expires_at_unix: i64,
}

/// A certificate the CA issued for one host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcmeCertificate {
    /// The chain the CA returned, leaf first, as PEM.
    pub chain_pem: String,
    /// The leaf's PKCS#8 private key, sealed with the cluster's wrapping
    /// key under [`CERTIFICATE_KEY_WRAP_INFO`].
    pub sealed_key: WrappedKey,
    /// The leaf's validity, in Unix seconds.
    pub not_before_unix: i64,
    /// The leaf's expiry, in Unix seconds.
    pub not_after_unix: i64,
    /// When the leader stored it, in Unix seconds.
    pub issued_at_unix: i64,
    /// The directory that issued it.
    pub directory: String,
    /// The renewal window the CA suggests through ACME Renewal Information
    /// (RFC 9773), once the leader has asked. `None` until then, or when
    /// the CA offers none.
    pub renewal_window: Option<RenewalWindow>,
    /// When the leader should next ask the CA for the renewal window, in
    /// Unix seconds. `None` when the CA has no ARI endpoint.
    pub ari_next_check_unix: Option<i64>,
}

/// A window the CA suggests renewing in, in Unix seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalWindow {
    /// The window opens.
    pub start_unix: i64,
    /// The window closes.
    pub end_unix: i64,
}

/// How the last order for a host went, while it isn't going well.
///
/// A host with a working certificate and no order failing has no entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcmeHostStatus {
    /// Orders that failed in a row.
    pub failures: u32,
    /// What the CA, or our side, said last time. At most
    /// [`MAX_ERROR_CHARS`] characters.
    pub last_error: String,
    /// When the last order failed, in Unix seconds.
    pub last_failure_unix: i64,
    /// The leader leaves the host alone until then, in Unix seconds.
    pub next_attempt_unix: i64,
}

/// Everything ACME in council state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcmeState {
    /// The cluster's ACME settings; `None` until a node seeds them.
    pub settings: Option<AcmeSettings>,
    /// The cluster's account with the CA in `settings`.
    pub account: Option<AcmeAccount>,
    /// Pending HTTP-01 challenges, keyed by token.
    pub challenges: BTreeMap<String, AcmeChallenge>,
    /// Issued certificates, keyed by host.
    pub certificates: BTreeMap<String, AcmeCertificate>,
    /// Hosts whose last order failed, keyed by host.
    pub failing: BTreeMap<String, AcmeHostStatus>,
    /// Why the leader couldn't create or open the account, while it can't.
    /// Every host waits on it, so `relish wtf` reports it on its own.
    pub account_failing: Option<AcmeHostStatus>,
    /// The CA is rate-limiting the cluster until then.
    pub ca_paused: Option<CaPause>,
    /// Moves on every change, so a node can tell cheaply whether anything
    /// it serves from changed.
    pub generation: u64,
}

/// One change the leader makes to [`AcmeState`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum AcmeChange {
    /// Set the cluster's settings. With `seed`, only when there are none:
    /// that's how a node's `[ingress]` section bootstraps them without
    /// overriding the cluster's.
    Settings { settings: AcmeSettings, seed: bool },
    /// Record the account the leader created.
    Account(AcmeAccount),
    /// Start answering a challenge.
    AddChallenge {
        token: String,
        challenge: AcmeChallenge,
    },
    /// Stop answering a challenge.
    RemoveChallenge { token: String },
    /// Store a certificate for a host, and clear its failure record.
    Certificate {
        host: String,
        certificate: AcmeCertificate,
    },
    /// Record that an order for a host failed.
    Failed {
        host: String,
        status: AcmeHostStatus,
    },
    /// Record what the CA's renewal information says about a host's
    /// certificate, and when to ask again (`None`: never, no ARI).
    RenewalInfo {
        host: String,
        window: Option<RenewalWindow>,
        next_check_unix: Option<i64>,
    },
    /// Record that the account couldn't be created or opened.
    AccountFailed { status: AcmeHostStatus },
    /// Pause every request to the CA until a time, or lift the pause.
    PauseCa { pause: Option<CaPause> },
    /// Forget a host no route asks for any more: its failure record, and
    /// its certificate.
    Forget { host: String },
}

/// Why [`AcmeState::apply`] refused a change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AcmeRefusal {
    #[error("the cluster already has ACME settings")]
    AlreadySeeded,
    #[error("invalid ACME settings: {0}")]
    InvalidSettings(String),
    #[error("the account belongs to {account}, but the cluster's ACME directory is {settings}")]
    WrongDirectory { account: String, settings: String },
    #[error("the cluster has no ACME settings")]
    NotConfigured,
    #[error("invalid challenge token {0:?}")]
    InvalidToken(String),
    #[error("invalid host {0:?}")]
    InvalidHost(String),
    #[error("council state already holds {MAX_CHALLENGES} ACME challenges")]
    TooManyChallenges,
    #[error("council state already tracks {MAX_HOSTS} ACME hosts")]
    TooManyHosts,
    #[error("no ACME certificate is stored for {0:?}")]
    NoCertificate(String),
    #[error("renewal window ends before it starts: {start_unix}..{end_unix}")]
    InvalidWindow { start_unix: i64, end_unix: i64 },
    #[error(
        "the stored certificate for {host:?} from this directory lasts longer than the one offered"
    )]
    OlderCertificate { host: String },
}

impl AcmeState {
    /// Apply one change. A refused change leaves the state as it was.
    pub fn apply(&mut self, change: &AcmeChange) -> Result<(), AcmeRefusal> {
        match change {
            AcmeChange::Settings { settings, seed } => {
                if *seed && self.settings.is_some() {
                    return Err(AcmeRefusal::AlreadySeeded);
                }
                settings.validate().map_err(AcmeRefusal::InvalidSettings)?;
                if self
                    .account
                    .as_ref()
                    .is_some_and(|account| account.directory != settings.directory)
                {
                    self.account = None;
                }
                self.settings = Some(settings.clone());
            }
            AcmeChange::Account(account) => {
                let Some(settings) = &self.settings else {
                    return Err(AcmeRefusal::NotConfigured);
                };
                if account.directory != settings.directory {
                    return Err(AcmeRefusal::WrongDirectory {
                        account: account.directory.clone(),
                        settings: settings.directory.clone(),
                    });
                }
                self.account = Some(account.clone());
                self.account_failing = None;
            }
            AcmeChange::AddChallenge { token, challenge } => {
                if !is_valid_token(token) {
                    return Err(AcmeRefusal::InvalidToken(token.clone()));
                }
                if !is_valid_host(&challenge.host) {
                    return Err(AcmeRefusal::InvalidHost(challenge.host.clone()));
                }
                // Challenges a leader never withdrew (it died mid-order) go
                // as of the new one's creation time, which every replica
                // reads from the entry, so all of them prune the same ones.
                let created_at = challenge
                    .expires_at_unix
                    .saturating_sub(CHALLENGE_LIFETIME_SECS);
                let expired: Vec<String> = self
                    .challenges
                    .iter()
                    .filter(|(_, held)| held.expires_at_unix <= created_at)
                    .map(|(token, _)| token.clone())
                    .collect();
                let room = self.challenges.len() - expired.len();
                if !self.challenges.contains_key(token) && room >= MAX_CHALLENGES {
                    return Err(AcmeRefusal::TooManyChallenges);
                }
                for token in expired {
                    self.challenges.remove(&token);
                }
                self.challenges.insert(token.clone(), challenge.clone());
            }
            AcmeChange::RemoveChallenge { token } => {
                self.challenges.remove(token);
            }
            AcmeChange::Certificate { host, certificate } => {
                self.check_host(host, &self.certificates)?;
                // A late write from a deposed leader never replaces a newer
                // certificate from the same CA.
                if self.certificates.get(host).is_some_and(|held| {
                    held.directory == certificate.directory
                        && held.not_after_unix > certificate.not_after_unix
                }) {
                    return Err(AcmeRefusal::OlderCertificate { host: host.clone() });
                }
                self.certificates.insert(host.clone(), certificate.clone());
                self.failing.remove(host);
            }
            AcmeChange::Failed { host, status } => {
                self.check_host(host, &self.failing)?;
                let mut status = status.clone();
                status.last_error = status.last_error.chars().take(MAX_ERROR_CHARS).collect();
                self.failing.insert(host.clone(), status);
            }
            AcmeChange::RenewalInfo {
                host,
                window,
                next_check_unix,
            } => {
                if let Some(window) = window
                    && window.end_unix < window.start_unix
                {
                    return Err(AcmeRefusal::InvalidWindow {
                        start_unix: window.start_unix,
                        end_unix: window.end_unix,
                    });
                }
                let Some(certificate) = self.certificates.get_mut(host) else {
                    return Err(AcmeRefusal::NoCertificate(host.clone()));
                };
                certificate.renewal_window = *window;
                certificate.ari_next_check_unix = *next_check_unix;
            }
            AcmeChange::AccountFailed { status } => {
                let mut status = status.clone();
                status.last_error = status.last_error.chars().take(MAX_ERROR_CHARS).collect();
                self.account_failing = Some(status);
            }
            AcmeChange::PauseCa { pause } => {
                self.ca_paused = pause.clone().map(|mut pause| {
                    pause.reason = pause.reason.chars().take(MAX_ERROR_CHARS).collect();
                    pause
                });
            }
            AcmeChange::Forget { host } => {
                self.certificates.remove(host);
                self.failing.remove(host);
            }
        }
        self.generation += 1;
        Ok(())
    }

    fn check_host<T>(&self, host: &str, map: &BTreeMap<String, T>) -> Result<(), AcmeRefusal> {
        if !is_valid_host(host) {
            return Err(AcmeRefusal::InvalidHost(host.to_string()));
        }
        if !map.contains_key(host) && map.len() >= MAX_HOSTS {
            return Err(AcmeRefusal::TooManyHosts);
        }
        Ok(())
    }

    /// What a node with no Raft seat gets in the leader's security view
    /// (#2751): everything but the account, which only the leader uses.
    pub fn node_view(&self) -> Self {
        Self {
            account: None,
            ..self.clone()
        }
    }

    /// The tokens of challenges expired at `now_unix`, for the leader's
    /// sweep.
    pub fn expired_challenges(&self, now_unix: i64) -> Vec<String> {
        self.challenges
            .iter()
            .filter(|(_, challenge)| challenge.expires_at_unix <= now_unix)
            .map(|(token, _)| token.clone())
            .collect()
    }

    /// Whether the CA is paused at `now_unix`.
    pub fn ca_paused_at(&self, now_unix: i64) -> bool {
        self.ca_paused
            .as_ref()
            .is_some_and(|pause| now_unix < pause.until_unix)
    }

    /// The key authorisation to answer a plain-HTTP request for `path` on
    /// `host` with, at `now_unix`.
    ///
    /// Only `/.well-known/acme-challenge/<token>` for a token in council
    /// state, asked for under the host it was issued for and before it
    /// expires, gets one. Everything else, including every other path under
    /// `/.well-known/acme-challenge/`, is `None` and goes through normal
    /// routing.
    pub fn challenge_answer(&self, host: &str, path: &str, now_unix: i64) -> Option<&str> {
        let token = path.strip_prefix(CHALLENGE_PATH_PREFIX)?;
        let challenge = self.challenges.get(token)?;
        let host = crate::wrapper::routing::normalise_host(host);
        (challenge.host == host && now_unix < challenge.expires_at_unix)
            .then_some(challenge.key_authorization.as_str())
    }
}

/// The path prefix RFC 8555 §8.3 fixes for HTTP-01.
pub const CHALLENGE_PATH_PREFIX: &str = "/.well-known/acme-challenge/";

/// RFC 8555 tokens are base64url without padding and carry at least 128
/// bits; we take 22 to 128 characters from that alphabet.
fn is_valid_token(token: &str) -> bool {
    (22..=128).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A DNS name in the form the routing table keys hosts: lower case, no port,
/// no trailing dot, letters, digits, hyphens and dots only.
pub fn is_valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.contains('.')
        && host
            .split('.')
            .all(|label| !label.is_empty() && label.len() <= 63)
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "evaGxfADs6pSRb2LAv9IZf17Dt3juxGJ-PCt92wr-oA";

    fn settings() -> AcmeSettings {
        AcmeSettings {
            directory: "https://127.0.0.1:14000/dir".to_string(),
            contact: "ops@example.com".to_string(),
            directory_roots_pem: None,
        }
    }

    fn sealed() -> WrappedKey {
        crate::sesame::crypto::wrap_key(&[7; 32], b"not a real key", ACCOUNT_WRAP_INFO).unwrap()
    }

    fn account(directory: &str) -> AcmeAccount {
        AcmeAccount {
            directory: directory.to_string(),
            account_url: "https://127.0.0.1:14000/my-account/1".to_string(),
            sealed_credentials: sealed(),
            created_at_unix: 1,
            contact: "ops@example.com".to_string(),
        }
    }

    fn challenge(host: &str) -> AcmeChallenge {
        AcmeChallenge {
            host: host.to_string(),
            key_authorization: format!("{TOKEN}.thumbprint"),
            expires_at_unix: 1_000,
        }
    }

    fn configured() -> AcmeState {
        let mut state = AcmeState::default();
        state
            .apply(&AcmeChange::Settings {
                settings: settings(),
                seed: true,
            })
            .unwrap();
        state
    }

    #[test]
    fn a_seed_never_replaces_the_cluster_settings() {
        let mut state = configured();
        let other = AcmeSettings {
            contact: "someone-else@example.com".to_string(),
            ..settings()
        };
        assert_eq!(
            state.apply(&AcmeChange::Settings {
                settings: other.clone(),
                seed: true,
            }),
            Err(AcmeRefusal::AlreadySeeded)
        );
        assert_eq!(state.settings, Some(settings()));
        state
            .apply(&AcmeChange::Settings {
                settings: other.clone(),
                seed: false,
            })
            .unwrap();
        assert_eq!(state.settings, Some(other));
    }

    #[test]
    fn settings_must_name_an_https_directory_and_an_email() {
        for (directory, contact) in [
            ("http://127.0.0.1:14000/dir", "ops@example.com"),
            ("not a url", "ops@example.com"),
            (LETS_ENCRYPT_DIRECTORY, ""),
            (LETS_ENCRYPT_DIRECTORY, "ops"),
            (LETS_ENCRYPT_DIRECTORY, "ops@localhost"),
            (LETS_ENCRYPT_DIRECTORY, "ops@example.com,evil@example.com"),
            (LETS_ENCRYPT_DIRECTORY, "ops @example.com"),
        ] {
            let candidate = AcmeSettings {
                directory: directory.to_string(),
                contact: contact.to_string(),
                directory_roots_pem: None,
            };
            assert!(candidate.validate().is_err(), "{directory} {contact}");
        }
        let with_bad_root = AcmeSettings {
            directory_roots_pem: Some("not pem".to_string()),
            ..settings()
        };
        assert!(with_bad_root.validate().is_err());
        assert!(settings().validate().is_ok());
    }

    #[test]
    fn a_directory_change_drops_the_account() {
        let mut state = configured();
        state
            .apply(&AcmeChange::Account(account(&settings().directory)))
            .unwrap();
        let same_ca = AcmeSettings {
            contact: "new@example.com".to_string(),
            ..settings()
        };
        state
            .apply(&AcmeChange::Settings {
                settings: same_ca,
                seed: false,
            })
            .unwrap();
        assert!(
            state.account.is_some(),
            "a contact change keeps the account"
        );
        let staging = AcmeSettings {
            directory: "https://acme-staging-v02.api.letsencrypt.org/directory".to_string(),
            ..settings()
        };
        state
            .apply(&AcmeChange::Settings {
                settings: staging,
                seed: false,
            })
            .unwrap();
        assert!(state.account.is_none());
    }

    #[test]
    fn an_account_must_belong_to_the_configured_directory() {
        let mut state = AcmeState::default();
        assert_eq!(
            state.apply(&AcmeChange::Account(account(&settings().directory))),
            Err(AcmeRefusal::NotConfigured)
        );
        let mut state = configured();
        assert!(matches!(
            state.apply(&AcmeChange::Account(account(LETS_ENCRYPT_DIRECTORY))),
            Err(AcmeRefusal::WrongDirectory { .. })
        ));
        assert!(state.account.is_none());
    }

    #[test]
    fn the_challenge_route_answers_only_a_known_token_for_its_host() {
        let mut state = configured();
        state
            .apply(&AcmeChange::AddChallenge {
                token: TOKEN.to_string(),
                challenge: challenge("shop.example.com"),
            })
            .unwrap();
        let path = format!("{CHALLENGE_PATH_PREFIX}{TOKEN}");
        let expected = format!("{TOKEN}.thumbprint");

        assert_eq!(
            state.challenge_answer("shop.example.com", &path, 999),
            Some(expected.as_str())
        );
        // The Host header may carry a port and any case.
        assert_eq!(
            state.challenge_answer("Shop.Example.COM:80", &path, 999),
            Some(expected.as_str())
        );
        // Another host, an unknown token, another path, or too late: none.
        assert_eq!(
            state.challenge_answer("other.example.com", &path, 999),
            None
        );
        assert_eq!(
            state.challenge_answer(
                "shop.example.com",
                &format!("{CHALLENGE_PATH_PREFIX}unknown-token-unknown-token"),
                999
            ),
            None
        );
        assert_eq!(
            state.challenge_answer("shop.example.com", &format!("/x{path}"), 999),
            None
        );
        assert_eq!(
            state.challenge_answer("shop.example.com", CHALLENGE_PATH_PREFIX, 999),
            None
        );
        assert_eq!(
            state.challenge_answer("shop.example.com", &path, 1_000),
            None
        );

        state
            .apply(&AcmeChange::RemoveChallenge {
                token: TOKEN.to_string(),
            })
            .unwrap();
        assert_eq!(state.challenge_answer("shop.example.com", &path, 999), None);
    }

    #[test]
    fn malformed_tokens_and_hosts_are_refused() {
        let mut state = configured();
        for token in [
            "short",
            "has/slash/has/slash/has/slash",
            &"a".repeat(129),
            "has space has space has",
        ] {
            assert!(matches!(
                state.apply(&AcmeChange::AddChallenge {
                    token: token.to_string(),
                    challenge: challenge("shop.example.com"),
                }),
                Err(AcmeRefusal::InvalidToken(_))
            ));
        }
        for host in [
            "",
            "Shop.example.com",
            "shop.example.com:80",
            "localhost",
            "a..b",
        ] {
            assert!(matches!(
                state.apply(&AcmeChange::AddChallenge {
                    token: TOKEN.to_string(),
                    challenge: challenge(host),
                }),
                Err(AcmeRefusal::InvalidHost(_))
            ));
        }
        assert!(state.challenges.is_empty());
    }

    #[test]
    fn challenges_are_bounded() {
        let mut state = configured();
        for index in 0..MAX_CHALLENGES {
            state
                .apply(&AcmeChange::AddChallenge {
                    token: format!("{TOKEN}{index:03}"),
                    challenge: challenge("shop.example.com"),
                })
                .unwrap();
        }
        assert_eq!(
            state.apply(&AcmeChange::AddChallenge {
                token: format!("{TOKEN}x"),
                challenge: challenge("shop.example.com"),
            }),
            Err(AcmeRefusal::TooManyChallenges)
        );
        // Replacing one that's there still works.
        state
            .apply(&AcmeChange::AddChallenge {
                token: format!("{TOKEN}000"),
                challenge: challenge("shop.example.com"),
            })
            .unwrap();
    }

    #[test]
    fn a_certificate_clears_the_hosts_failure_record() {
        let mut state = configured();
        state
            .apply(&AcmeChange::Failed {
                host: "shop.example.com".to_string(),
                status: AcmeHostStatus {
                    failures: 2,
                    last_error: "x".repeat(MAX_ERROR_CHARS + 100),
                    last_failure_unix: 10,
                    next_attempt_unix: 20,
                },
            })
            .unwrap();
        assert_eq!(
            state.failing["shop.example.com"].last_error.chars().count(),
            MAX_ERROR_CHARS
        );
        state
            .apply(&AcmeChange::Certificate {
                host: "shop.example.com".to_string(),
                certificate: AcmeCertificate {
                    chain_pem: String::new(),
                    sealed_key: sealed(),
                    not_before_unix: 0,
                    not_after_unix: 100,
                    issued_at_unix: 0,
                    directory: settings().directory,
                    renewal_window: None,
                    ari_next_check_unix: Some(0),
                },
            })
            .unwrap();
        assert!(state.failing.is_empty());
        assert!(state.certificates.contains_key("shop.example.com"));
    }

    #[test]
    fn renewal_info_needs_a_stored_certificate_and_a_sane_window() {
        let mut state = configured();
        let info = |start_unix, end_unix| AcmeChange::RenewalInfo {
            host: "shop.example.com".to_string(),
            window: Some(RenewalWindow {
                start_unix,
                end_unix,
            }),
            next_check_unix: Some(50),
        };
        assert_eq!(
            state.apply(&info(10, 20)),
            Err(AcmeRefusal::NoCertificate("shop.example.com".to_string()))
        );
        state
            .apply(&AcmeChange::Certificate {
                host: "shop.example.com".to_string(),
                certificate: AcmeCertificate {
                    chain_pem: String::new(),
                    sealed_key: sealed(),
                    not_before_unix: 0,
                    not_after_unix: 100,
                    issued_at_unix: 0,
                    directory: settings().directory,
                    renewal_window: None,
                    ari_next_check_unix: Some(0),
                },
            })
            .unwrap();
        assert!(matches!(
            state.apply(&info(20, 10)),
            Err(AcmeRefusal::InvalidWindow { .. })
        ));
        state.apply(&info(10, 20)).unwrap();
        let stored = &state.certificates["shop.example.com"];
        assert_eq!(
            stored.renewal_window,
            Some(RenewalWindow {
                start_unix: 10,
                end_unix: 20
            })
        );
        assert_eq!(stored.ari_next_check_unix, Some(50));
    }

    /// Review M2: a leader that died mid-order never withdrew its
    /// challenge. Adding the next one prunes every challenge expired as of
    /// the new one's creation, the same on every replica, so leaked tokens
    /// can't fill council state and refuse every later order.
    #[test]
    fn adding_a_challenge_prunes_the_expired_ones() {
        let mut state = configured();
        for index in 0..MAX_CHALLENGES {
            state
                .apply(&AcmeChange::AddChallenge {
                    token: format!("{TOKEN}{index:03}"),
                    challenge: AcmeChallenge {
                        expires_at_unix: 1_000,
                        ..challenge("shop.example.com")
                    },
                })
                .unwrap();
        }
        assert_eq!(state.expired_challenges(999).len(), 0);
        assert_eq!(state.expired_challenges(1_000).len(), MAX_CHALLENGES);
        // Created at 1_000, so every earlier one has expired.
        state
            .apply(&AcmeChange::AddChallenge {
                token: TOKEN.to_string(),
                challenge: AcmeChallenge {
                    expires_at_unix: 1_000 + CHALLENGE_LIFETIME_SECS,
                    ..challenge("shop.example.com")
                },
            })
            .unwrap();
        assert_eq!(state.challenges.len(), 1);
        assert!(state.challenges.contains_key(TOKEN));
    }

    #[test]
    fn an_older_certificate_never_replaces_a_newer_one_from_the_same_ca() {
        let mut state = configured();
        let certificate = |not_after_unix, directory: &str| AcmeCertificate {
            chain_pem: String::new(),
            sealed_key: sealed(),
            not_before_unix: 0,
            not_after_unix,
            issued_at_unix: 0,
            directory: directory.to_string(),
            renewal_window: None,
            ari_next_check_unix: None,
        };
        let store = |state: &mut AcmeState, certificate| {
            state.apply(&AcmeChange::Certificate {
                host: "shop.example.com".to_string(),
                certificate,
            })
        };
        store(&mut state, certificate(200, "https://a/dir")).unwrap();
        assert_eq!(
            store(&mut state, certificate(100, "https://a/dir")),
            Err(AcmeRefusal::OlderCertificate {
                host: "shop.example.com".to_string()
            })
        );
        // Another CA's, after a directory change, always replaces it.
        store(&mut state, certificate(100, "https://b/dir")).unwrap();
        store(&mut state, certificate(300, "https://b/dir")).unwrap();
    }

    #[test]
    fn account_failures_pauses_and_forgotten_hosts_are_recorded() {
        let mut state = configured();
        let failing = AcmeHostStatus {
            failures: 1,
            last_error: "x".repeat(MAX_ERROR_CHARS + 1),
            last_failure_unix: 5,
            next_attempt_unix: 35,
        };
        state
            .apply(&AcmeChange::AccountFailed {
                status: failing.clone(),
            })
            .unwrap();
        assert_eq!(
            state.account_failing.as_ref().unwrap().last_error.len(),
            MAX_ERROR_CHARS
        );
        state
            .apply(&AcmeChange::Account(account(&settings().directory)))
            .unwrap();
        assert!(state.account_failing.is_none(), "an account clears it");

        state
            .apply(&AcmeChange::PauseCa {
                pause: Some(CaPause {
                    until_unix: 100,
                    reason: "rateLimited".to_string(),
                }),
            })
            .unwrap();
        assert!(state.ca_paused_at(99));
        assert!(!state.ca_paused_at(100));
        state.apply(&AcmeChange::PauseCa { pause: None }).unwrap();
        assert!(!state.ca_paused_at(0));

        state
            .apply(&AcmeChange::Failed {
                host: "gone.example.com".to_string(),
                status: failing,
            })
            .unwrap();
        state
            .apply(&AcmeChange::Forget {
                host: "gone.example.com".to_string(),
            })
            .unwrap();
        assert!(state.failing.is_empty());
    }

    #[test]
    fn a_directory_with_credentials_in_it_is_refused() {
        let candidate = AcmeSettings {
            directory: "https://user:secret@acme.example/dir".to_string(),
            ..settings()
        };
        let error = candidate.validate().unwrap_err();
        assert!(!error.contains("secret"), "{error}");
    }

    #[test]
    fn every_change_moves_the_generation_and_a_refusal_does_not() {
        let mut state = configured();
        let before = state.generation;
        state
            .apply(&AcmeChange::RemoveChallenge {
                token: TOKEN.to_string(),
            })
            .unwrap();
        assert_eq!(state.generation, before + 1);
        let _ = state.apply(&AcmeChange::Account(account(LETS_ENCRYPT_DIRECTORY)));
        assert_eq!(state.generation, before + 1);
    }

    #[test]
    fn sealed_material_never_serialises_in_clear() {
        let mut state = configured();
        let secret = b"-----BEGIN PRIVATE KEY----- very secret";
        let sealed = crate::sesame::crypto::wrap_key(&[9; 32], secret, ACCOUNT_WRAP_INFO).unwrap();
        state
            .apply(&AcmeChange::Account(AcmeAccount {
                sealed_credentials: sealed,
                ..account(&settings().directory)
            }))
            .unwrap();
        let json = serde_json::to_string(&state).unwrap();
        assert!(!json.contains("very secret"), "{json}");
    }
}
