//! What `GET /v1/acme` answers, `relish acme` prints and `relish wtf`
//! checks (#1667). Read from council state, so any node gives the same
//! answer to the same caller. No key material, sealed or not, is in it.

use serde::{Deserialize, Serialize};

use super::schedule::renewal_due_at;
use super::state::{AcmeHostStatus, AcmeSettings, AcmeState, CaPause, RenewalWindow};

/// The cluster's ACME state, for people and agents.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmeStatus {
    /// The cluster's settings, or `None` before any node seeded them, and
    /// for a caller scoped to some apps or namespaces.
    pub settings: Option<AcmeSettingsView>,
    /// The account's URL at the CA, once the leader has made it.
    pub account_url: Option<String>,
    /// Why the leader can't create or open the account, while it can't.
    #[serde(default)]
    pub account_failing: Option<AcmeHostStatus>,
    /// The CA is rate-limiting the cluster until then.
    #[serde(default)]
    pub ca_paused: Option<CaPause>,
    /// Every host with a `tls = "acme"` route, a certificate or a failure.
    pub hosts: Vec<AcmeHostReport>,
}

/// The settings, with the roots reduced to whether there are any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmeSettingsView {
    /// The ACME directory URL.
    pub directory: String,
    /// The account's contact email.
    pub contact: String,
    /// Whether extra roots are trusted for the directory (`acme_ca_root`).
    pub extra_roots: bool,
}

/// One host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmeHostReport {
    /// The DNS name.
    pub host: String,
    /// Whether an app still has a `tls = "acme"` route for it.
    pub routed: bool,
    /// The certificate council state holds for it.
    pub certificate: Option<AcmeCertificateReport>,
    /// The last order's failure, while orders keep failing.
    pub failing: Option<AcmeHostStatus>,
}

/// A stored certificate's dates, in Unix seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcmeCertificateReport {
    pub not_before_unix: i64,
    pub not_after_unix: i64,
    /// When the leader orders its replacement.
    pub renewal_due_unix: i64,
    /// The CA's suggested renewal window, when it offers ARI.
    pub renewal_window: Option<RenewalWindow>,
    /// The directory that issued it.
    pub directory: String,
}

impl AcmeStatus {
    /// The report for `state`, given the hosts that have `acme` routes.
    pub fn from_state(state: &AcmeState, routed: &std::collections::BTreeSet<String>) -> Self {
        let hosts: std::collections::BTreeSet<&String> = routed
            .iter()
            .chain(state.certificates.keys())
            .chain(state.failing.keys())
            .collect();
        Self {
            settings: state.settings.as_ref().map(AcmeSettingsView::from),
            account_url: state
                .account
                .as_ref()
                .map(|account| account.account_url.clone()),
            account_failing: state.account_failing.clone(),
            ca_paused: state.ca_paused.clone(),
            hosts: hosts
                .into_iter()
                .map(|host| AcmeHostReport {
                    host: host.clone(),
                    routed: routed.contains(host),
                    certificate: state.certificates.get(host).map(|certificate| {
                        AcmeCertificateReport {
                            not_before_unix: certificate.not_before_unix,
                            not_after_unix: certificate.not_after_unix,
                            renewal_due_unix: renewal_due_at(certificate),
                            renewal_window: certificate.renewal_window,
                            directory: certificate.directory.clone(),
                        }
                    }),
                    failing: state.failing.get(host).cloned(),
                })
                .collect(),
        }
    }
}

impl AcmeStatus {
    /// What a caller scoped to some apps reads: the hosts in `own`, the
    /// ones its apps have `tls = "acme"` routes for, each with its
    /// certificate dates and its own last failure.
    ///
    /// The account is the cluster's, so the settings (the contact email is
    /// in them), the account URL and the account's failure are left out.
    /// So is the CA's pause: its reason is the CA's own words, which can
    /// name another tenant's host. A host no app routes any more belongs
    /// to no tenant, and only an unscoped caller sees it.
    pub fn for_hosts(mut self, own: &std::collections::BTreeSet<String>) -> Self {
        self.settings = None;
        self.account_url = None;
        self.account_failing = None;
        self.ca_paused = None;
        self.hosts.retain(|host| own.contains(&host.host));
        self
    }
}

impl From<&AcmeSettings> for AcmeSettingsView {
    fn from(settings: &AcmeSettings) -> Self {
        Self {
            directory: settings.directory.clone(),
            contact: settings.contact.clone(),
            extra_roots: settings.directory_roots_pem.is_some(),
        }
    }
}

/// `POST /v1/acme/settings`: replace the cluster's ACME settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcmeSettingsRequest {
    /// The new settings; the roots travel as PEM text.
    pub settings: AcmeSettings,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wrapper::acme::state::AcmeChange;

    #[test]
    fn the_status_names_every_routed_stored_or_failing_host_and_no_keys() {
        let mut state = AcmeState::default();
        state
            .apply(&AcmeChange::Settings {
                settings: AcmeSettings {
                    directory: "https://127.0.0.1:1/dir".to_string(),
                    contact: "ops@example.com".to_string(),
                    directory_roots_pem: Some(
                        rcgen::generate_simple_self_signed(vec!["ca.test".to_string()])
                            .unwrap()
                            .cert
                            .pem(),
                    ),
                },
                seed: true,
            })
            .unwrap();
        state
            .apply(&AcmeChange::Certificate {
                host: "old.example.com".to_string(),
                certificate: crate::wrapper::acme::serving::stored_for_tests(
                    "old.example.com",
                    0,
                    90,
                    &[1; 32],
                ),
            })
            .unwrap();
        state
            .apply(&AcmeChange::Failed {
                host: "new.example.com".to_string(),
                status: AcmeHostStatus {
                    failures: 1,
                    last_error: "connection refused".to_string(),
                    last_failure_unix: 5,
                    next_attempt_unix: 65,
                },
            })
            .unwrap();
        let routed = std::collections::BTreeSet::from([
            "new.example.com".to_string(),
            "quiet.example.com".to_string(),
        ]);
        let status = AcmeStatus::from_state(&state, &routed);
        let hosts: Vec<_> = status.hosts.iter().map(|host| host.host.as_str()).collect();
        assert_eq!(
            hosts,
            ["new.example.com", "old.example.com", "quiet.example.com"]
        );
        assert!(!status.hosts[1].routed);
        assert_eq!(
            status.hosts[1]
                .certificate
                .as_ref()
                .unwrap()
                .renewal_due_unix,
            60
        );
        assert!(status.settings.as_ref().unwrap().extra_roots);
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains("ciphertext"), "{json}");
        assert!(!json.contains("BEGIN"), "{json}");
    }
}
