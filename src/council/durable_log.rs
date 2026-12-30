//! redb-backed durable Raft log storage.
//!
//! Persists the vote, committed pointer, and log entries to a crash-safe
//! embedded key-value store so a restarted node remembers what it voted for and
//! what it logged — the prerequisite for Raft's safety guarantees (and the fix
//! for the split-brain-on-restart bug, together with the bootstrap guard in
//! `cluster::runtime`). Mirrors [`super::log_store::MemLogStore`]'s trait
//! surface; the in-memory store is kept for tests.
//!
//! openraft's `StorageError` is large (~224 bytes) and dictated by its trait
//! API, so `result_large_err` on the private helpers that propagate it is
//! unavoidable — allow it module-wide.
#![allow(clippy::result_large_err)]

use std::fmt::Debug;
use std::ops::{Bound, RangeBounds};
use std::path::Path;
use std::sync::Arc;

use openraft::storage::{LogFlushed, LogState, RaftLogStorage};
use openraft::{Entry, LogId, RaftLogReader, StorageError, StorageIOError, Vote};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};

use super::types::{LOG_READ_BUDGET_BYTES, TypeConfig};
use crate::sesame::raft_encryption::{self, EncryptedEntry};

/// Log entries: index → JSON `Entry`, or the marker byte and a postcard
/// `EncryptedEntry` when the log is encrypted.
const ENTRIES: TableDefinition<u64, &[u8]> = TableDefinition::new("raft_log_entries");
/// Small metadata: vote / committed / last-purged → postcard.
const META: TableDefinition<&str, &[u8]> = TableDefinition::new("raft_log_meta");

const VOTE_KEY: &str = "vote";
const COMMITTED_KEY: &str = "committed";
const PURGED_KEY: &str = "last_purged";

/// First byte of an encrypted log value.
///
/// Plaintext values are `serde_json::to_vec(&Entry)`, which always begins
/// with `{` (0x7B); this marker is a byte a JSON entry can never start with,
/// so a stored value is encrypted iff its first byte equals this marker. That
/// one-byte test is what lets a plaintext log written before encryption (or on
/// a keyless cluster) keep loading transparently after a key is introduced —
/// the backward/forward compatibility the durable log's replay path depends on
/// (an unreadable log must not be mistaken for a fresh one, CP3).
const ENCRYPTED_MARKER: u8 = 0x01;

/// How long a committed pointer may wait in memory for an append to carry
/// it to disk before it gets a durable commit of its own (#2437).
const COMMITTED_FLUSH_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

/// A log append this slow is reported on stderr. A healthy one takes
/// milliseconds; one that waits on a stalled fsync for seconds is how a
/// one-voter council misses its write timeout (#3296).
const SLOW_APPEND: std::time::Duration = std::time::Duration::from_secs(1);

/// The stderr line for an append of `entries` log entries that took
/// `took`, or `None` if it was quick.
fn slow_append_warning(took: std::time::Duration, entries: usize) -> Option<String> {
    let noun = if entries == 1 { "entry" } else { "entries" };
    (took >= SLOW_APPEND).then(|| {
        format!(
            "raft: appending {entries} log {noun} took {} ms",
            took.as_millis()
        )
    })
}

/// The committed pointer openraft saved most recently, and whether it has
/// reached disk yet (#2437).
#[derive(Default)]
struct CommittedState {
    latest: Option<LogId<u64>>,
    /// `latest` isn't on disk yet.
    dirty: bool,
    /// Bumped on every save, so a write that carried an older pointer
    /// doesn't mark a newer one clean.
    generation: u64,
}

/// The committed pointer in memory, shared by every clone of a store.
///
/// openraft saves the pointer before every apply. Writing it in a durable
/// commit of its own cost a second fsync per committed batch, so instead it
/// waits here and rides on the next append's commit. When no append follows
/// within [`COMMITTED_FLUSH_DELAY`] it is flushed on its own, and when the
/// last handle to the store is dropped (a clean stop) it is flushed then.
struct CommittedPointer {
    db: Arc<Database>,
    // A std mutex: held only to copy or set a few fields, never across an
    // await, and also taken in `Drop` and on the blocking pool, where an
    // async lock can't be.
    state: std::sync::Mutex<CommittedState>,
    /// A delayed flush is already waiting.
    flush_scheduled: std::sync::atomic::AtomicBool,
    /// Test hook: how long, in milliseconds, a pointer write of its own
    /// takes before it commits, as on a slow eMMC (#3017).
    #[cfg(test)]
    write_delay_ms: std::sync::atomic::AtomicU64,
}

impl CommittedPointer {
    fn lock(&self) -> std::sync::MutexGuard<'_, CommittedState> {
        // A panic while holding this lock leaves plain data behind, still
        // valid, so a poisoned lock is used as it is.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The pointer an append should carry: `Some` when one is waiting.
    fn pending(&self) -> Option<(LogId<u64>, u64)> {
        let state = self.lock();
        match (state.dirty, state.latest) {
            (true, Some(latest)) => Some((latest, state.generation)),
            _ => None,
        }
    }

    /// Note that the pointer of `generation` reached disk.
    fn written(&self, generation: u64) {
        let mut state = self.lock();
        if state.generation == generation {
            state.dirty = false;
        }
    }

    /// Write a waiting pointer in a durable commit of its own. Blocking.
    fn flush(&self) -> Result<bool, StorageError<u64>> {
        let Some((latest, generation)) = self.pending() else {
            return Ok(false);
        };
        let bytes = postcard::to_stdvec(&latest).map_err(write_err)?;
        let wtx = self.db.begin_write().map_err(write_err)?;
        {
            let mut t = wtx.open_table(META).map_err(write_err)?;
            t.insert(COMMITTED_KEY, bytes.as_slice())
                .map_err(write_err)?;
        }
        #[cfg(test)]
        std::thread::sleep(std::time::Duration::from_millis(
            self.write_delay_ms
                .load(std::sync::atomic::Ordering::SeqCst),
        ));
        wtx.commit().map_err(write_err)?;
        self.written(generation);
        Ok(true)
    }
}

impl Drop for CommittedPointer {
    /// The last handle to the store is gone: a clean stop. Write the newest
    /// pointer, or `relish council recover` would replay one batch short.
    fn drop(&mut self) {
        // BLOCKING-OK: one small commit, once, as the store closes.
        if let Err(error) = self.flush() {
            crate::diag!("raft: could not write the committed pointer on close: {error}");
        }
    }
}

