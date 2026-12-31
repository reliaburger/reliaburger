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
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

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

/// Where a Bun keeps the newest council recovery epoch it has had an
/// answer from, for this kernel boot (#3313).
///
/// [`LeaseBook`] lives in memory, so a restarted Bun would otherwise forget
/// it, and on a node that reaches both an old council an operator replaced
/// with `relish council recover --force` and the recovered one, take a
/// grant from the old council before the new one answers. The record names
/// the boot it was written in, as a process owner's record does: a reboot
/// starts clean, like the leases themselves.
#[derive(Debug, Clone)]
pub struct RecoveryEpochRecord {
    path: PathBuf,
    boot_id: String,
}

/// The record's contents on disk.
#[derive(Debug, Serialize, Deserialize)]
struct StoredRecoveryEpoch {
    boot_id: String,
    recovery_epoch: u64,
}

impl RecoveryEpochRecord {
    /// A record at `path` for the boot `boot_id`.
    pub fn new(path: PathBuf, boot_id: String) -> Self {
        Self { path, boot_id }
    }

    /// The record under `data_dir` (`[storage] data`), for the running
    /// boot. Fails if the kernel's boot identity can't be read: then no
    /// record could tell this boot from the next.
    pub fn for_this_boot(data_dir: &Path) -> io::Result<Self> {
        let boot_id = crate::grill::process_owner::current_boot_id()?
            .ok_or_else(|| io::Error::other("this platform publishes no boot identity"))?;
        Ok(Self::new(
            data_dir.join("writer-lease").join("recovery-epoch.json"),
            boot_id,
        ))
    }

    /// The newest recovery epoch a Bun stored on this boot; 0 if none did,
    /// or the record is from another boot. A record that can't be read is
    /// an error, not a 0: an older council's grant must not slip through.
    pub fn load(&self) -> io::Result<u64> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        let stored: StoredRecoveryEpoch = serde_json::from_slice(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(if stored.boot_id == self.boot_id {
            stored.recovery_epoch
        } else {
            0
        })
    }

    /// Store `recovery_epoch` durably, for this boot: the file and its
    /// directory are synced before this returns.
    pub fn store(&self, recovery_epoch: u64) -> io::Result<()> {
        let bytes = serde_json::to_vec(&StoredRecoveryEpoch {
            boot_id: self.boot_id.clone(),
            recovery_epoch,
        })
        .map_err(io::Error::other)?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        crate::sesame::identity::atomic_write(&self.path, &bytes)
    }
}

/// Load the newest recovery epoch a Bun stored on this boot into `book`,
/// before it asks for any lease.
pub async fn load_recovery_epoch(book: &LeaseBook, record: &RecoveryEpochRecord) -> io::Result<()> {
    let record = record.clone();
    let loaded = tokio::task::spawn_blocking(move || record.load())
        .await
        .map_err(io::Error::other)??;
    book.note_recovery_epoch(loaded);
    Ok(())
}

/// One renewal: ask for every protected replica in `book`, apply the
/// answer, and return what the owners must be told, and each lease that
/// has run out unrenewed since the last one (#3352), answer or no answer.
/// Nothing to renew sends nothing.
///
/// An answer from a council newer than any the book has seen is acted on
/// only once `record` holds its recovery epoch (#3313), so a Bun restarted
/// after it still refuses the older council. If the store fails, the answer
/// is dropped, as if it never came. With no record, the book alone
/// remembers.
pub async fn renew_once<L: RenewalLink>(
    link: &L,
    book: &LeaseBook,
    record: Option<&RecoveryEpochRecord>,
    node_name: &str,
) -> Vec<LeasePush> {
    let mut pushes = ask_leader(link, book, record, node_name).await;
    pushes.extend(book.take_lapsed(boot_clock_ns()));
    pushes
}

