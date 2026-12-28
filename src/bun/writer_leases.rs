//! Bun's half of the writer lease (#2114): renew the leases on the
//! standby-protected replicas the council places here, and hand each new
//! expiry to the workload owner that enforces it.
//!
//! The renewal runs on its own task, not in the placement reconciler, whose
//! deploys can take minutes: a lease that waits behind a deploy runs out.
//! It stamps the boot clock *before* it sends, so the lease runs from the
//! send, as [`crate::moves::writer_lease::WriterLease::grant`] requires: a
//! late answer only makes the lease shorter, never longer.

use std::future::Future;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::bun::agent::AgentCommand;
use crate::moves::writer_lease::{
    LeaseBook, LeasePush, RENEW_EVERY, RETRY_EVERY, WriterRenewAnswer, WriterRenewRequest, book,
};
use crate::onion::lease::boot_clock_ns;

/// Where renewals go: the leader, over HTTP, in production.
pub trait RenewalLink: Send + Sync {
    /// Send one renewal; `None` when no leader answered.
    fn renew(
        &self,
        request: WriterRenewRequest,
    ) -> impl Future<Output = Option<WriterRenewAnswer>> + Send;
}

impl RenewalLink for crate::bun::addresses::HttpLeaderLink {
    async fn renew(&self, request: WriterRenewRequest) -> Option<WriterRenewAnswer> {
        self.post(RENEW_PATH, &request).await
    }
}

/// The leader's renewal endpoint.
pub const RENEW_PATH: &str = "/v1/moves/writer-leases/renew";

/// One renewal: ask for every protected replica in `book`, apply the
/// answer, and return what the owners must be told. Nothing to renew sends
/// nothing.
pub async fn renew_once<L: RenewalLink>(
    link: &L,
    book: &LeaseBook,
    node_name: &str,
) -> Vec<LeasePush> {
    let replicas = book.renewals();
    if replicas.is_empty() {
        return Vec::new();
    }
    // Before the send: the lease runs from here.
    let sent_ns = boot_clock_ns();
    let request = WriterRenewRequest {
        node_id: node_name.to_string(),
        replicas,
        recovery_epoch: book.recovery_epoch(),
    };
    match link.renew(request).await {
        Some(answer) => book.apply(&answer, sent_ns),
        None => Vec::new(),
    }
}

/// How long to wait before the next renewal: leases held renew every
/// [`RENEW_EVERY`]; a lease missing, or nothing placed yet, looks again
/// every [`RETRY_EVERY`], so a replica placed here gets its first lease
/// within a second, not ten. Looking at an empty book costs one lock.
pub fn next_renewal(book: &LeaseBook) -> Duration {
    if !book.renewals().is_empty() && book.all_leased(boot_clock_ns()) {
        RENEW_EVERY
    } else {
        RETRY_EVERY
    }
}