/// Whether a store has closed, behind the lock every flush that holds its
/// own handle to the pointer takes (#2591).
///
/// Such a flush keeps the database open while it writes. The store's last
/// handle takes the same lock as it drops, so it waits for a flush in
/// flight, and it marks the store closed, so no flush starts after it. The
/// file is closed when that drop returns, and a reopen straight after works.
pub(crate) type CloseGate = std::sync::Mutex<bool>;

/// Writes a store's waiting committed pointer on a clean stop (#2437).
///
/// It holds a weak reference (`std::sync::Weak`), which doesn't keep the
/// store's database open: once every [`DurableLogStore`] handle is gone the
/// pointer was already written by their `Drop`, and [`Self::flush`] does
/// nothing. While it writes it does hold the store open, so it writes only
/// under the store's [`CloseGate`] (#2591).
#[derive(Clone)]
pub struct CommittedFlusher {
    pointer: std::sync::Weak<CommittedPointer>,
    closed: Arc<CloseGate>,
}

impl CommittedFlusher {
    /// Write the committed pointer if one is still waiting in memory, so
    /// `relish council recover` replays every committed write.
    pub async fn flush(&self) -> Result<(), StorageError<u64>> {
        let flusher = self.clone();
        run_blocking(move || flusher.flush_now()).await
    }

    /// Write a waiting pointer now, if the store is still open. Blocking.
    fn flush_now(&self) -> Result<(), StorageError<u64>> {
        self.with_open_pointer(|pointer| pointer.flush())
    }

    /// The delayed flush: let the next pointer schedule another, then write
    /// this one. Blocking.
    fn flush_delayed(&self) -> Result<(), StorageError<u64>> {
        self.with_open_pointer(|pointer| {
            pointer
                .flush_scheduled
                .store(false, std::sync::atomic::Ordering::SeqCst);
            pointer.flush()
        })
    }

    /// Run `write` on the pointer while the store is open, holding the
    /// [`CloseGate`] throughout, so the store's last handle can't close the
    /// file under it, nor drop before it and leave it holding the file.
    fn with_open_pointer(
        &self,
        write: impl FnOnce(&CommittedPointer) -> Result<bool, StorageError<u64>>,
    ) -> Result<(), StorageError<u64>> {
        let closed = lock_gate(&self.closed);
        if *closed {
            return Ok(());
        }
        let Some(pointer) = self.pointer.upgrade() else {
            return Ok(());
        };
        write(&pointer).map(|_| ())
        // `pointer` is dropped here, before `closed` (locals drop in reverse
        // order), so a store handle waiting at the gate is never left with
        // this flush still holding the database.
    }
}

/// Take a [`CloseGate`]. It guards one flag, set once and never left
/// half-written, so a poisoned lock is used as it is.
pub(crate) fn lock_gate(gate: &CloseGate) -> std::sync::MutexGuard<'_, bool> {
    gate.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Durable Raft log + vote storage backed by redb.
///
/// `Clone` shares the underlying `Arc<Database>`, so the log reader (used by
/// replication tasks) sees the same data as the main Raft task.
#[derive(Clone)]
pub struct DurableLogStore {
    db: Arc<Database>,
    /// The committed pointer waiting for the next append (#2437).
    committed: Arc<CommittedPointer>,
    /// Set by the last handle as it drops, once no flush is in flight (#2591).
    closed: Arc<CloseGate>,
    /// Input key material for at-rest log encryption, or `None` for a keyless
    /// (dev / pre-security) cluster that stores entries as plaintext JSON.
    ///
    /// When present this is the cluster master key (`wrapping_ikm`); it is fed
    /// as HKDF IKM to [`raft_encryption::encrypt_entry`] /
    /// [`raft_encryption::decrypt_entry`], each of which calls
    /// `derive_log_encryption_key` internally with a fresh per-entry salt.
    key: Option<Vec<u8>>,
    /// Test hook: how many write transactions this store committed durably,
    /// that is, with an fsync (#2437).
    #[cfg(test)]
    durable_commits: Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for DurableLogStore {
    /// The last handle marks the store closed, after waiting for a flush in
    /// flight to let go of the pointer (#2591). Its fields drop after this
    /// returns, and with them the pointer (which writes itself) and the
    /// database, so the file is closed by the time the drop returns.
    fn drop(&mut self) {
        // BLOCKING-OK: waits for at most one small commit already in flight.
        let mut closed = lock_gate(&self.closed);
        // A flush holds the pointer only under this lock, so with it held
        // every other strong reference is another store handle.
        if Arc::strong_count(&self.committed) == 1 {
            *closed = true;
        }
    }
}

/// Map any error into an openraft read-logs storage error.
fn read_err<E: std::error::Error + 'static>(e: E) -> StorageError<u64> {
    StorageError::from(StorageIOError::read_logs(&e))
}

/// Map any error into an openraft write-logs storage error.
fn write_err<E: std::error::Error + 'static>(e: E) -> StorageError<u64> {
    StorageError::from(StorageIOError::write_logs(&e))
}

/// Decode a log entry from stored bytes.
///
/// Reads JSON, the only format log entries have been stored in since they
/// stopped being binary (an `AppSpec` never survived a positional format).
fn decode_entry(bytes: &[u8]) -> Result<Entry<TypeConfig>, StorageError<u64>> {
    serde_json::from_slice(bytes).map_err(read_err)
}

/// Decode one postcard value that must fill `bytes` exactly.
///
/// Leftover bytes mean the value is damaged or was written in another
/// format (bincode, before state format 70), so they're refused rather
/// than ignored: a misread vote is worse than an unreadable one.
fn decode_exact<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, StorageError<u64>> {
    let (value, rest) = postcard::take_from_bytes(bytes).map_err(read_err)?;
    if !rest.is_empty() {
        return Err(read_err(std::io::Error::other(format!(
            "{} trailing bytes after a stored raft value",
            rest.len()
        ))));
    }
    Ok(value)
}