/// [`renew_once`]'s request and the answer's changes.
async fn ask_leader<L: RenewalLink>(
    link: &L,
    book: &LeaseBook,
    record: Option<&RecoveryEpochRecord>,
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
    let Some(answer) = link.renew(request).await else {
        return Vec::new();
    };
    // Only this loop applies answers, so the epoch can't rise between this
    // check and the apply.
    if let Some(record) = record
        && answer.recovery_epoch > book.recovery_epoch()
    {
        let (record, epoch) = (record.clone(), answer.recovery_epoch);
        let stored = tokio::task::spawn_blocking(move || record.store(epoch)).await;
        if let Err(error) = stored.map_err(io::Error::other).and_then(|stored| stored) {
            crate::diag!(
                "writer lease: can't record council recovery epoch {epoch} ({error}); ignoring \
                 its answer until it can"
            );
            return Vec::new();
        }
    }
    book.apply(&answer, sent_ns)
}

/// How long to wait before the next renewal: leases held renew every
/// [`RENEW_EVERY`]; a lease missing, or nothing placed yet, looks again
/// every [`RETRY_EVERY`], so a replica placed here gets its first lease
/// within a second, not ten. Looking at an empty book costs one lock.
/// It never waits past the moment an owner stops a replica whose lease
/// runs out, so that renewal reports the lapse on time (#3352).
pub fn next_renewal(book: &LeaseBook) -> Duration {
    let now = boot_clock_ns();
    let wait = if !book.renewals().is_empty() && book.all_leased(now) {
        RENEW_EVERY
    } else {
        RETRY_EVERY
    };
    match book.next_stop_ns() {
        Some(stop) => wait.min(Duration::from_nanos(stop.saturating_sub(now))),
        None => wait,
    }
}