/// Renew this node's writer leases until shutdown, and send each change to
/// the agent, which hands it to the workload owners.
pub async fn run_writer_lease_renewals<L: RenewalLink>(
    link: L,
    node_name: String,
    cmd_tx: mpsc::Sender<AgentCommand>,
    shutdown: CancellationToken,
) {
    loop {
        let pushes = renew_once(&link, book(), &node_name).await;
        if !pushes.is_empty()
            && cmd_tx
                .send(AgentCommand::PushWriterLeases { pushes })
                .await
                .is_err()
        {
            return;
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(next_renewal(book())) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;
    use crate::meat::types::AppId;
    use crate::moves::Replica;
    use crate::moves::node::ReplicaGrant;
    use crate::moves::writer_lease::{LEASE, WriterRefusal, WriterRefused};

    fn replica() -> Replica {
        Replica {
            app: AppId::new("db", "default"),
            ordinal: 0,
        }
    }

    /// A leader that grants everything, and remembers what it was asked.
    #[derive(Default)]
    struct Granting {
        asked: Mutex<Vec<WriterRenewRequest>>,
        refuse: bool,
        silent: bool,
        /// The council's recovery epoch, named in every answer.
        recovery_epoch: u64,
    }

    impl RenewalLink for Granting {
        async fn renew(&self, request: WriterRenewRequest) -> Option<WriterRenewAnswer> {
            self.asked.lock().unwrap().push(request.clone());
            if self.silent {
                return None;
            }
            Some(if self.refuse {
                WriterRenewAnswer {
                    granted: Vec::new(),
                    refused: request
                        .replicas
                        .into_iter()
                        .map(|grant| WriterRefused {
                            replica: grant.replica,
                            refusal: WriterRefusal::FailingOver,
                        })
                        .collect(),
                    recovery_epoch: self.recovery_epoch,
                }
            } else {
                WriterRenewAnswer {
                    granted: request.replicas,
                    refused: Vec::new(),
                    recovery_epoch: self.recovery_epoch,
                }
            })
        }
    }

    #[tokio::test]
    async fn nothing_protected_sends_nothing() {
        let link = Granting::default();
        let book = LeaseBook::default();
        assert!(renew_once(&link, &book, "n1").await.is_empty());
        assert!(link.asked.lock().unwrap().is_empty());
        // It looks again soon, for the first protected placement.
        assert_eq!(next_renewal(&book), RETRY_EVERY);
    }

    #[tokio::test]
    async fn a_grant_runs_from_before_the_send() {
        let link = Granting::default();
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(), 3)]), 0);
        let before = boot_clock_ns();
        let pushes = renew_once(&link, &book, "n1").await;
        let after = boot_clock_ns();
        assert_eq!(
            link.asked.lock().unwrap()[0].replicas,
            vec![ReplicaGrant {
                replica: replica(),
                epoch: 3
            }]
        );
        let [LeasePush::Extend { lease: granted, .. }] = pushes.as_slice() else {
            panic!("expected one extension, got {pushes:?}");
        };
        let lease = u64::try_from(LEASE.as_nanos()).unwrap();
        assert_eq!(granted.epoch, 3);
        assert!(granted.expires_ns >= before + lease && granted.expires_ns <= after + lease);
        assert_eq!(next_renewal(&book), RENEW_EVERY);
    }

    #[tokio::test]
    async fn no_answer_changes_nothing_and_asks_again_soon() {
        let link = Granting {
            silent: true,
            ..Granting::default()
        };
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(), 0)]), 0);
        assert!(renew_once(&link, &book, "n1").await.is_empty());
        assert_eq!(next_renewal(&book), RETRY_EVERY);
    }

    #[tokio::test]
    async fn a_failover_refusal_revokes_the_running_replica() {
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(), 0)]), 0);
        renew_once(&Granting::default(), &book, "n1").await;
        let refusing = Granting {
            refuse: true,
            ..Granting::default()
        };
        let pushes = renew_once(&refusing, &book, "n1").await;
        assert_eq!(pushes, vec![LeasePush::Revoke { replica: replica() }]);
        assert!(book.start_lease(&replica(), boot_clock_ns()).is_err());
    }

    /// #3294: every renewal names the newest council recovery epoch the
    /// book has had an answer from, so a leader of an older council can
    /// tell it was replaced; and an older council's grant extends nothing.
    #[tokio::test]
    async fn a_renewal_names_the_newest_council_and_ignores_an_older_one() {
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(), 0)]), 0);
        let new_council = Granting {
            recovery_epoch: 2,
            ..Granting::default()
        };
        assert_eq!(renew_once(&new_council, &book, "n1").await.len(), 1);
        assert_eq!(new_council.asked.lock().unwrap()[0].recovery_epoch, 0);
        let old_council = Granting {
            recovery_epoch: 1,
            ..Granting::default()
        };
        assert!(renew_once(&old_council, &book, "n1").await.is_empty());
        assert_eq!(old_council.asked.lock().unwrap()[0].recovery_epoch, 2);
    }
}
