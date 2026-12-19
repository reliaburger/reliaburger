//! When the leader orders a certificate for a host (#1667).
//!
//! A host needs an order when it has no certificate, when its certificate
//! came from another directory, or when renewal is due; and only once its
//! last failure's backoff has passed. Renewal is due in the middle of the
//! window the CA suggests through ACME Renewal Information (ARI, RFC 9773),
//! and, before the CA has said or when it has no ARI, two-thirds of the way
//! through the certificate's life, Let's Encrypt's advice for clients
//! without ARI. RFC 9773 suggests a random point in the window so that a
//! CA's many clients don't all renew at once; a cluster is one client with
//! one order at a time, so the midpoint is as good and keeps the schedule
//! testable. Nothing here assumes 90 days: Let's
//! Encrypt's default goes to 64 days in February 2027 and 45 in February
//! 2028.

use std::time::Duration;

use super::state::{AcmeCertificate, AcmeHostStatus};

/// The shortest wait after a failed order; it doubles per failure up to
/// [`MAX_ORDER_BACKOFF`].
pub const MIN_ORDER_BACKOFF: Duration = Duration::from_secs(60);

/// The longest wait between orders for a failing host. Let's Encrypt allows
/// five failed validations per name per hour.
pub const MAX_ORDER_BACKOFF: Duration = Duration::from_secs(6 * 60 * 60);

/// When a certificate is due for renewal, in Unix seconds: the middle of
/// the CA's suggested window, or else two-thirds of the way from
/// `not_before` to `not_after`.
pub fn renewal_due_at(certificate: &AcmeCertificate) -> i64 {
    if let Some(window) = certificate.renewal_window {
        return window.start_unix + (window.end_unix - window.start_unix) / 2;
    }
    let lifetime = certificate
        .not_after_unix
        .saturating_sub(certificate.not_before_unix)
        .max(0);
    certificate
        .not_before_unix
        .saturating_add(lifetime.saturating_mul(2) / 3)
}

/// Whether the leader should order for a host now.
pub fn needs_order(
    certificate: Option<&AcmeCertificate>,
    failing: Option<&AcmeHostStatus>,
    directory: &str,
    now_unix: i64,
) -> bool {
    if failing.is_some_and(|status| now_unix < status.next_attempt_unix) {
        return false;
    }
    match certificate {
        None => true,
        Some(certificate) => {
            certificate.directory != directory || now_unix >= renewal_due_at(certificate)
        }
    }
}

/// `min` doubled per failure after the first, capped at `max`.
pub fn backoff(failures: u32, min: Duration, max: Duration) -> Duration {
    let doublings = failures.saturating_sub(1).min(20);
    min.saturating_mul(1 << doublings).min(max)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 24 * 60 * 60;
    const DIRECTORY: &str = "https://acme.example/dir";

    fn certificate(not_before: i64, days: i64) -> AcmeCertificate {
        AcmeCertificate {
            chain_pem: String::new(),
            sealed_key: crate::sesame::crypto::wrap_key(&[1; 32], b"k", "x").unwrap(),
            not_before_unix: not_before,
            not_after_unix: not_before + days * DAY,
            issued_at_unix: not_before,
            directory: DIRECTORY.to_string(),
            renewal_window: None,
            ari_next_check_unix: Some(0),
        }
    }

    #[test]
    fn renewal_is_due_two_thirds_through_any_lifetime() {
        // 90 days today, 64 from February 2027, 45 from February 2028.
        assert_eq!(renewal_due_at(&certificate(0, 90)), 60 * DAY);
        assert_eq!(renewal_due_at(&certificate(0, 64)), 64 * DAY * 2 / 3);
        assert_eq!(renewal_due_at(&certificate(0, 45)), 30 * DAY);
        assert_eq!(renewal_due_at(&certificate(1_000, 0)), 1_000);
    }

    #[test]
    fn the_cas_renewal_window_wins_over_two_thirds() {
        let mut held = certificate(0, 90);
        held.renewal_window = Some(super::super::state::RenewalWindow {
            start_unix: 10 * DAY,
            end_unix: 12 * DAY,
        });
        // A CA that wants it renewed early (a revocation, say) is obeyed.
        assert_eq!(renewal_due_at(&held), 11 * DAY);
        assert!(needs_order(Some(&held), None, DIRECTORY, 11 * DAY));
        assert!(!needs_order(Some(&held), None, DIRECTORY, 11 * DAY - 1));
    }

    #[test]
    fn a_host_is_ordered_for_when_it_has_nothing_or_renewal_is_due() {
        let held = certificate(0, 45);
        assert!(needs_order(None, None, DIRECTORY, 0));
        assert!(!needs_order(Some(&held), None, DIRECTORY, 30 * DAY - 1));
        assert!(needs_order(Some(&held), None, DIRECTORY, 30 * DAY));
        // A certificate from the old CA is replaced after a directory change.
        assert!(needs_order(Some(&held), None, "https://other/dir", 1));
    }

    #[test]
    fn a_failing_host_waits_for_its_backoff() {
        let failing = AcmeHostStatus {
            failures: 2,
            last_error: "dns".to_string(),
            last_failure_unix: 100,
            next_attempt_unix: 220,
        };
        assert!(!needs_order(None, Some(&failing), DIRECTORY, 219));
        assert!(needs_order(None, Some(&failing), DIRECTORY, 220));
        // Backoff never delays a renewal past what the record says.
        let held = certificate(0, 45);
        assert!(!needs_order(Some(&held), Some(&failing), DIRECTORY, 219));
    }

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
}