/// Renew this node's writer leases until shutdown, and send each change to
/// the agent, which hands it to the workload owners.
///
/// First it loads the newest council recovery epoch an earlier Bun stored
/// on this boot (#3313). Until that succeeds it asks for no lease, so no
/// protected app starts: a record it can't read might name a newer council
/// than the one that answers first.
pub async fn run_writer_lease_renewals<L: RenewalLink>(
    link: L,
    record: RecoveryEpochRecord,
    node_name: String,
    cmd_tx: mpsc::Sender<AgentCommand>,
    shutdown: CancellationToken,
) {
    while let Err(error) = load_recovery_epoch(book(), &record).await {
        crate::diag!(
            "writer lease: can't read {} ({error}); asking for no writer lease until it can be \
             read, or is removed",
            record.path.display()
        );
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(RENEW_EVERY) => {}
        }
    }
    loop {
        // A lapse goes out before the leader is asked: cut off, that
        // request waits out its timeout, and the lapse would wait with it.
        let lapsed = book().take_lapsed(boot_clock_ns());
        if !lapsed.is_empty()
            && cmd_tx
                .send(AgentCommand::PushWriterLeases { pushes: lapsed })
                .await
                .is_err()
        {
            return;
        }
        let pushes = renew_once(&link, book(), Some(&record), &node_name).await;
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
    use crate::moves::writer_lease::{LEASE, STOP_BUDGET, WriterRefusal, WriterRefused};

    fn nanos(duration: Duration) -> u64 {
        u64::try_from(duration.as_nanos()).unwrap()
    }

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
        assert!(renew_once(&link, &book, None, "n1").await.is_empty());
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
        let pushes = renew_once(&link, &book, None, "n1").await;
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
        assert!(renew_once(&link, &book, None, "n1").await.is_empty());
        assert_eq!(next_renewal(&book), RETRY_EVERY);
    }

    /// #3359 (3): a grant that lands past its own stop moment is noted as
    /// a lapse, once per such answer. A leader can't make that noise by
    /// answering slowly: the request gives up after `REQUEST_TIMEOUT`,
    /// long before `LEASE - STOP_BUDGET`. Only a Bun stalled between its
    /// send and the answer (a frozen process or VM) sees one, and then the
    /// note is true: that answer's lease had run out before it arrived.
    #[test]
    fn a_renewal_gives_up_long_before_its_grant_could_arrive_lapsed() {
        assert!(crate::bun::addresses::REQUEST_TIMEOUT * 10 <= LEASE - STOP_BUDGET);
    }

    /// #3352: cut off, no leader answers; the lease runs out and the
    /// owner stops the replica on its own. The renewal that finds it so
    /// says so once, for Bun to log then, not when the link comes back.
    #[tokio::test]
    async fn a_lease_that_runs_out_cut_off_is_reported_once() {
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(), 0)]), 0);
        let long_ago = boot_clock_ns().saturating_sub(nanos(LEASE - STOP_BUDGET) + 1_000_000_000);
        let lease = book.grant(&replica(), 0, long_ago).unwrap();
        let silent = Granting {
            silent: true,
            ..Granting::default()
        };
        assert_eq!(
            renew_once(&silent, &book, None, "n1").await,
            vec![LeasePush::Lapsed {
                replica: replica(),
                lease
            }]
        );
        assert!(renew_once(&silent, &book, None, "n1").await.is_empty());
    }

    /// A leader that never answers: a node cut off, whose requests wait
    /// for their timeout.
    struct Unanswered;

    impl RenewalLink for Unanswered {
        async fn renew(&self, _: WriterRenewRequest) -> Option<WriterRenewAnswer> {
            std::future::pending().await
        }
    }

    /// Review of #3358: on a cut-off node every request to the leader
    /// waits out its timeout. The lapse is reported before the request, so
    /// it lands when the owner stops the app, not a timeout later.
    #[tokio::test]
    async fn a_lapse_is_reported_before_a_leader_that_never_answers() {
        let directory = tempfile::tempdir().unwrap();
        let record = record_in(directory.path(), BOOT);
        book().place(&BTreeMap::from([(replica(), 0)]), boot_clock_ns());
        let long_ago = boot_clock_ns().saturating_sub(nanos(LEASE - STOP_BUDGET) + 1_000_000_000);
        let lease = book().grant(&replica(), 0, long_ago).unwrap();
        let (cmd_tx, mut cmd_rx) = mpsc::channel(4);
        let shutdown = CancellationToken::new();
        let renewals = tokio::spawn(run_writer_lease_renewals(
            Unanswered,
            record,
            "n1".into(),
            cmd_tx,
            shutdown.clone(),
        ));
        let command = tokio::time::timeout(Duration::from_secs(1), cmd_rx.recv())
            .await
            .expect("the lapse waited for the leader")
            .unwrap();
        let AgentCommand::PushWriterLeases { pushes } = command else {
            panic!("expected pushes");
        };
        assert_eq!(
            pushes,
            vec![LeasePush::Lapsed {
                replica: replica(),
                lease
            }]
        );
        shutdown.cancel();
        renewals.abort();
    }

    /// #3352: the next renewal comes by the moment the owner stops a
    /// replica, so the lapse is logged then, not up to ten seconds late.
    #[tokio::test]
    async fn the_next_renewal_comes_by_the_next_stop() {
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(), 0)]), 0);
        // Granted long enough ago that its owner stops it in about 3 s.
        let sent = boot_clock_ns().saturating_sub(nanos(LEASE - STOP_BUDGET) - 3_000_000_000);
        book.grant(&replica(), 0, sent).unwrap();
        assert!(book.all_leased(boot_clock_ns()));
        let wait = next_renewal(&book);
        assert!(wait <= Duration::from_secs(3), "{wait:?}");
        assert!(wait >= Duration::from_secs(2), "{wait:?}");
    }

    #[tokio::test]
    async fn a_failover_refusal_revokes_the_running_replica() {
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(), 0)]), 0);
        renew_once(&Granting::default(), &book, None, "n1").await;
        let refusing = Granting {
            refuse: true,
            ..Granting::default()
        };
        let pushes = renew_once(&refusing, &book, None, "n1").await;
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
        assert_eq!(renew_once(&new_council, &book, None, "n1").await.len(), 1);
        assert_eq!(new_council.asked.lock().unwrap()[0].recovery_epoch, 0);
        let old_council = Granting {
            recovery_epoch: 1,
            ..Granting::default()
        };
        assert!(renew_once(&old_council, &book, None, "n1").await.is_empty());
        assert_eq!(old_council.asked.lock().unwrap()[0].recovery_epoch, 2);
    }

    const BOOT: &str = "6f1c2a3b-0000-4000-8000-000000000001";
    const NEXT_BOOT: &str = "6f1c2a3b-0000-4000-8000-000000000002";

    fn record_in(directory: &std::path::Path, boot: &str) -> RecoveryEpochRecord {
        RecoveryEpochRecord::new(
            directory.join("writer-lease").join("recovery-epoch.json"),
            boot.to_string(),
        )
    }

    /// #3313: Bun restarts (a new book) between an answer from the
    /// recovered council and one from the old council it replaced. The
    /// restarted Bun loads the newest epoch from this boot's record, names
    /// it in its renewal, and refuses the old council's grant.
    #[tokio::test]
    async fn a_restarted_bun_still_refuses_an_older_councils_grant() {
        let directory = tempfile::tempdir().unwrap();
        let record = record_in(directory.path(), BOOT);
        let new_council = Granting {
            recovery_epoch: 2,
            ..Granting::default()
        };
        let before = LeaseBook::default();
        before.place(&BTreeMap::from([(replica(), 0)]), 0);
        assert_eq!(
            renew_once(&new_council, &before, Some(&record), "n1")
                .await
                .len(),
            1
        );

        let restarted = LeaseBook::default();
        load_recovery_epoch(&restarted, &record).await.unwrap();
        assert_eq!(restarted.recovery_epoch(), 2);
        restarted.place(&BTreeMap::from([(replica(), 0)]), 0);
        let old_council = Granting {
            recovery_epoch: 1,
            ..Granting::default()
        };
        assert!(
            renew_once(&old_council, &restarted, Some(&record), "n1")
                .await
                .is_empty()
        );
        assert_eq!(old_council.asked.lock().unwrap()[0].recovery_epoch, 2);
        assert!(restarted.start_lease(&replica(), boot_clock_ns()).is_err());
    }

    /// #3313: a reboot starts clean: a record from another boot names no
    /// epoch, as the leases from that boot hold none.
    #[tokio::test]
    async fn a_reboot_starts_clean() {
        let directory = tempfile::tempdir().unwrap();
        record_in(directory.path(), BOOT).store(3).unwrap();
        assert_eq!(record_in(directory.path(), BOOT).load().unwrap(), 3);
        assert_eq!(record_in(directory.path(), NEXT_BOOT).load().unwrap(), 0);
        // No record at all: nothing seen yet.
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(record_in(empty.path(), BOOT).load().unwrap(), 0);
    }

    /// #3313: the record only ever rises, and a record that can't be read
    /// is an error, not a clean start.
    #[tokio::test]
    async fn an_unreadable_record_is_an_error_not_a_clean_start() {
        let directory = tempfile::tempdir().unwrap();
        let record = record_in(directory.path(), BOOT);
        record.store(4).unwrap();
        std::fs::write(&record.path, b"not json").unwrap();
        assert!(record.load().is_err());
        let book = LeaseBook::default();
        assert!(load_recovery_epoch(&book, &record).await.is_err());
    }

    /// #3313: an answer from a newer council is acted on only once its
    /// epoch is stored; if the store fails, the answer is dropped, and the
    /// book stays where it was.
    #[tokio::test]
    async fn a_newer_council_is_acted_on_only_once_its_epoch_is_stored() {
        let directory = tempfile::tempdir().unwrap();
        // The record's directory is a file: every store fails.
        std::fs::write(directory.path().join("writer-lease"), b"").unwrap();
        let record = record_in(directory.path(), BOOT);
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(), 0)]), 0);
        let new_council = Granting {
            recovery_epoch: 2,
            ..Granting::default()
        };
        assert!(
            renew_once(&new_council, &book, Some(&record), "n1")
                .await
                .is_empty()
        );
        assert_eq!(book.recovery_epoch(), 0);
        // A council at the epoch already seen needs no store.
        let same = Granting::default();
        assert_eq!(renew_once(&same, &book, Some(&record), "n1").await.len(), 1);
    }

    /// #3313: loading an epoch never lowers what the book has seen.
    #[test]
    fn noting_an_epoch_only_raises_it() {
        let book = LeaseBook::default();
        book.note_recovery_epoch(3);
        assert_eq!(book.recovery_epoch(), 3);
        book.note_recovery_epoch(1);
        assert_eq!(book.recovery_epoch(), 3);
    }
}