impl DurableLogStore {
    /// Open (or create) a plaintext durable log store at `path`.
    ///
    /// Equivalent to [`open_with_key`](Self::open_with_key) with no key: entries
    /// are stored as plaintext JSON, exactly as before at-rest encryption
    /// existed.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, redb::Error> {
        Self::open_with_key(path, None)
    }

    /// Open (or create) a durable log store at `path`, optionally encrypting
    /// entries at rest.
    ///
    /// When `key` is `Some`, each entry's value is encrypted (AES-256-GCM,
    /// per-entry salt+nonce) before being written and decrypted on read. When
    /// it is `None`, entries are stored as plaintext JSON. Either way a value
    /// written by an earlier run — plaintext or encrypted — still loads: the
    /// read path detects the on-disk format per value, so introducing (or, with
    /// the same key, retaining) encryption never breaks the existing
    /// open/replay path.
    pub fn open_with_key(
        path: impl AsRef<Path>,
        key: Option<Vec<u8>>,
    ) -> Result<Self, redb::Error> {
        let db = Database::create(path)?;
        // Materialise the tables so reads on a fresh store don't error.
        let wtx = db.begin_write()?;
        {
            wtx.open_table(ENTRIES)?;
            wtx.open_table(META)?;
        }
        wtx.commit()?;
        let db = Arc::new(db);
        Ok(Self {
            committed: Arc::new(CommittedPointer {
                db: Arc::clone(&db),
                state: std::sync::Mutex::default(),
                flush_scheduled: std::sync::atomic::AtomicBool::new(false),
                #[cfg(test)]
                write_delay_ms: std::sync::atomic::AtomicU64::new(0),
            }),
            closed: Arc::default(),
            db,
            key,
            #[cfg(test)]
            durable_commits: Arc::default(),
        })
    }

    /// Encode an entry into the bytes stored in redb.
    ///
    /// Plaintext JSON when keyless; when a key is present, the JSON is
    /// encrypted and the `EncryptedEntry` is postcard behind a one-byte marker
    /// so the read path can tell the two formats apart.
    fn encode_value(&self, entry: &Entry<TypeConfig>) -> Result<Vec<u8>, StorageError<u64>> {
        // JSON, not postcard: log entries carry `RaftRequest`, whose `AppSpec`
        // uses config types (`Replicas`, `ResourceRange`) with `deserialize_any`
        // for TOML ergonomics. A positional binary format isn't self-describing
        // and can't drive `deserialize_any`, so it corrupts on read-back. The
        // snapshot uses JSON for the same reason. Votes and log ids are
        // postcard: they're plain openraft numeric types.
        let json = serde_json::to_vec(entry).map_err(write_err)?;
        match &self.key {
            None => Ok(json),
            Some(ikm) => {
                let encrypted = raft_encryption::encrypt_entry(&json, ikm).map_err(write_err)?;
                // postcard is safe here: `EncryptedEntry` is plain byte
                // vectors/arrays, no `deserialize_any`.
                let body = postcard::to_stdvec(&encrypted).map_err(write_err)?;
                let mut out = Vec::with_capacity(body.len() + 1);
                out.push(ENCRYPTED_MARKER);
                out.extend_from_slice(&body);
                Ok(out)
            }
        }
    }

    /// Decode an entry from the bytes stored in redb, transparently handling
    /// both plaintext and encrypted values.
    ///
    /// An encrypted value (marker byte) requires the key that wrote it; a
    /// plaintext value is decoded directly regardless of whether a key is now
    /// configured. Refusing to decode an encrypted value with no key available
    /// surfaces as a read error rather than silently losing log entries.
    fn decode_value(&self, bytes: &[u8]) -> Result<Entry<TypeConfig>, StorageError<u64>> {
        if bytes.first() == Some(&ENCRYPTED_MARKER) {
            let encrypted: EncryptedEntry = decode_exact(&bytes[1..])?;
            let ikm = self.key.as_ref().ok_or_else(|| {
                read_err(std::io::Error::other(
                    "encrypted raft log entry but no encryption key available",
                ))
            })?;
            let json = raft_encryption::decrypt_entry(&encrypted, ikm).map_err(read_err)?;
            decode_entry(&json)
        } else {
            decode_entry(bytes)
        }
    }

    /// Whether the store has never been written to (no vote and no log).
    ///
    /// The bootstrap guard uses this: only a genuinely fresh node initialises a
    /// new cluster; a restarted node has a populated store and must resume.
    /// Read errors propagate: a store we cannot read is unknown, not fresh —
    /// re-bootstrapping on top of a damaged store is the exact split-brain
    /// the durable log exists to prevent (C3/CP3).
    pub fn is_fresh(&self) -> Result<bool, StorageError<u64>> {
        Ok(self.get_vote()?.is_none() && self.last_log_index()?.is_none())
    }

    /// The last log id compacted away, `None` if nothing was ever purged.
    ///
    /// Startup validation compares this against the loaded snapshot's
    /// `last_applied`: a purge past what the snapshot covers means the state
    /// cannot be reconstructed.
    pub fn last_purged_log_id(&self) -> Result<Option<LogId<u64>>, StorageError<u64>> {
        self.last_purged()
    }

    // -- redb helpers ------------------------------------------------------

    fn put_meta(&self, key: &str, value: &[u8]) -> Result<(), StorageError<u64>> {
        let wtx = self.db.begin_write().map_err(write_err)?;
        {
            let mut t = wtx.open_table(META).map_err(write_err)?;
            t.insert(key, value).map_err(write_err)?;
        }
        wtx.commit().map_err(write_err)?;
        self.count_durable_commit();
        Ok(())
    }

    fn del_meta(&self, key: &str) -> Result<(), StorageError<u64>> {
        let wtx = self.db.begin_write().map_err(write_err)?;
        {
            let mut t = wtx.open_table(META).map_err(write_err)?;
            t.remove(key).map_err(write_err)?;
        }
        wtx.commit().map_err(write_err)?;
        self.count_durable_commit();
        Ok(())
    }

    fn get_meta(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError<u64>> {
        let rtx = self.db.begin_read().map_err(read_err)?;
        let t = rtx.open_table(META).map_err(read_err)?;
        Ok(t.get(key).map_err(read_err)?.map(|v| v.value().to_vec()))
    }

    fn get_vote(&self) -> Result<Option<Vote<u64>>, StorageError<u64>> {
        match self.get_meta(VOTE_KEY)? {
            Some(bytes) => Ok(Some(decode_exact(&bytes)?)),
            None => Ok(None),
        }
    }

    fn last_log_index(&self) -> Result<Option<u64>, StorageError<u64>> {
        let rtx = self.db.begin_read().map_err(read_err)?;
        let t = rtx.open_table(ENTRIES).map_err(read_err)?;
        Ok(t.last().map_err(read_err)?.map(|(k, _)| k.value()))
    }

    fn read_entry(&self, index: u64) -> Result<Option<Entry<TypeConfig>>, StorageError<u64>> {
        let rtx = self.db.begin_read().map_err(read_err)?;
        let t = rtx.open_table(ENTRIES).map_err(read_err)?;
        match t.get(index).map_err(read_err)? {
            Some(v) => Ok(Some(self.decode_value(v.value())?)),
            None => Ok(None),
        }
    }

    /// Read the entries in `range`, in order, stopping before the entry that
    /// would take their stored bytes past `budget`. The first entry is always
    /// read, however large, so a non-empty range never reads as empty.
    fn read_range<RB: RangeBounds<u64>>(
        &self,
        range: RB,
        budget: usize,
    ) -> Result<Vec<Entry<TypeConfig>>, StorageError<u64>> {
        let bounds = (
            copy_bound(range.start_bound()),
            copy_bound(range.end_bound()),
        );
        let rtx = self.db.begin_read().map_err(read_err)?;
        let t = rtx.open_table(ENTRIES).map_err(read_err)?;
        let mut out = Vec::new();
        let mut bytes = 0usize;
        for row in t.range::<u64>(bounds).map_err(read_err)? {
            let (_, v) = row.map_err(read_err)?;
            let stored = v.value();
            bytes = bytes.saturating_add(stored.len());
            if bytes > budget && !out.is_empty() {
                break;
            }
            out.push(self.decode_value(stored)?);
        }
        Ok(out)
    }

    /// Directly persist entries. Shared by `append` and used by tests (openraft's
    /// `LogFlushed` callback is `pub(crate)`, so tests exercise this instead).
    pub(crate) fn write_entries(
        &self,
        entries: impl IntoIterator<Item = Entry<TypeConfig>>,
    ) -> Result<(), StorageError<u64>> {
        // A committed pointer waiting in memory rides on this commit, so a
        // committed batch costs one fsync, not two (#2437). It names an
        // entry already on disk, so the pointer is never ahead of the log.
        let pending = self.committed.pending();
        let wtx = self.db.begin_write().map_err(write_err)?;
        {
            let mut t = wtx.open_table(ENTRIES).map_err(write_err)?;
            for entry in entries {
                let bytes = self.encode_value(&entry)?;
                t.insert(entry.log_id.index, bytes.as_slice())
                    .map_err(write_err)?;
            }
            if let Some((committed, _)) = pending {
                let bytes = postcard::to_stdvec(&committed).map_err(write_err)?;
                let mut meta = wtx.open_table(META).map_err(write_err)?;
                meta.insert(COMMITTED_KEY, bytes.as_slice())
                    .map_err(write_err)?;
            }
        }
        // commit() fsyncs — the entries are durable once this returns.
        wtx.commit().map_err(write_err)?;
        self.count_durable_commit();
        if let Some((_, generation)) = pending {
            self.committed.written(generation);
        }
        Ok(())
    }

    /// Flush the committed pointer [`COMMITTED_FLUSH_DELAY`] from now, unless
    /// an append has carried it to disk by then, so an idle council's last
    /// committed write still reaches disk.
    ///
    /// The waiting task holds only a weak reference: it never keeps the
    /// database open after the store's last handle is gone (which flushes
    /// on its own, in `Drop`).
    fn schedule_committed_flush(&self) {
        use std::sync::atomic::Ordering;
        if self.committed.flush_scheduled.swap(true, Ordering::SeqCst) {
            return;
        }
        let flusher = self.committed_flusher();
        tokio::spawn(async move {
            tokio::time::sleep(COMMITTED_FLUSH_DELAY).await;
            let result = tokio::task::spawn_blocking(move || flusher.flush_delayed()).await;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    crate::diag!("raft: could not write the committed pointer: {error}")
                }
                Err(error) => crate::diag!("raft: the committed pointer flush failed: {error}"),
            }
        });
    }

    /// A handle that writes this store's waiting committed pointer on a
    /// clean stop, without keeping the store open meanwhile (#2437).
    pub fn committed_flusher(&self) -> CommittedFlusher {
        CommittedFlusher {
            pointer: Arc::downgrade(&self.committed),
            closed: Arc::clone(&self.closed),
        }
    }

    /// Test hook: make every pointer write of its own (the delayed flush, a
    /// clean stop's flush and the one in `Drop`) take `delay` (#3017).
    #[cfg(test)]
    pub(crate) fn slow_pointer_writes(&self, delay: std::time::Duration) {
        self.committed.write_delay_ms.store(
            u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::SeqCst,
        );
    }

    /// Test hook: count a durable commit.
    fn count_durable_commit(&self) {
        #[cfg(test)]
        self.durable_commits
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test hook: how many durable (fsynced) commits this store has made.
    #[cfg(test)]
    fn durable_commits(&self) -> usize {
        self.durable_commits
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn last_purged(&self) -> Result<Option<LogId<u64>>, StorageError<u64>> {
        match self.get_meta(PURGED_KEY)? {
            Some(bytes) => Ok(Some(decode_exact(&bytes)?)),
            None => Ok(None),
        }
    }
}

/// Run a blocking redb closure on the blocking pool (M7).
///
/// Every redb `commit()` fsyncs, so running these inline on an openraft async
/// storage method blocked a tokio runtime worker on disk I/O. `spawn_blocking`
/// moves that off the async workers; a panic in the task maps to a write error.
async fn run_blocking<T, F>(f: F) -> Result<T, StorageError<u64>>
where
    F: FnOnce() -> Result<T, StorageError<u64>> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(result) => result,
        Err(join_err) => Err(write_err(join_err)),
    }
}

/// Copy a `Bound<&u64>` into an owned `Bound<u64>`.
fn copy_bound(b: Bound<&u64>) -> Bound<u64> {
    match b {
        Bound::Included(&i) => Bound::Included(i),
        Bound::Excluded(&i) => Bound::Excluded(i),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// Read-only handle into the durable log store.
#[derive(Clone)]
pub struct DurableLogReader {
    store: DurableLogStore,
}

impl RaftLogReader<TypeConfig> for DurableLogReader {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + Send>(
        &mut self,
        range: RB,
    ) -> Result<Vec<Entry<TypeConfig>>, StorageError<u64>> {
        self.store.read_range_blocking(range, usize::MAX).await
    }

    /// The entries openraft puts in one AppendEntries: at most
    /// [`LOG_READ_BUDGET_BYTES`] of them, and never none (#2370).
    async fn limited_get_log_entries(
        &mut self,
        start: u64,
        end: u64,
    ) -> Result<Vec<Entry<TypeConfig>>, StorageError<u64>> {
        self.store
            .read_range_blocking(start..end, LOG_READ_BUDGET_BYTES)
            .await
    }
}

impl RaftLogReader<TypeConfig> for DurableLogStore {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + Send>(
        &mut self,
        range: RB,
    ) -> Result<Vec<Entry<TypeConfig>>, StorageError<u64>> {
        self.read_range_blocking(range, usize::MAX).await
    }

    async fn limited_get_log_entries(
        &mut self,
        start: u64,
        end: u64,
    ) -> Result<Vec<Entry<TypeConfig>>, StorageError<u64>> {
        self.read_range_blocking(start..end, LOG_READ_BUDGET_BYTES)
            .await
    }
}

impl DurableLogStore {
    /// [`Self::read_range`] on the blocking pool. A read is redb I/O plus
    /// decryption and decoding per entry, and after a restart openraft can
    /// ask for thousands of entries at once from its core loop, which sends
    /// no heartbeats while it waits.
    async fn read_range_blocking<RB: RangeBounds<u64>>(
        &self,
        range: RB,
        budget: usize,
    ) -> Result<Vec<Entry<TypeConfig>>, StorageError<u64>> {
        let bounds = (
            copy_bound(range.start_bound()),
            copy_bound(range.end_bound()),
        );
        let store = self.clone();
        run_blocking(move || store.read_range(bounds, budget)).await
    }
}

impl RaftLogStorage<TypeConfig> for DurableLogStore {
    type LogReader = DurableLogReader;

    async fn get_log_state(&mut self) -> Result<LogState<TypeConfig>, StorageError<u64>> {
        let store = self.clone();
        run_blocking(move || {
            let last_purged = store.last_purged()?;
            let last_log_id = match store.last_log_index()? {
                Some(index) => store.read_entry(index)?.map(|e| e.log_id).or(last_purged),
                None => last_purged,
            };
            Ok(LogState {
                last_purged_log_id: last_purged,
                last_log_id,
            })
        })
        .await
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        DurableLogReader {
            store: self.clone(),
        }
    }

    async fn save_vote(&mut self, vote: &Vote<u64>) -> Result<(), StorageError<u64>> {
        let bytes = postcard::to_stdvec(vote).map_err(write_err)?;
        let store = self.clone();
        run_blocking(move || store.put_meta(VOTE_KEY, &bytes)).await
    }

    async fn read_vote(&mut self) -> Result<Option<Vote<u64>>, StorageError<u64>> {
        let store = self.clone();
        run_blocking(move || store.get_vote()).await
    }

    async fn save_committed(
        &mut self,
        committed: Option<LogId<u64>>,
    ) -> Result<(), StorageError<u64>> {
        // The vote must be durable before it's acted on; the committed
        // pointer needn't be. openraft re-commits entries it finds in the
        // log once a leader is known, so a pointer a crash left one batch
        // behind costs nothing but a re-apply (#2437).
        {
            let mut state = self.committed.lock();
            state.latest = committed;
            state.dirty = committed.is_some();
            state.generation = state.generation.wrapping_add(1);
        }
        let Some(_) = committed else {
            let store = self.clone();
            return run_blocking(move || store.del_meta(COMMITTED_KEY)).await;
        };
        self.schedule_committed_flush();
        Ok(())
    }

    async fn read_committed(&mut self) -> Result<Option<LogId<u64>>, StorageError<u64>> {
        if let Some((latest, _)) = self.committed.pending() {
            return Ok(Some(latest));
        }
        let store = self.clone();
        run_blocking(move || match store.get_meta(COMMITTED_KEY)? {
            Some(bytes) => Ok(Some(decode_exact(&bytes)?)),
            None => Ok(None),
        })
        .await
    }

    async fn append<I>(
        &mut self,
        entries: I,
        callback: LogFlushed<TypeConfig>,
    ) -> Result<(), StorageError<u64>>
    where
        I: IntoIterator<Item = Entry<TypeConfig>> + Send,
        I::IntoIter: Send,
    {
        // Entries are on disk and fsynced once write_entries returns; only then
        // do we signal openraft that the write completed. The fsync runs on the
        // blocking pool (M7), and we await it before the callback so the
        // durability ordering openraft relies on is preserved.
        let entries: Vec<Entry<TypeConfig>> = entries.into_iter().collect();
        let count = entries.len();
        let store = self.clone();
        let started = std::time::Instant::now();
        run_blocking(move || store.write_entries(entries)).await?;
        if let Some(warning) = slow_append_warning(started.elapsed(), count) {
            crate::diag!("{warning}");
        }
        callback.log_io_completed(Ok(()));
        Ok(())
    }

    async fn truncate(&mut self, log_id: LogId<u64>) -> Result<(), StorageError<u64>> {
        let store = self.clone();
        run_blocking(move || {
            let wtx = store.db.begin_write().map_err(write_err)?;
            {
                let mut t = wtx.open_table(ENTRIES).map_err(write_err)?;
                // Remove everything from log_id.index onward. A row read error
                // propagates: silently skipping a key would leave a stale entry
                // that a later election could resurrect.
                let mut keys = Vec::new();
                for row in t.range::<u64>(log_id.index..).map_err(write_err)? {
                    let (k, _) = row.map_err(write_err)?;
                    keys.push(k.value());
                }
                for k in keys {
                    t.remove(k).map_err(write_err)?;
                }
            }
            wtx.commit().map_err(write_err)?;
            store.count_durable_commit();
            Ok(())
        })
        .await
    }

    async fn purge(&mut self, log_id: LogId<u64>) -> Result<(), StorageError<u64>> {
        let bytes = postcard::to_stdvec(&log_id).map_err(write_err)?;
        let store = self.clone();
        run_blocking(move || {
            let wtx = store.db.begin_write().map_err(write_err)?;
            {
                let mut meta = wtx.open_table(META).map_err(write_err)?;
                meta.insert(PURGED_KEY, bytes.as_slice())
                    .map_err(write_err)?;
                let mut t = wtx.open_table(ENTRIES).map_err(write_err)?;
                // Same as truncate: propagate row errors instead of skipping keys.
                let mut keys = Vec::new();
                for row in t.range::<u64>(..=log_id.index).map_err(write_err)? {
                    let (k, _) = row.map_err(write_err)?;
                    keys.push(k.value());
                }
                for k in keys {
                    t.remove(k).map_err(write_err)?;
                }
            }
            wtx.commit().map_err(write_err)?;
            store.count_durable_commit();
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use openraft::{CommittedLeaderId, EntryPayload, LogId};

    use super::*;

    fn log_id(term: u64, index: u64) -> LogId<u64> {
        LogId::new(CommittedLeaderId::new(term, 0), index)
    }

    fn entry(term: u64, index: u64) -> Entry<TypeConfig> {
        Entry {
            log_id: log_id(term, index),
            payload: EntryPayload::Blank,
        }
    }

    /// A write that waits on its log append for seconds says so on stderr,
    /// so a council write that times out shows whether the disk held it
    /// (#3296). A quick append stays quiet.
    #[test]
    fn a_slow_log_append_is_reported_and_a_quick_one_is_not() {
        assert_eq!(slow_append_warning(Duration::from_millis(999), 1), None);
        assert_eq!(
            slow_append_warning(Duration::from_millis(1_000), 1).as_deref(),
            Some("raft: appending 1 log entry took 1000 ms")
        );
        assert_eq!(
            slow_append_warning(Duration::from_millis(12_345), 3).as_deref(),
            Some("raft: appending 3 log entries took 12345 ms")
        );
    }

    #[tokio::test]
    async fn durable_log_round_trips_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.redb");

        // First "run": write vote, entries, committed.
        {
            let mut store = DurableLogStore::open(&path).unwrap();
            assert!(store.is_fresh().unwrap());

            store.save_vote(&Vote::new(3, 42)).await.unwrap();
            store
                .write_entries(vec![entry(1, 1), entry(1, 2), entry(2, 3)])
                .unwrap();
            store.save_committed(Some(log_id(2, 3))).await.unwrap();

            assert!(!store.is_fresh().unwrap());
        }

        // Second "run": reopen the same path; everything must have survived.
        let mut store = DurableLogStore::open(&path).unwrap();
        assert_eq!(store.read_vote().await.unwrap(), Some(Vote::new(3, 42)));
        assert_eq!(store.read_committed().await.unwrap(), Some(log_id(2, 3)));

        let state = store.get_log_state().await.unwrap();
        assert_eq!(state.last_log_id, Some(log_id(2, 3)));
        assert!(state.last_purged_log_id.is_none());

        let mut reader = store.get_log_reader().await;
        let entries = reader.try_get_log_entries(1..4).await.unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].log_id.index, 1);
        assert_eq!(entries[2].log_id.index, 3);
    }

    fn config_entry(index: u64, value_bytes: usize) -> Entry<TypeConfig> {
        Entry {
            log_id: log_id(1, index),
            payload: EntryPayload::Normal(crate::council::types::RaftRequest::ConfigSet {
                key: format!("key-{index}"),
                value: "x".repeat(value_bytes),
            }),
        }
    }

    /// #2370: openraft asks for up to 300 entries per AppendEntries and
    /// nothing bounded their bytes, so a batch of large entries made a frame
    /// the receiver drops, for ever.
    #[tokio::test]
    async fn a_bounded_read_stops_at_the_byte_budget_but_returns_at_least_one_entry() {
        use crate::council::types::LOG_READ_BUDGET_BYTES;
        let dir = tempfile::tempdir().unwrap();
        let mut store = DurableLogStore::open(dir.path().join("store.redb")).unwrap();
        let mib = 1024 * 1024;
        store
            .write_entries((1..=10).map(|index| config_entry(index, mib)))
            .unwrap();

        let mut reader = store.get_log_reader().await;
        let entries = reader.limited_get_log_entries(1, 11).await.unwrap();
        assert!(!entries.is_empty());
        assert!(
            entries.len() <= LOG_READ_BUDGET_BYTES / mib,
            "{} entries of 1 MiB came back for a {LOG_READ_BUDGET_BYTES}-byte budget",
            entries.len()
        );
        for (offset, entry) in entries.iter().enumerate() {
            assert_eq!(entry.log_id.index, 1 + offset as u64);
        }

        // One entry bigger than the whole budget still comes back, alone:
        // openraft needs a non-empty answer for a non-empty range.
        store
            .write_entries(vec![config_entry(11, LOG_READ_BUDGET_BYTES + mib)])
            .unwrap();
        let entries = reader.limited_get_log_entries(11, 12).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].log_id.index, 11);
        // The same holds from the store itself.
        let entries = store.limited_get_log_entries(10, 12).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].log_id.index, 10);
    }

    /// #2437: openraft saves the committed pointer before every apply, and
    /// that was a durable commit of its own: two fsyncs per committed batch.
    #[tokio::test]
    async fn committing_a_batch_costs_one_fsync_not_two() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = DurableLogStore::open(dir.path().join("store.redb")).unwrap();
        let before = store.durable_commits();
        for index in 1..=10 {
            store.write_entries(vec![entry(1, index)]).unwrap();
            store.save_committed(Some(log_id(1, index))).await.unwrap();
        }
        let commits = store.durable_commits() - before;
        assert!(
            commits <= 11,
            "ten appended and committed batches cost {commits} durable commits"
        );
    }

    /// The pointer rides on the next append, so after a crash it may be one
    /// batch behind, never ahead of the log, and a clean stop loses nothing.
    #[tokio::test]
    async fn a_committed_pointer_survives_a_reopen_once_the_next_append_lands() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.redb");
        {
            let mut store = DurableLogStore::open(&path).unwrap();
            for index in 1..=10 {
                store.write_entries(vec![entry(1, index)]).unwrap();
                store.save_committed(Some(log_id(1, index))).await.unwrap();
            }
            // What a crash would leave: the pointer the last append carried.
            let on_disk: LogId<u64> =
                decode_exact(&store.get_meta(COMMITTED_KEY).unwrap().unwrap()).unwrap();
            assert!(on_disk >= log_id(1, 9));
            assert!(on_disk.index <= store.last_log_index().unwrap().unwrap());
        }
        // A clean stop (the last handle dropped) writes the newest pointer.
        let mut store = DurableLogStore::open(&path).unwrap();
        assert_eq!(store.read_committed().await.unwrap(), Some(log_id(1, 10)));
    }

    /// #2591: a flush that took its own handle to the pointer (the delayed
    /// one, or the one a clean stop runs) is still writing when the store's
    /// last handle drops. The drop waits for it, so the file is closed when
    /// the drop returns, and an offline reopen straight after (`relish
    /// council recover`, or a restart in the same process) finds it free,
    /// not "Database already open".
    #[test]
    fn dropping_the_last_handle_waits_for_a_flush_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.redb");
        let store = DurableLogStore::open(&path).unwrap();
        {
            let mut state = store.committed.lock();
            state.latest = Some(log_id(1, 1));
            state.dirty = true;
            state.generation = 1;
        }
        // Holding the writer parks the flush inside its commit.
        let writer = store.db.begin_write().unwrap();
        let flusher = store.committed_flusher();
        let flushing = std::thread::spawn(move || flusher.flush_now());
        while Arc::strong_count(&store.committed) < 2 {
            std::thread::yield_now();
        }

        let reopen_path = path.clone();
        let reopening = std::thread::spawn(move || {
            drop(store);
            Database::open(&reopen_path).map(drop)
        });
        // Long enough for a drop that doesn't wait to return and reopen; the
        // drop that waits blocks until the writer goes, whatever this is.
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(writer);

        flushing.join().unwrap().unwrap();
        let reopened = reopening.join().unwrap();
        assert!(
            reopened.is_ok(),
            "the store was still open after its last handle dropped: {reopened:?}"
        );
        let store = DurableLogStore::open(&path).unwrap();
        let on_disk: LogId<u64> =
            decode_exact(&store.get_meta(COMMITTED_KEY).unwrap().unwrap()).unwrap();
        assert_eq!(on_disk, log_id(1, 1));
    }

    #[test]
    fn is_fresh_errors_when_the_vote_is_unreadable() {
        // A vote that exists but cannot be decoded must NOT read as "fresh".
        // Treating an unreadable store as fresh would re-bootstrap a new
        // single-node cluster on top of a damaged one — the exact
        // split-brain the durable store exists to prevent (C3/CP3).
        let dir = tempfile::tempdir().unwrap();
        let store = DurableLogStore::open(dir.path().join("store.redb")).unwrap();
        store.put_meta(VOTE_KEY, &[]).unwrap();
        assert!(
            store.is_fresh().is_err(),
            "an unreadable vote must propagate as an error, not read as fresh"
        );
    }

    fn raw_meta_bytes(store: &DurableLogStore, key: &str) -> Vec<u8> {
        store.get_meta(key).unwrap().unwrap()
    }

    #[tokio::test]
    async fn vote_and_log_ids_are_stored_as_postcard() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = DurableLogStore::open(dir.path().join("store.redb")).unwrap();
        let vote = Vote::new(3, 42);
        store.save_vote(&vote).await.unwrap();
        store.save_committed(Some(log_id(2, 3))).await.unwrap();
        store.write_entries(vec![entry(1, 1), entry(1, 2)]).unwrap();
        store.purge(log_id(1, 2)).await.unwrap();

        assert_eq!(
            raw_meta_bytes(&store, VOTE_KEY),
            postcard::to_stdvec(&vote).unwrap()
        );
        assert_eq!(
            raw_meta_bytes(&store, COMMITTED_KEY),
            postcard::to_stdvec(&log_id(2, 3)).unwrap()
        );
        assert_eq!(
            raw_meta_bytes(&store, PURGED_KEY),
            postcard::to_stdvec(&log_id(1, 2)).unwrap()
        );
    }

    /// The vote as bincode wrote it before postcard: term and node id as
    /// fixed-width little-endian `u64`s, then the committed flag. Read as
    /// postcard, it would be term 3, node 0, uncommitted, with 13 bytes left
    /// over, and those leftover bytes are what refuse it. The state stamp
    /// refuses the whole directory first; this is the second line.
    #[test]
    fn a_bincode_vote_from_the_previous_generation_is_refused_not_misread() {
        let dir = tempfile::tempdir().unwrap();
        let store = DurableLogStore::open(dir.path().join("store.redb")).unwrap();
        let mut old = 3u64.to_le_bytes().to_vec();
        old.extend(42u64.to_le_bytes());
        old.push(1);
        store.put_meta(VOTE_KEY, &old).unwrap();
        assert!(store.get_vote().is_err());
        assert!(store.is_fresh().is_err());
    }

    #[test]
    fn a_log_id_with_trailing_bytes_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = DurableLogStore::open(dir.path().join("store.redb")).unwrap();
        let mut bytes = postcard::to_stdvec(&log_id(1, 2)).unwrap();
        bytes.push(0);
        store.put_meta(PURGED_KEY, &bytes).unwrap();
        assert!(store.last_purged_log_id().is_err());
    }

    #[tokio::test]
    async fn last_purged_log_id_reports_the_purge_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = DurableLogStore::open(dir.path().join("store.redb")).unwrap();
        assert_eq!(store.last_purged_log_id().unwrap(), None);

        store.write_entries(vec![entry(1, 1), entry(1, 2)]).unwrap();
        store.purge(log_id(1, 2)).await.unwrap();
        assert_eq!(store.last_purged_log_id().unwrap(), Some(log_id(1, 2)));
    }

    #[tokio::test]
    async fn truncate_and_purge_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.redb");
        let mut store = DurableLogStore::open(&path).unwrap();

        store
            .write_entries(vec![entry(1, 1), entry(1, 2), entry(1, 3), entry(1, 4)])
            .unwrap();

        // Truncate from index 3 onward.
        store.truncate(log_id(1, 3)).await.unwrap();
        let mut reader = store.get_log_reader().await;
        assert_eq!(reader.try_get_log_entries(1..10).await.unwrap().len(), 2);

        // Purge up to index 1 (inclusive).
        store.purge(log_id(1, 1)).await.unwrap();
        let state = store.get_log_state().await.unwrap();
        assert_eq!(state.last_purged_log_id, Some(log_id(1, 1)));
        let remaining = store.get_log_reader().await;
        assert_eq!(
            remaining.clone().try_get_log_entries(0..10).await.unwrap()[0]
                .log_id
                .index,
            2
        );
    }

    /// Stand-in for the cluster master key (`wrapping_ikm`). HKDF accepts any
    /// IKM length, so a plain byte string is fine.
    fn test_key() -> Vec<u8> {
        b"cluster-master-key-for-raft-log-tests".to_vec()
    }

    /// Read the exact bytes stored under `index`, to assert the on-disk format.
    fn raw_entry_bytes(store: &DurableLogStore, index: u64) -> Vec<u8> {
        let rtx = store.db.begin_read().unwrap();
        let t = rtx.open_table(ENTRIES).unwrap();
        t.get(index).unwrap().unwrap().value().to_vec()
    }

    #[tokio::test]
    async fn encrypted_log_round_trips_append_and_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.redb");
        let key = test_key();

        let mut store = DurableLogStore::open_with_key(&path, Some(key.clone())).unwrap();
        store.write_entries(vec![entry(1, 1), entry(2, 2)]).unwrap();

        // On disk it is ciphertext behind the marker, not the plaintext JSON.
        let raw = raw_entry_bytes(&store, 1);
        assert_eq!(raw.first(), Some(&ENCRYPTED_MARKER));
        let plaintext = serde_json::to_vec(&entry(1, 1)).unwrap();
        assert!(
            raft_encryption::is_encrypted(&raw, &plaintext),
            "stored value must not contain the plaintext entry"
        );

        // Behind the marker, the envelope is exactly one postcard value.
        let (envelope, rest) = postcard::take_from_bytes::<EncryptedEntry>(&raw[1..]).unwrap();
        assert!(rest.is_empty());
        assert_eq!(
            raft_encryption::decrypt_entry(&envelope, &key).unwrap(),
            plaintext
        );

        let mut reader = store.get_log_reader().await;
        let entries = reader.try_get_log_entries(1..3).await.unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].log_id.index, 1);
        assert_eq!(entries[1].log_id.index, 2);

        // Survives a reopen with the same key. The reader holds a clone of the
        // db Arc, so it must be dropped too before redb releases the file.
        drop(reader);
        drop(store);
        let mut store = DurableLogStore::open_with_key(&path, Some(key)).unwrap();
        let mut reader = store.get_log_reader().await;
        assert_eq!(reader.try_get_log_entries(1..3).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn plaintext_log_round_trips_without_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.redb");

        let mut store = DurableLogStore::open_with_key(&path, None).unwrap();
        store.write_entries(vec![entry(1, 1)]).unwrap();

        // Keyless: the value is plaintext JSON (starts with `{`), never the marker.
        let raw = raw_entry_bytes(&store, 1);
        assert_eq!(raw.first(), Some(&b'{'));

        let mut reader = store.get_log_reader().await;
        assert_eq!(reader.try_get_log_entries(1..2).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn key_store_reads_previously_plaintext_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.redb");

        // First run: keyless, so the entry is written as plaintext.
        {
            let store = DurableLogStore::open(&path).unwrap();
            store.write_entries(vec![entry(1, 1)]).unwrap();
        }

        // Second run: the SAME store reopened with a key. The pre-existing
        // plaintext entry must still load, and new entries are encrypted.
        let mut store = DurableLogStore::open_with_key(&path, Some(test_key())).unwrap();
        store.write_entries(vec![entry(2, 2)]).unwrap();

        assert_eq!(raw_entry_bytes(&store, 1).first(), Some(&b'{'));
        assert_eq!(raw_entry_bytes(&store, 2).first(), Some(&ENCRYPTED_MARKER));

        let mut reader = store.get_log_reader().await;
        let entries = reader.try_get_log_entries(1..3).await.unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].log_id.index, 1);
        assert_eq!(entries[1].log_id.index, 2);
    }

    #[tokio::test]
    async fn encrypted_entry_without_key_errors_rather_than_vanishing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.redb");

        {
            let store = DurableLogStore::open_with_key(&path, Some(test_key())).unwrap();
            store.write_entries(vec![entry(1, 1)]).unwrap();
        }

        // Reopen with no key: the encrypted entry cannot be decoded. It must
        // surface as an error, never as a silently empty log — dropping
        // committed entries is the exact split-brain hazard the durable log
        // guards against (CP3).
        let mut store = DurableLogStore::open(&path).unwrap();
        let mut reader = store.get_log_reader().await;
        assert!(reader.try_get_log_entries(1..2).await.is_err());
    }

    /// What a power cut can leave of a store whose last commit grew the file.
    ///
    /// `before` and `after` are copies of the live file taken just before and
    /// just after that commit. The store stays open while they are taken, so
    /// each copy is what survives a cut at that moment: every commit fsynced,
    /// and the header marked as needing recovery because nothing closed it.
    struct GrowthCut {
        _dir: tempfile::TempDir,
        before: std::path::PathBuf,
        after: std::path::PathBuf,
        before_len: u64,
        after_len: u64,
    }

    /// Commit a vote and two entries, then one commit big enough to make redb
    /// grow the file, copying the live file on either side of the growth.
    async fn growth_cut() -> GrowthCut {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live.redb");
        let before = dir.path().join("before.redb");
        let after = dir.path().join("after.redb");

        let mut store = DurableLogStore::open(&live).unwrap();
        store.save_vote(&Vote::new(3, 42)).await.unwrap();
        store.write_entries(vec![entry(1, 1), entry(1, 2)]).unwrap();
        std::fs::copy(&live, &before).unwrap();
        let before_len = std::fs::metadata(&live).unwrap().len();

        store.put_meta("ballast", &vec![0xA5; 8 << 20]).unwrap();
        std::fs::copy(&live, &after).unwrap();
        let after_len = std::fs::metadata(&live).unwrap().len();
        assert!(
            after_len > before_len,
            "the ballast commit must grow the file ({before_len} -> {after_len})"
        );
        GrowthCut {
            _dir: dir,
            before,
            after,
            before_len,
            after_len,
        }
    }

    fn set_file_len(path: &Path, len: u64) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(len)
            .unwrap();
    }

    #[tokio::test]
    async fn store_reopens_after_a_power_cut_while_redb_grew_the_file() {
        // #1024. redb 4 makes the longer file durable before any header can
        // name the larger layout, so a cut part way through a growing commit
        // leaves the old header over the longer file. The store must reopen
        // it with every earlier commit intact.
        let cut = growth_cut().await;
        set_file_len(&cut.before, cut.after_len);

        let mut store = DurableLogStore::open(&cut.before)
            .expect("a file cut while growing must reopen with its earlier commits");
        assert_eq!(store.read_vote().await.unwrap(), Some(Vote::new(3, 42)));
        let mut reader = store.get_log_reader().await;
        assert_eq!(reader.try_get_log_entries(1..3).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn store_open_errors_rather_than_panics_on_a_file_shorter_than_its_layout() {
        // #1024. redb 2.6.3 wrote the header naming the grown layout in the
        // same fsync that persisted the growth. On ext4 a cut between the
        // in-place header write and the journal commit of the new length left
        // the file shorter than its header's layout, and every open after
        // that panicked on an assertion, so Bun crash-looped. Such a file must
        // now give a typed error that the caller can report.
        let cut = growth_cut().await;
        set_file_len(&cut.after, cut.before_len);

        assert!(
            DurableLogStore::open(&cut.after).is_err(),
            "a store whose last commit lies past the end of the file must not open"
        );
    }
}
