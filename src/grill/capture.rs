//! Splitting captured workload output into lines with stable positions.
//!
//! A runtime that captures a stream to an append-only file reads it in
//! chunks and feeds them to a [`CaptureReader`], which hands back whole
//! lines. Each line carries the byte offset just past its newline, so the log
//! store can tell a line it already ingested from a new one. After an agent
//! restart a reader resumes at the offset the store checkpointed, rather
//! than reading the whole file again.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::ketchup::types::{
    CaptureFileIdentity, CaptureOffsets, CapturePosition, CapturedLine, LogStream,
};

/// The most a follower reads from a capture file in one step.
///
/// A follower that starts from byte 0 (a capture file the log store has no
/// checkpoint for, or one that was truncated) may face hours of output. Reading and splitting it in
/// bounded chunks, with an await between them, keeps that replay from
/// holding a runtime worker: on a two-vCPU node one long synchronous split
/// starved startup adoption for eleven minutes.
pub const CAPTURE_CHUNK_BYTES: usize = 64 * 1024;

/// The longest line a [`CaptureReader`] hands on, in bytes.
///
/// A workload that writes with no newline (a `\r` progress bar, a binary
/// dump) would otherwise make the reader buffer all of its output. A longer
/// line is cut to this many bytes, and the rest of it is skipped up to the
/// next newline.
pub const MAX_CAPTURED_LINE_BYTES: usize = 64 * 1024;

/// Appended to a line cut at [`MAX_CAPTURED_LINE_BYTES`], so a reader can
/// tell it from a line the workload ended there.
pub const CUT_LINE_MARKER: &str = " [line cut at 64 KiB]";

/// How many skipped bytes of a cut line a [`CaptureReader`] lets pass before
/// it reports them with a line of their own.
pub const SKIPPED_REPORT_BYTES: u64 = 1024 * 1024;

/// How often a follower looks for new output.
pub const FOLLOW_POLL: Duration = Duration::from_millis(200);

/// How long a follower carries on when it can't tell whether its source still
/// runs and the source has written nothing either (#1493).
///
/// A failed check says nothing about the workload, so a follower never stops
/// on one: an owner that's slow to answer on a busy node is the usual reason.
/// This limit only stops a follower outliving an instance whose records have
/// gone, which no check can answer for again. It's far longer than any stall
/// a loaded node has shown, and output resets it, so a workload that keeps
/// writing is never dropped.
pub const UNKNOWN_SOURCE_LIMIT: Duration = Duration::from_secs(600);

/// Tells a follower when it has gone [`UNKNOWN_SOURCE_LIMIT`] without news of
/// its source.
#[derive(Debug)]
pub struct SourceWatch {
    limit: Duration,
    unknown_since: Option<Instant>,
}

impl SourceWatch {
    /// A watch that gives up after `limit` without news.
    pub fn new(limit: Duration) -> Self {
        Self {
            limit,
            unknown_since: None,
        }
    }

    /// The source answered or wrote something, so it's still accounted for.
    pub fn confirm(&mut self) {
        self.unknown_since = None;
    }

    /// A check failed at `now`. True once checks have failed, with no news
    /// between them, for the whole limit.
    pub fn check_failed(&mut self, now: Instant) -> bool {
        let since = *self.unknown_since.get_or_insert(now);
        now.duration_since(since) >= self.limit
    }
}

/// Follow two capture files into `sender` until their source ends.
///
/// `running` says whether the source still runs. `Ok(false)` is positive
/// evidence that it has stopped: the follower reads what's left, hands on any
/// unfinished last line and returns. An error is only a failed check, so the
/// follower keeps reading. It stops on errors alone when the capture files
/// have gone, or after `limit` with no answer and no output.
///
/// This is the only thing that moves a running instance's lines into the log
/// store, and nothing starts another until the instance or Bun restarts, so
/// returning early silently freezes the instance's logs.
pub async fn follow_capture<Checked>(
    mut readers: [CaptureReader; 2],
    sender: mpsc::Sender<CapturedLine>,
    limit: Duration,
    mut running: impl FnMut() -> Checked,
) where
    Checked: Future<Output = io::Result<bool>>,
{
    let mut watch = SourceWatch::new(limit);
    let mut terminal = false;
    loop {
        // A capture with no checkpoint replays from byte 0. Bounded chunks,
        // each read behind an `.await`, keep that replay from holding a
        // runtime worker (it once starved startup adoption).
        let mut backlog = false;
        for reader in &mut readers {
            let Ok(bytes) = reader.read_chunk().await else {
                continue;
            };
            backlog |= bytes.len() == CAPTURE_CHUNK_BYTES;
            if !bytes.is_empty() {
                watch.confirm();
            }
            for line in reader.push(&bytes) {
                if sender.send(line).await.is_err() {
                    return;
                }
            }
        }
        if backlog {
            continue;
        }
        if terminal || sender.is_closed() {
            for reader in &mut readers {
                if let Some(line) = reader.finish() {
                    let _ = sender.send(line).await;
                }
            }
            return;
        }
        terminal = match running().await {
            Ok(still_running) => {
                watch.confirm();
                !still_running
            }
            Err(error) => {
                let lost = capture_gone(&readers).await || watch.check_failed(Instant::now());
                if lost {
                    let file = readers[0].file().map(Path::display);
                    crate::diag!(
                        "ketchup: no longer following {}: {error}",
                        file.map_or_else(|| "a capture".to_string(), |file| file.to_string())
                    );
                }
                lost
            }
        };
        if !terminal {
            tokio::time::sleep(FOLLOW_POLL).await;
        }
    }
}

/// Whether every file these readers follow has gone: the instance was cleaned
/// up, so no check will ever answer for it.
async fn capture_gone(readers: &[CaptureReader]) -> bool {
    for reader in readers {
        let Some(file) = reader.file() else {
            return false;
        };
        if tokio::fs::try_exists(file).await.unwrap_or(true) {
            return false;
        }
    }
    true
}

/// Whether the byte before `offset` in `path` is a newline, so `offset`
/// starts a line. A reclaimed prefix reads as zeros, which are not. A file
/// that can't be read answers yes: the reader then reads on as it always
/// did, rather than drop a line it can't prove is partial.
async fn follows_a_newline(path: &Path, offset: u64) -> bool {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let previous = async {
        let mut file = crate::off_runtime_drop::open(path).await?;
        file.seek(io::SeekFrom::Start(offset - 1)).await?;
        let mut byte = [0u8; 1];
        file.read_exact(&mut byte).await?;
        Ok::<u8, io::Error>(byte[0])
    };
    match previous.await {
        Ok(byte) => byte == b'\n',
        Err(_) => true,
    }
}

/// Read at most [`CAPTURE_CHUNK_BYTES`] of `path`, starting at `offset`.
///
/// A missing file, or an offset at or past its end, reads as empty. A chunk
/// of exactly [`CAPTURE_CHUNK_BYTES`] means more may be waiting.
pub async fn read_capture_chunk(path: &Path, offset: u64) -> io::Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = match crate::off_runtime_drop::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    file.seek(io::SeekFrom::Start(offset)).await?;
    let mut chunk = Vec::with_capacity(CAPTURE_CHUNK_BYTES);
    file.take(CAPTURE_CHUNK_BYTES as u64)
        .read_to_end(&mut chunk)
        .await?;
    Ok(chunk)
}

/// How much of a capture file's end stays on disk after its ingested prefix
/// is reclaimed: the window a tail snapshot reads (#1418).
pub const RETAINED_CAPTURE_BYTES: u64 = 1024 * 1024;

/// Free the disk blocks holding the start of a capture file the log store
/// has already ingested, keeping the file's length and identity (#1418).
///
/// A capture file is append-only and the workload holds it open for as long
/// as it runs, so it can't be rotated without losing lines or moving every
/// offset the store has checkpointed. Punching a hole instead hands the
/// blocks back to the filesystem while the file keeps its length: offsets
/// still name the same lines, and the writer's `O_APPEND` writes carry on at
/// the end. The last [`RETAINED_CAPTURE_BYTES`] stay for tail snapshots, and
/// neither the byte before `ingested_through` nor anything after it is ever
/// touched, so a resume can still see whether its checkpoint starts a line.
///
/// Returns where the reclaimed prefix ends; everything before it reads as
/// zeros. Nothing is freed when `path` has gone or is no longer the file
/// `identity` names. A filesystem that can't punch holes reports
/// [`io::ErrorKind::Unsupported`].
pub fn reclaim_ingested(
    path: &Path,
    identity: CaptureFileIdentity,
    ingested_through: u64,
) -> io::Result<u64> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = match std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if CaptureFileIdentity::of(&metadata) != identity {
        return Ok(0);
    }
    let block = metadata.blksize().max(1);
    // Stop short of `ingested_through` itself: the byte before a checkpoint
    // must stay real data, because a resume reads it to tell a line start
    // from mid-line, and a zero there would drop a whole line.
    let end = ingested_through
        .saturating_sub(1)
        .min(metadata.len().saturating_sub(RETAINED_CAPTURE_BYTES));
    let end = end - end % block;
    let start = data_start(&file, 0)?;
    let start = start - start % block;
    if start < end {
        punch_hole(&file, start, end - start)?;
    }
    Ok(end.max(start))
}

/// Where the first byte of data at or after `offset` lives: past any hole
/// [`reclaim_ingested`] punched. A file with no data there (or a filesystem
/// that can't say) answers `offset`.
fn data_start(file: &impl std::os::fd::AsFd, offset: u64) -> io::Result<u64> {
    use nix::unistd::{Whence, lseek};
    let Ok(signed) = i64::try_from(offset) else {
        return Ok(offset);
    };
    match lseek(file, signed, Whence::SeekData) {
        Ok(found) => Ok(u64::try_from(found).unwrap_or(offset)),
        // ENXIO: no data at or after `offset`, which is past the end.
        Err(nix::errno::Errno::ENXIO | nix::errno::Errno::EINVAL) => Ok(offset),
        Err(errno) => Err(errno.into()),
    }
}

#[cfg(target_os = "linux")]
fn punch_hole(file: &std::fs::File, offset: u64, length: u64) -> io::Result<()> {
    use nix::fcntl::{FallocateFlags, fallocate};
    let (Ok(offset), Ok(length)) = (i64::try_from(offset), i64::try_from(length)) else {
        return Ok(());
    };
    fallocate(
        file,
        FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE,
        offset,
        length,
    )
    .map_err(|errno| match errno {
        nix::errno::Errno::EOPNOTSUPP => io::Error::from(io::ErrorKind::Unsupported),
        errno => errno.into(),
    })
}

#[cfg(target_os = "macos")]
fn punch_hole(file: &std::fs::File, offset: u64, length: u64) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let (Ok(offset), Ok(length)) = (i64::try_from(offset), i64::try_from(length)) else {
        return Ok(());
    };
    let hole = nix::libc::fpunchhole_t {
        fp_flags: 0,
        reserved: 0,
        fp_offset: offset,
        fp_length: length,
    };
    // SAFETY: `file` is an open descriptor for the call's duration, and
    // F_PUNCHHOLE reads one `fpunchhole_t`, which `hole` is and outlives the
    // call. The kernel does not keep the pointer.
    let result = unsafe { nix::libc::fcntl(file.as_raw_fd(), nix::libc::F_PUNCHHOLE, &hole) };
    if result == -1 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(nix::libc::ENOTSUP) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn punch_hole(_file: &std::fs::File, _offset: u64, _length: u64) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Open a capture file and read its metadata, or `None` when it has gone.
/// Blocking: call it from a blocking worker.
fn open_capture(path: &Path) -> io::Result<Option<(std::fs::File, std::fs::Metadata)>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    Ok(Some((file, metadata)))
}

/// Read at most [`CAPTURE_CHUNK_BYTES`] of an open capture file from
/// `offset`, or from past a reclaimed prefix if `offset` is inside one
/// (#1418): a store that lost its checkpoint reads from byte 0, and would
/// otherwise hand on zeros. Returns where the read started, and the bytes.
/// Blocking: call it from a blocking worker.
fn read_capture_from(mut file: std::fs::File, offset: u64) -> io::Result<(u64, Vec<u8>)> {
    use std::io::{Read, Seek};
    let start = data_start(&file, offset)?;
    file.seek(io::SeekFrom::Start(start))?;
    let mut chunk = Vec::with_capacity(CAPTURE_CHUNK_BYTES);
    file.take(CAPTURE_CHUNK_BYTES as u64)
        .read_to_end(&mut chunk)?;
    Ok((start, chunk))
}

/// Read a whole capture file, minus any prefix [`reclaim_ingested`] freed.
///
/// The line the reclaimed prefix ends in may have lost its start, so the
/// answer begins after its newline. The store already holds every line
/// in that range.
pub fn read_retained(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::{Read, Seek};
    let mut file = std::fs::File::open(path)?;
    let start = data_start(&file, 0)?;
    file.seek(io::SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if start > 0 {
        let cut = bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |newline| newline + 1);
        bytes.drain(..cut);
    }
    Ok(bytes)
}

/// A bounded tail and the exact complete-line positions from the same snapshot.
/// Resume after these positions so a live follower never duplicates the tail.
#[derive(Default)]
pub(crate) struct TailSnapshot {
    pub text: String,
    pub offsets: CaptureOffsets,
}

impl TailSnapshot {
    pub fn add(
        &mut self,
        path: PathBuf,
        bytes: &[u8],
        start: u64,
        identity: Option<CaptureFileIdentity>,
    ) {
        let complete = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |at| at + 1);
        let first = if start == 0 {
            0
        } else {
            bytes
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(complete, |at| at + 1)
        };
        self.text
            .push_str(&String::from_utf8_lossy(&bytes[first..complete]));
        self.offsets.0.insert(path.clone(), start + complete as u64);
        if let Some(identity) = identity {
            self.offsets.1.insert(path, identity);
        }
    }
    pub async fn files(stem: &Path) -> Self {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let mut snapshot = Self::default();
        for suffix in ["stdout", "stderr"] {
            let path = stem.with_extension(suffix);
            let Ok(mut file) = crate::off_runtime_drop::open(&path).await else {
                continue;
            };
            let Ok(meta) = file.metadata().await else {
                continue;
            };
            let start = meta.len().saturating_sub(RETAINED_CAPTURE_BYTES);
            if file.seek(io::SeekFrom::Start(start)).await.is_err() {
                continue;
            }
            let mut bytes = Vec::new();
            if file
                .take(meta.len() - start)
                .read_to_end(&mut bytes)
                .await
                .is_ok()
            {
                snapshot.add(path, &bytes, start, Some(CaptureFileIdentity::of(&meta)));
            }
        }
        snapshot
    }
}

/// Turns chunks of one captured stream into [`CapturedLine`]s.
#[derive(Debug)]
pub struct CaptureReader {
    stream: LogStream,
    /// The capture file, when the stream is file-backed.
    file: Option<PathBuf>,
    /// Bytes handed back as complete lines so far.
    consumed: u64,
    /// Bytes read past the last newline, waiting for the rest of their line.
    partial: Vec<u8>,
    /// Dropping bytes up to the next newline: the read skipped a reclaimed
    /// prefix, so the line in progress lost its start.
    discarding: bool,
    /// Bytes skipped while `discarding` that no line's position covers yet.
    skipped_unreported: u64,
    identity: Option<CaptureFileIdentity>,
    #[cfg(test)]
    read_test_gate: Option<std::sync::Arc<CaptureReadGate>>,
    /// How long the blocking part of a read stalls, standing in for a
    /// `SEEK_DATA` lseek under writeback (#1857).
    #[cfg(test)]
    blocking_stall: Option<std::time::Duration>,
}

impl CaptureReader {
    /// A reader for `stream`, positioned at the start of `file` (or of an
    /// in-memory buffer when `file` is `None`).
    pub fn new(stream: LogStream, file: Option<PathBuf>) -> Self {
        Self {
            stream,
            file,
            consumed: 0,
            partial: Vec::new(),
            discarding: false,
            skipped_unreported: 0,
            identity: None,
            #[cfg(test)]
            read_test_gate: None,
            #[cfg(test)]
            blocking_stall: None,
        }
    }

    /// Resume an in-memory stream at a snapshot position. No file checkpoint
    /// or persistent identity is implied by this process-local byte offset.
    pub(crate) fn memory_at(stream: LogStream, offset: u64) -> Self {
        let mut reader = Self::new(stream, None);
        reader.consumed = offset;
        reader
    }

    /// A reader for the capture `file` of `stream`, positioned where the log
    /// store's checkpoint says it stopped.
    ///
    /// Falls back to byte 0 when the store holds nothing from `file`, or when
    /// the file is now shorter than the checkpointed offset: it was truncated
    /// (or replaced), so the offset no longer names a line in it. Resume also
    /// checks the offset's identity, and read_chunk checks the opened descriptor
    /// again so replacement after checkpoint loading cannot inherit that offset.
    ///
    /// An offset that doesn't follow a newline is inside a line: a
    /// `[skipped …]` line checkpoints one partway through a cut line. The
    /// reader then skips to the next newline, as it would have without the
    /// restart, rather than hand the rest on as if a line began there.
    pub async fn resume(stream: LogStream, file: PathBuf, offsets: &CaptureOffsets) -> Self {
        let metadata = tokio::fs::metadata(&file).await.ok();
        let identity = metadata.as_ref().map(CaptureFileIdentity::of);
        let consumed = offsets
            .get(&file)
            .filter(|offset| {
                metadata.as_ref().is_some_and(|meta| *offset <= meta.len())
                    && identity.is_some()
                    && offsets.identity(&file) == identity
            })
            .unwrap_or(0);
        let discarding = consumed > 0 && !follows_a_newline(&file, consumed).await;
        Self {
            stream,
            file: Some(file),
            consumed,
            partial: Vec::new(),
            discarding,
            skipped_unreported: 0,
            identity,
            #[cfg(test)]
            read_test_gate: None,
            #[cfg(test)]
            blocking_stall: None,
        }
    }

    /// Read bounded bytes and their identity from one opened descriptor.
    ///
    /// No reader state changes until every await has completed. Cancellation
    /// cannot discard a partial line or bind it to an unrelated replacement.
    ///
    /// The file calls run on a blocking worker, together. They block in the
    /// kernel: under writeback a `SEEK_DATA` lseek waits for the inode lock
    /// for as long as the appender's journal wait, and made inline it held a
    /// runtime worker that long, stranding whatever task was queued on it,
    /// the agent loop included (#1857).
    pub async fn read_chunk(&mut self) -> io::Result<Vec<u8>> {
        let Some(path) = self.file.clone() else {
            return Ok(Vec::new());
        };
        let opened = tokio::task::spawn_blocking(move || open_capture(&path))
            .await
            .map_err(io::Error::other)??;
        let Some((file, metadata)) = opened else {
            return Ok(Vec::new());
        };
        let identity = CaptureFileIdentity::of(&metadata);
        let replaced = self.identity.is_some_and(|old| old != identity);
        let reset = replaced || metadata.len() < self.read_offset();
        let offset = if reset { 0 } else { self.read_offset() };
        #[cfg(test)]
        if let Some(gate) = &self.read_test_gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        #[cfg(test)]
        let stall = self.blocking_stall;
        let (start, chunk) = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(stall) = stall {
                std::thread::sleep(stall);
            }
            read_capture_from(file, offset)
        })
        .await
        .map_err(io::Error::other)??;
        if reset {
            self.consumed = 0;
            self.partial.clear();
            self.discarding = false;
            self.skipped_unreported = 0;
        }
        if start > offset {
            self.consumed = start;
            self.partial.clear();
            self.discarding = true;
            self.skipped_unreported = 0;
        }
        self.identity = Some(identity);
        Ok(chunk)
    }

    /// The capture file this reader follows, if any.
    pub fn file(&self) -> Option<&std::path::Path> {
        self.file.as_deref()
    }

    /// Where the next chunk starts: everything already fed in.
    pub fn read_offset(&self) -> u64 {
        self.consumed + self.partial.len() as u64
    }

    /// Feed the next chunk and take the lines it completes.
    ///
    /// Offsets count raw bytes, so a line with invalid UTF-8 (replaced when
    /// the line becomes a `String`) doesn't shift the positions after it.
    ///
    /// A line longer than [`MAX_CAPTURED_LINE_BYTES`] comes out cut to that
    /// length, and the bytes past the cut are counted as consumed but never
    /// held, so the reader buffers at most that much between calls. Every
    /// [`SKIPPED_REPORT_BYTES`] of them it hands on a `[skipped N more bytes
    /// of a cut line]` line, so the capture offset follows them. A cut line
    /// is at most [`MAX_CAPTURED_LINE_BYTES`] of the line plus
    /// [`CUT_LINE_MARKER`].
    ///
    /// The cost is linear in the bytes fed in: bytes already waiting hold no
    /// newline, so only the new ones are searched, and each new byte is
    /// copied at most once.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<CapturedLine> {
        let mut lines = Vec::new();
        let mut rest = bytes;
        loop {
            if self.discarding {
                let Some(newline) = rest.iter().position(|byte| *byte == b'\n') else {
                    self.consumed += rest.len() as u64;
                    self.skipped_unreported += rest.len() as u64;
                    if self.skipped_unreported >= SKIPPED_REPORT_BYTES {
                        lines.push(self.skipped_line());
                    }
                    return lines;
                };
                self.consumed += newline as u64 + 1;
                // The next line's position covers these bytes; until it
                // comes, at most SKIPPED_REPORT_BYTES wait unreported.
                self.skipped_unreported = 0;
                self.discarding = false;
                rest = &rest[newline + 1..];
            }
            let room = MAX_CAPTURED_LINE_BYTES.saturating_sub(self.partial.len());
            let Some(newline) = rest.iter().position(|byte| *byte == b'\n') else {
                if rest.len() <= room {
                    self.partial.extend_from_slice(rest);
                    return lines;
                }
                // Over the cap with no newline in sight: hand on the prefix
                // and skip the rest of the line, here and in later chunks.
                self.partial.extend_from_slice(&rest[..room]);
                lines.push(self.take_line(rest.len() - room, Some(rest[room])));
                self.discarding = true;
                return lines;
            };
            let kept = newline.min(room);
            self.partial.extend_from_slice(&rest[..kept]);
            let cut = (kept < newline).then(|| rest[kept]);
            lines.push(self.take_line(newline - kept + 1, cut));
            rest = &rest[newline + 1..];
        }
    }

    /// Hand on the buffered line, counting `skipped` more bytes of it (the
    /// part past the cap, and its newline) as consumed.
    ///
    /// `cut_before` is the first byte left out when the line was cut at the
    /// cap, `None` when the line is whole. A cut line ends at the last whole
    /// UTF-8 character before the cap and carries [`CUT_LINE_MARKER`].
    fn take_line(&mut self, skipped: usize, cut_before: Option<u8>) -> CapturedLine {
        self.consumed += (self.partial.len() + skipped) as u64;
        let Some(next) = cut_before else {
            let line = self.line(&self.partial);
            self.partial.clear();
            return line;
        };
        let end = character_boundary(&self.partial, next);
        let mut line = self.line(&self.partial[..end]);
        line.line.push_str(CUT_LINE_MARKER);
        self.partial.clear();
        line
    }

    /// Report the bytes skipped since the last line, as a line of their own.
    ///
    /// The log store only moves a capture's ingested offset, and so only
    /// reclaims its bytes, on a line with a position. Skipped bytes have no
    /// line, so without this a stream that never ends its line would keep
    /// its whole capture on disk.
    fn skipped_line(&mut self) -> CapturedLine {
        let skipped = std::mem::take(&mut self.skipped_unreported);
        self.line(format!("[skipped {skipped} more bytes of a cut line]").as_bytes())
    }

    /// Take a trailing line that never got its newline, once the stream has
    /// ended.
    pub fn finish(&mut self) -> Option<CapturedLine> {
        if self.partial.is_empty() {
            return None;
        }
        let raw = std::mem::take(&mut self.partial);
        self.consumed += raw.len() as u64;
        Some(self.line(&raw))
    }

    fn line(&self, raw: &[u8]) -> CapturedLine {
        CapturedLine {
            stream: self.stream,
            line: String::from_utf8_lossy(raw).into_owned(),
            position: self.file.as_ref().map(|file| CapturePosition {
                file: file.clone(),
                end_offset: self.consumed,
                identity: self.identity,
            }),
        }
    }
}

/// Where to cut `kept` so the cut doesn't split a UTF-8 character, given
/// `next`, the first byte left out. A continuation byte (`0b10xxxxxx`) there
/// means the character started inside `kept`, so the cut moves back to that
/// character's first byte. A character is at most four bytes, so this looks
/// back at most three. Bytes that aren't UTF-8 at all are cut where they
/// fall.
fn character_boundary(kept: &[u8], next: u8) -> usize {
    let is_continuation = |byte: u8| byte & 0b1100_0000 == 0b1000_0000;
    let mut end = kept.len();
    let mut following = next;
    while is_continuation(following) && end > 0 && kept.len() - end < 3 {
        end -= 1;
        following = kept[end];
    }
    if is_continuation(following) {
        kept.len()
    } else {
        end
    }
}

#[cfg(test)]
#[derive(Debug, Default)]
struct CaptureReadGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stdout_and_stderr(dir: &Path) -> [CaptureReader; 2] {
        [
            CaptureReader::new(LogStream::Stdout, Some(dir.join("web.stdout"))),
            CaptureReader::new(LogStream::Stderr, Some(dir.join("web.stderr"))),
        ]
    }

    fn append(path: &Path, bytes: &[u8]) {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    async fn next_line(lines: &mut mpsc::Receiver<CapturedLine>) -> Option<String> {
        tokio::time::timeout(Duration::from_secs(5), lines.recv())
            .await
            .expect("the follower went quiet")
            .map(|captured| captured.line)
    }

    fn timed_out() -> io::Error {
        io::Error::new(io::ErrorKind::TimedOut, "process owner request timed out")
    }

    /// #1493: a check that fails says nothing about the workload, so lines
    /// written after it must still arrive.
    #[tokio::test]
    async fn a_failed_check_does_not_end_the_follow() {
        let tmp = tempfile::tempdir().unwrap();
        let stdout = tmp.path().join("web.stdout");
        append(&stdout, b"before\n");
        let (sender, mut lines) = mpsc::channel(8);
        let mut checks = 0;
        let follow = follow_capture(
            stdout_and_stderr(tmp.path()),
            sender,
            UNKNOWN_SOURCE_LIMIT,
            || {
                checks += 1;
                let check = checks;
                let stdout = stdout.clone();
                async move {
                    match check {
                        1 => Err(timed_out()),
                        2 => {
                            append(&stdout, b"after\n");
                            Ok(true)
                        }
                        _ => Ok(false),
                    }
                }
            },
        );
        let reader = async {
            assert_eq!(next_line(&mut lines).await.as_deref(), Some("before"));
            assert_eq!(next_line(&mut lines).await.as_deref(), Some("after"));
            assert_eq!(next_line(&mut lines).await, None);
        };
        tokio::join!(follow, reader);
    }

    /// Positive evidence ends the follow, after what's left is read, the
    /// unfinished last line included.
    #[tokio::test]
    async fn a_stopped_source_ends_the_follow_with_its_last_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let stdout = tmp.path().join("web.stdout");
        append(&stdout, b"one\n");
        let (sender, mut lines) = mpsc::channel(8);
        let follow = follow_capture(
            stdout_and_stderr(tmp.path()),
            sender,
            UNKNOWN_SOURCE_LIMIT,
            || {
                let stdout = stdout.clone();
                async move {
                    append(&stdout, b"two\nunfinished");
                    Ok(false)
                }
            },
        );
        let reader = async {
            assert_eq!(next_line(&mut lines).await.as_deref(), Some("one"));
            assert_eq!(next_line(&mut lines).await.as_deref(), Some("two"));
            assert_eq!(next_line(&mut lines).await.as_deref(), Some("unfinished"));
            assert_eq!(next_line(&mut lines).await, None);
        };
        tokio::join!(follow, reader);
    }

    /// An instance cleaned up under the follower takes its records and its
    /// capture files with it. Nothing will ever answer, so waiting out the
    /// limit would keep a dead task polling for ten minutes.
    #[tokio::test]
    async fn checks_failing_with_the_capture_files_gone_end_the_follow_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (sender, _lines) = mpsc::channel(8);
        tokio::time::timeout(
            Duration::from_secs(5),
            follow_capture(
                stdout_and_stderr(tmp.path()),
                sender,
                UNKNOWN_SOURCE_LIMIT,
                || async { Err(timed_out()) },
            ),
        )
        .await
        .expect("the follower outlived its capture files");
    }

    #[tokio::test]
    async fn checks_that_keep_failing_with_no_output_end_the_follow_at_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        append(&tmp.path().join("web.stdout"), b"");
        let (sender, _lines) = mpsc::channel(8);
        tokio::time::timeout(
            Duration::from_secs(5),
            follow_capture(
                stdout_and_stderr(tmp.path()),
                sender,
                Duration::from_millis(300),
                || async { Err(timed_out()) },
            ),
        )
        .await
        .expect("the follower outlived the limit");
    }

    /// An owner that stays broken must not cost a workload still writing its
    /// logs: output is news of the source, whatever the checks say.
    #[tokio::test]
    async fn output_keeps_a_follow_going_past_the_limit_while_checks_fail() {
        let tmp = tempfile::tempdir().unwrap();
        let stdout = tmp.path().join("web.stdout");
        append(&stdout, b"");
        let (sender, mut lines) = mpsc::channel(8);
        let limit = FOLLOW_POLL / 2;
        let mut checks = 0;
        let follow = follow_capture(stdout_and_stderr(tmp.path()), sender, limit, || {
            checks += 1;
            let check = checks;
            let stdout = stdout.clone();
            async move {
                if check <= 4 {
                    append(&stdout, format!("line {check}\n").as_bytes());
                }
                Err(timed_out())
            }
        });
        let reader = async {
            for check in 1..=4 {
                let expected = format!("line {check}");
                assert_eq!(next_line(&mut lines).await, Some(expected));
            }
            assert_eq!(next_line(&mut lines).await, None);
        };
        tokio::join!(follow, reader);
    }

    #[test]
    fn a_watch_gives_up_only_after_the_limit_without_news() {
        let start = Instant::now();
        let limit = Duration::from_secs(600);
        let mut watch = SourceWatch::new(limit);
        assert!(!watch.check_failed(start));
        assert!(!watch.check_failed(start + limit - Duration::from_secs(1)));
        watch.confirm();
        assert!(!watch.check_failed(start + limit));
        assert!(watch.check_failed(start + limit + limit));
    }

    fn file_reader() -> CaptureReader {
        CaptureReader::new(LogStream::Stdout, Some(PathBuf::from("/logs/web.stdout")))
    }

    fn ends(lines: &[CapturedLine]) -> Vec<u64> {
        lines
            .iter()
            .map(|line| line.position.as_ref().unwrap().end_offset)
            .collect()
    }

    #[test]
    fn each_line_ends_just_past_its_newline() {
        let mut reader = file_reader();
        let lines = reader.push(b"ACK 1\nACK 2\n");
        assert_eq!(lines[0].line, "ACK 1");
        assert_eq!(lines[1].line, "ACK 2");
        assert_eq!(ends(&lines), vec![6, 12]);
        assert_eq!(lines[0].stream, LogStream::Stdout);
    }

    #[test]
    fn a_line_split_across_chunks_arrives_once_whole() {
        let mut reader = file_reader();
        assert!(reader.push(b"ACK 1").is_empty());
        assert_eq!(reader.read_offset(), 5);
        let lines = reader.push(b"0\nACK");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].line, "ACK 10");
        assert_eq!(ends(&lines), vec![7]);
        assert_eq!(reader.read_offset(), 10);
    }

    #[test]
    fn invalid_utf8_does_not_shift_later_offsets() {
        let mut reader = file_reader();
        let lines = reader.push(b"\xff\xfe\nok\n");
        assert_eq!(lines[0].line, "\u{fffd}\u{fffd}");
        assert_eq!(ends(&lines), vec![3, 6]);
    }

    #[test]
    fn finish_returns_an_unterminated_last_line() {
        let mut reader = file_reader();
        reader.push(b"done\nhalf");
        let last = reader.finish().unwrap();
        assert_eq!(last.line, "half");
        assert_eq!(last.position.unwrap().end_offset, 9);
        assert!(reader.finish().is_none());
    }

    /// Splitting must cost time in proportion to the bytes fed in. The first
    /// version drained each line from the front of its buffer, moving the
    /// rest every time: a 56 MB replay of short lines took minutes of CPU.
    #[test]
    fn a_backlog_of_short_lines_splits_in_linear_time() {
        const LINES: usize = 512 * 1024;
        let backlog = "abcdefg\n".repeat(LINES);
        let mut reader = file_reader();
        let started = std::time::Instant::now();
        let lines = reader.push(backlog.as_bytes());
        let elapsed = started.elapsed();
        assert_eq!(lines.len(), LINES);
        assert_eq!(ends(&lines[LINES - 1..]), vec![backlog.len() as u64]);
        assert_eq!(reader.read_offset(), backlog.len() as u64);
        // The quadratic version took minutes; 30 s leaves a debug build on a
        // busy host room and still fails it (#2955).
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "splitting {LINES} lines took {elapsed:?}"
        );
    }

    /// Output that never ends a line must not grow the reader without bound.
    /// The line in progress is kept to its first `MAX_CAPTURED_LINE_BYTES`,
    /// and the rest is skipped up to the next newline.
    #[test]
    fn a_stream_with_no_newline_stays_within_the_line_cap() {
        const STREAM: usize = 100 * 1024 * 1024;
        let chunk = vec![b'x'; CAPTURE_CHUNK_BYTES];
        let mut reader = file_reader();
        let mut lines = Vec::new();
        for _ in 0..STREAM / CAPTURE_CHUNK_BYTES {
            lines.extend(reader.push(&chunk));
            assert!(
                reader.partial.len() <= MAX_CAPTURED_LINE_BYTES,
                "{} bytes buffered",
                reader.partial.len()
            );
        }
        assert_eq!(
            lines[0].line,
            format!("{}{CUT_LINE_MARKER}", "x".repeat(MAX_CAPTURED_LINE_BYTES))
        );
        // Every byte is accounted for, so the capture offset keeps moving.
        assert_eq!(reader.read_offset(), STREAM as u64);
        // The skipped bytes are reported as they go, so the log store's
        // offset follows them instead of stopping at the cut.
        for skipped in &lines[1..] {
            assert!(skipped.line.starts_with("[skipped "), "{}", skipped.line);
        }
        let reported = ends(&lines[lines.len() - 1..])[0];
        assert!(
            reported + SKIPPED_REPORT_BYTES >= STREAM as u64,
            "skipped bytes reported only up to {reported}"
        );

        // The next newline ends the skipped line; the one after it is whole.
        let lines = reader.push(b"tail\nnext\n");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].line, "next");
        assert_eq!(ends(&lines), vec![STREAM as u64 + 10]);
    }

    /// A capture that never ends a line must still be reclaimed: the store
    /// only frees bytes up to the offset it has ingested, and skipped bytes
    /// produce no line of their own.
    #[tokio::test]
    async fn a_capture_with_no_newline_is_reclaimed_once_flushed() {
        use std::os::unix::fs::MetadataExt;
        let logs = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = captures.path().join("progress.stdout");
        let length: u64 = 8 * 1024 * 1024;
        std::fs::write(&file, vec![b'#'; length as usize]).unwrap();
        let allocated = || std::fs::metadata(&file).unwrap().blocks() * 512;
        let mut store = crate::ketchup::log_store::LogStore::new(logs.path().to_path_buf());
        let mut reader = CaptureReader::new(LogStream::Stdout, Some(file.clone()));
        loop {
            let bytes = reader.read_chunk().await.unwrap();
            if bytes.is_empty() {
                break;
            }
            for line in reader.push(&bytes) {
                store.ingest_at(
                    100,
                    &crate::ketchup::types::LogRecord {
                        app: "progress".into(),
                        namespace: "default".into(),
                        instance: "progress-0".into(),
                        stream: line.stream,
                        line: line.line,
                        position: line.position,
                    },
                );
            }
        }
        store.flush().await.unwrap();

        let ingested = store.capture_offsets().0[&file];
        assert!(
            ingested + SKIPPED_REPORT_BYTES >= length,
            "the store ingested only {ingested} of {length} bytes"
        );
        assert!(
            allocated() <= RETAINED_CAPTURE_BYTES + SKIPPED_REPORT_BYTES + 256 * 1024,
            "{} bytes of the capture are still allocated",
            allocated()
        );
    }

    #[test]
    fn a_line_at_the_cap_is_kept_whole_and_a_longer_one_is_cut() {
        let mut reader = file_reader();
        let mut exact = vec![b'a'; MAX_CAPTURED_LINE_BYTES];
        exact.push(b'\n');
        let lines = reader.push(&exact);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].line.len(), MAX_CAPTURED_LINE_BYTES);

        let mut long = vec![b'b'; MAX_CAPTURED_LINE_BYTES + 10];
        long.extend_from_slice(b"\nok\n");
        let lines = reader.push(&long);
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0].line,
            format!("{}{CUT_LINE_MARKER}", "b".repeat(MAX_CAPTURED_LINE_BYTES))
        );
        assert_eq!(lines[1].line, "ok");
        assert_eq!(reader.read_offset(), (exact.len() + long.len()) as u64);
    }

    /// A cut never splits a multi-byte character: the line would end in a
    /// replacement character instead of the text the workload wrote.
    #[test]
    fn a_line_is_cut_at_a_character_boundary() {
        // One ASCII byte, then two-byte characters, so byte
        // MAX_CAPTURED_LINE_BYTES falls in the middle of an "é".
        let text = format!("x{}", "é".repeat(MAX_CAPTURED_LINE_BYTES));
        let mut reader = file_reader();
        let mut lines = reader.push(text.as_bytes());
        lines.extend(reader.push(b"\n"));
        assert_eq!(lines.len(), 1);
        let kept = lines[0].line.strip_suffix(CUT_LINE_MARKER).unwrap();
        assert_eq!(kept.len(), MAX_CAPTURED_LINE_BYTES - 1);
        assert!(text.starts_with(kept));
        assert!(!kept.contains('\u{fffd}'));
    }

    #[tokio::test]
    async fn capture_chunks_tail_appends() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("output.log");

        // Missing file reads as empty, not an error.
        assert!(read_capture_chunk(&path, 0).await.unwrap().is_empty());

        std::fs::write(&path, b"line one\n").unwrap();
        let first = read_capture_chunk(&path, 0).await.unwrap();
        assert_eq!(first, b"line one\n");

        // Reading from the end yields nothing until more is appended.
        let offset = first.len() as u64;
        assert!(read_capture_chunk(&path, offset).await.unwrap().is_empty());

        std::fs::write(&path, b"line one\nline two\n").unwrap();
        let second = read_capture_chunk(&path, offset).await.unwrap();
        assert_eq!(second, b"line two\n");
    }

    #[tokio::test]
    async fn a_long_capture_is_read_in_bounded_chunks() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("output.log");
        let contents: Vec<u8> = (0..CAPTURE_CHUNK_BYTES * 2 + 10)
            .map(|index| (index % 251) as u8)
            .collect();
        std::fs::write(&path, &contents).unwrap();

        let mut read = Vec::new();
        let mut sizes = Vec::new();
        loop {
            let chunk = read_capture_chunk(&path, read.len() as u64).await.unwrap();
            if chunk.is_empty() {
                break;
            }
            sizes.push(chunk.len());
            read.extend(chunk);
        }
        assert_eq!(sizes, vec![CAPTURE_CHUNK_BYTES, CAPTURE_CHUNK_BYTES, 10]);
        assert_eq!(read, contents);
    }

    /// #308: a restarted forwarder starts where the store's checkpoint
    /// stopped, so the lines before it are never read again.
    #[tokio::test]
    async fn resume_starts_at_the_checkpointed_offset() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("web.stdout");
        std::fs::write(&path, b"one\ntwo\nthree\n").unwrap();
        let offsets = CaptureOffsets(
            [(path.clone(), 8)].into_iter().collect(),
            [(
                path.clone(),
                CaptureFileIdentity::of(&std::fs::metadata(&path).unwrap()),
            )]
            .into_iter()
            .collect(),
        );

        let mut reader = CaptureReader::resume(LogStream::Stdout, path.clone(), &offsets).await;
        assert_eq!(reader.read_offset(), 8);
        let chunk = read_capture_chunk(&path, reader.read_offset())
            .await
            .unwrap();
        let lines = reader.push(&chunk);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].line, "three");
        assert_eq!(ends(&lines), vec![14]);
    }

    /// A `[skipped …]` line checkpoints an offset in the middle of a cut
    /// line. A Bun restart that resumes there must go on skipping that line,
    /// not hand its rest on as if a new line began.
    #[tokio::test]
    async fn resume_inside_a_skipped_line_keeps_skipping_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("web.stdout");
        let mut contents = b"one\n".to_vec();
        contents.extend(std::iter::repeat_n(b'x', 1000));
        contents.extend_from_slice(b"\nnext\n");
        std::fs::write(&path, &contents).unwrap();
        let offsets = |offset: u64| {
            CaptureOffsets(
                [(path.clone(), offset)].into_iter().collect(),
                [(
                    path.clone(),
                    CaptureFileIdentity::of(&std::fs::metadata(&path).unwrap()),
                )]
                .into_iter()
                .collect(),
            )
        };

        // Mid-line: the byte before the offset is an 'x'.
        let mut reader =
            CaptureReader::resume(LogStream::Stdout, path.clone(), &offsets(500)).await;
        let chunk = read_capture_chunk(&path, reader.read_offset())
            .await
            .unwrap();
        let lines = reader.push(&chunk);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].line, "next");

        // At a line start the reader reads normally.
        let mut reader = CaptureReader::resume(LogStream::Stdout, path.clone(), &offsets(4)).await;
        let chunk = read_capture_chunk(&path, reader.read_offset())
            .await
            .unwrap();
        let lines = reader.push(&chunk);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].line, "x".repeat(1000));
    }

    /// A reclaimed prefix reads as zeros, and a zero is no newline: an offset
    /// just past one is mid-line too.
    #[tokio::test]
    async fn resume_after_a_zeroed_byte_keeps_skipping() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("web.stdout");
        let mut contents = vec![0u8; 100];
        contents.extend_from_slice(b"rest\nnext\n");
        std::fs::write(&path, &contents).unwrap();
        let offsets = CaptureOffsets(
            [(path.clone(), 100)].into_iter().collect(),
            [(
                path.clone(),
                CaptureFileIdentity::of(&std::fs::metadata(&path).unwrap()),
            )]
            .into_iter()
            .collect(),
        );
        let mut reader = CaptureReader::resume(LogStream::Stdout, path.clone(), &offsets).await;
        let chunk = read_capture_chunk(&path, reader.read_offset())
            .await
            .unwrap();
        let lines = reader.push(&chunk);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].line, "next");
    }

    #[tokio::test]
    async fn resume_without_a_checkpoint_starts_at_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("web.stdout");
        std::fs::write(&path, b"one\n").unwrap();
        let reader =
            CaptureReader::resume(LogStream::Stdout, path, &CaptureOffsets::default()).await;
        assert_eq!(reader.read_offset(), 0);
    }

    /// A capture file shorter than its checkpoint was truncated: the offset
    /// no longer names a line in it, so everything in it is new.
    #[tokio::test]
    async fn resume_falls_back_to_zero_when_the_file_was_truncated() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("web.stdout");
        std::fs::write(&path, b"new\n").unwrap();
        let offsets = CaptureOffsets(
            [(path.clone(), 14)].into_iter().collect(),
            [(
                path.clone(),
                CaptureFileIdentity::of(&std::fs::metadata(&path).unwrap()),
            )]
            .into_iter()
            .collect(),
        );
        let reader = CaptureReader::resume(LogStream::Stdout, path.clone(), &offsets).await;
        assert_eq!(reader.read_offset(), 0);

        std::fs::remove_file(&path).unwrap();
        let reader = CaptureReader::resume(LogStream::Stdout, path, &offsets).await;
        assert_eq!(reader.read_offset(), 0);
    }

    #[test]
    fn in_memory_capture_has_no_position() {
        let mut reader = CaptureReader::new(LogStream::Stderr, None);
        let lines = reader.push(b"oops\n");
        assert_eq!(lines[0].stream, LogStream::Stderr);
        assert!(lines[0].position.is_none());
    }

    #[tokio::test]
    async fn capture_identity_is_observed_on_the_descriptor_that_supplied_the_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("writer.stdout");
        std::fs::write(&file, b"old-line\n").unwrap();
        let held_old_inode = std::fs::File::open(&file).unwrap();
        let old_identity = CaptureFileIdentity::of(&held_old_inode.metadata().unwrap());
        let mut reader =
            CaptureReader::resume(LogStream::Stdout, file.clone(), &CaptureOffsets::default())
                .await;
        let gate = std::sync::Arc::new(CaptureReadGate::default());
        reader.read_test_gate = Some(gate.clone());
        let read = tokio::spawn(async move {
            let bytes = reader.read_chunk().await.unwrap();
            reader.push(&bytes)
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), gate.entered.notified())
            .await
            .unwrap();
        let replacement = directory.path().join("replacement.stdout");
        std::fs::write(&replacement, b"new-line\n").unwrap();
        std::fs::rename(replacement, &file).unwrap();
        gate.release.notify_one();
        let lines = tokio::time::timeout(std::time::Duration::from_secs(10), read)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lines[0].line, "old-line");
        assert_eq!(
            lines[0].position.as_ref().unwrap().identity,
            Some(old_identity)
        );
        assert_ne!(
            old_identity,
            CaptureFileIdentity::of(&std::fs::metadata(file).unwrap())
        );
    }

    /// A capture read's file calls block in the kernel, and under writeback
    /// a `SEEK_DATA` lseek waits for the inode lock for as long as the
    /// appender's journal wait. Made inline, it held a runtime worker that
    /// long, and the agent loop's task was stranded on that worker past its
    /// turn deadline (#1857). On a one-thread runtime, a timer must still
    /// fire while a read is stalled.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stalled_capture_read_does_not_hold_the_runtime_thread() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("app.stdout");
        std::fs::write(&file, b"one\ntwo\n").unwrap();
        let mut reader = CaptureReader::new(LogStream::Stdout, Some(file));
        // Long enough that a timer a busy host fires late still beats it:
        // the verdict is the order, not how late the timer was (#2955).
        let stall = std::time::Duration::from_secs(3);
        reader.blocking_stall = Some(stall);
        let started = std::time::Instant::now();
        let read = reader.read_chunk();
        tokio::pin!(read);
        let timer = tokio::time::sleep(std::time::Duration::from_millis(20));
        tokio::pin!(timer);
        let mut timer_fired = None;
        let bytes = loop {
            tokio::select! {
                bytes = &mut read => break bytes.unwrap(),
                () = &mut timer, if timer_fired.is_none() => timer_fired = Some(started.elapsed()),
            }
        };
        let timer_fired = timer_fired.expect("the timer never fired before the read finished");
        assert!(
            timer_fired < stall,
            "a 20 ms timer fired after {timer_fired:?}: the read blocked the runtime thread"
        );
        assert_eq!(bytes, b"one\ntwo\n");
    }

    #[tokio::test]
    async fn canceling_a_capture_read_preserves_partial_bytes_and_identity_until_retry() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("writer.stdout");
        std::fs::write(&file, b"one\npartial").unwrap();
        let held_old_inode = std::fs::File::open(&file).unwrap();
        let mut reader =
            CaptureReader::resume(LogStream::Stdout, file.clone(), &CaptureOffsets::default())
                .await;
        let first = reader.read_chunk().await.unwrap();
        assert_eq!(reader.push(&first)[0].line, "one");
        let original_identity = reader.identity;
        let original_partial = reader.partial.clone();
        let original_offset = reader.read_offset();
        let reader = std::sync::Arc::new(tokio::sync::Mutex::new(reader));
        let gate = std::sync::Arc::new(CaptureReadGate::default());
        reader.lock().await.read_test_gate = Some(gate.clone());
        let replacement = directory.path().join("replacement.stdout");
        std::fs::write(&replacement, b"new-line\n").unwrap();
        std::fs::rename(replacement, &file).unwrap();
        let owned_reader = reader.clone();
        let reading = tokio::spawn(async move { owned_reader.lock().await.read_chunk().await });
        tokio::time::timeout(std::time::Duration::from_secs(10), gate.entered.notified())
            .await
            .unwrap();
        reading.abort();
        assert!(reading.await.unwrap_err().is_cancelled());
        let mut reader = reader.lock().await;
        assert_eq!(reader.identity, original_identity);
        assert_eq!(reader.partial, original_partial);
        assert_eq!(reader.read_offset(), original_offset);
        reader.read_test_gate = None;
        let bytes = reader.read_chunk().await.unwrap();
        let lines = reader.push(&bytes);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].line, "new-line");
        assert_eq!(lines[0].position.as_ref().unwrap().end_offset, 9);
        assert_eq!(
            lines[0].position.as_ref().unwrap().identity,
            Some(CaptureFileIdentity::of(&std::fs::metadata(&file).unwrap()))
        );
        drop(held_old_inode);
    }

    /// A capture of `lines` numbered lines, each 32 bytes with its newline.
    fn numbered_capture(path: &Path, lines: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(lines * 32);
        for index in 0..lines {
            bytes.extend_from_slice(format!("spam {index:09} quick brown fox.\n").as_bytes());
        }
        std::fs::write(path, &bytes).unwrap();
        bytes
    }

    fn allocated_bytes(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).unwrap().blocks() * 512
    }

    fn identity_of(path: &Path) -> CaptureFileIdentity {
        CaptureFileIdentity::of(&std::fs::metadata(path).unwrap())
    }

    /// #1418: a chatty app's capture file grew by its whole output for as
    /// long as it ran. Once the store holds the lines, their blocks go back
    /// to the filesystem, while the length (and so every offset) stays.
    #[test]
    fn reclaiming_frees_ingested_bytes_but_keeps_the_length_and_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("spammer.stdout");
        let contents = numbered_capture(&path, 256 * 1024);
        let identity = identity_of(&path);
        assert!(allocated_bytes(&path) >= contents.len() as u64);

        let reclaimed = reclaim_ingested(&path, identity, contents.len() as u64).unwrap();

        assert!(reclaimed > 0, "nothing was reclaimed");
        assert!(reclaimed <= contents.len() as u64 - RETAINED_CAPTURE_BYTES);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            contents.len() as u64
        );
        assert_eq!(identity_of(&path), identity);
        assert!(
            allocated_bytes(&path) <= RETAINED_CAPTURE_BYTES + 256 * 1024,
            "{} bytes still allocated",
            allocated_bytes(&path)
        );
        // Reclaiming again is a no-op that reports the same boundary.
        assert_eq!(
            reclaim_ingested(&path, identity, contents.len() as u64).unwrap(),
            reclaimed
        );
    }

    #[test]
    fn reclaiming_never_frees_bytes_the_store_has_not_ingested() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("spammer.stdout");
        let contents = numbered_capture(&path, 256 * 1024);
        let identity = identity_of(&path);
        let ingested = 2 * 1024 * 1024;

        let reclaimed = reclaim_ingested(&path, identity, ingested).unwrap();

        assert!(reclaimed <= ingested);
        let mut file = std::fs::File::open(&path).unwrap();
        let mut rest = Vec::new();
        use std::io::{Read, Seek};
        file.seek(io::SeekFrom::Start(ingested)).unwrap();
        file.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, contents[ingested as usize..]);
    }

    #[test]
    fn reclaiming_a_replaced_file_frees_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("spammer.stdout");
        numbered_capture(&path, 256 * 1024);
        let old = identity_of(&path);
        let replacement = tmp.path().join("replacement");
        let contents = numbered_capture(&replacement, 256 * 1024);
        std::fs::rename(&replacement, &path).unwrap();

        assert_eq!(
            reclaim_ingested(&path, old, contents.len() as u64).unwrap(),
            0
        );
        assert_eq!(std::fs::read(&path).unwrap(), contents);
        // A file that has gone is not an error either.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(reclaim_ingested(&path, old, 1 << 30).unwrap(), 0);
    }

    /// A tail snapshot reads the last mebibyte, which reclaiming keeps.
    #[tokio::test]
    async fn a_tail_after_reclaiming_is_whole_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let stem = tmp.path().join("spammer");
        let path = stem.with_extension("stdout");
        let contents = numbered_capture(&path, 256 * 1024);
        reclaim_ingested(&path, identity_of(&path), contents.len() as u64).unwrap();

        let snapshot = TailSnapshot::files(&stem).await;

        assert!(!snapshot.text.contains('\0'));
        let last = snapshot.text.lines().last().unwrap();
        assert_eq!(last, "spam 000262143 quick brown fox.");
        assert_eq!(snapshot.offsets.0[&path], contents.len() as u64);
    }

    /// A store that lost its checkpoint reads the file from byte 0 again. The
    /// reclaimed prefix is skipped, not handed on as one line of zeros, and
    /// the line it cut in half is dropped rather than stored as a fragment.
    #[tokio::test]
    async fn a_reader_from_byte_zero_skips_a_reclaimed_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("spammer.stdout");
        let contents = numbered_capture(&path, 256 * 1024);
        let reclaimed = reclaim_ingested(&path, identity_of(&path), contents.len() as u64).unwrap();
        assert!(reclaimed > 0);

        let mut reader = CaptureReader::new(LogStream::Stdout, Some(path.clone()));
        let mut lines = Vec::new();
        loop {
            let chunk = reader.read_chunk().await.unwrap();
            if chunk.is_empty() {
                break;
            }
            lines.extend(reader.push(&chunk));
        }

        let first = &lines[0];
        let end = first.position.as_ref().unwrap().end_offset;
        // The line the prefix ends in may have lost its start, so it is
        // dropped too: the first line read is the one after it.
        assert!(
            end > reclaimed && end - reclaimed <= 64,
            "first line ends at {end}"
        );
        assert_eq!(end % 32, 0, "the first line is a whole line");
        assert_eq!(
            first.line,
            format!("spam {:09} quick brown fox.", end / 32 - 1)
        );
        assert!(lines.iter().all(|line| !line.line.contains('\0')));
        assert_eq!(lines.len() as u64, (contents.len() as u64 - end) / 32 + 1);
        assert_eq!(reader.read_offset(), contents.len() as u64);
    }

    /// A checkpoint on a block boundary: the hole must stop short of it, so
    /// the byte before the checkpoint is still the newline that ends the last
    /// ingested line. If the hole ran right up to it, that byte would read 0
    /// and a resume would take the checkpoint for mid-line and drop a whole
    /// line it never stored.
    #[tokio::test]
    async fn a_resume_at_a_block_aligned_checkpoint_after_reclaiming_keeps_its_first_line() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("spammer.stdout");
        let contents = numbered_capture(&path, 256 * 1024);
        let identity = identity_of(&path);
        let block = std::fs::metadata(&path).unwrap().blksize();
        // 32-byte lines, so a block boundary is also a line boundary.
        let checkpoint = 4 * 1024 * 1024;
        assert_eq!(checkpoint % block, 0);
        assert_eq!(contents[checkpoint as usize - 1], b'\n');

        let reclaimed = reclaim_ingested(&path, identity, checkpoint).unwrap();

        assert!(reclaimed > 0, "nothing was reclaimed");
        assert!(reclaimed < checkpoint, "the hole reached the checkpoint");
        let offsets = CaptureOffsets(
            [(path.clone(), checkpoint)].into_iter().collect(),
            [(path.clone(), identity)].into_iter().collect(),
        );
        let mut reader = CaptureReader::resume(LogStream::Stdout, path.clone(), &offsets).await;
        let chunk = read_capture_chunk(&path, reader.read_offset())
            .await
            .unwrap();
        let lines = reader.push(&chunk);
        assert_eq!(
            lines[0].line,
            format!("spam {:09} quick brown fox.", checkpoint / 32)
        );
    }

    #[test]
    fn read_retained_skips_the_reclaimed_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("spammer.stdout");
        let contents = numbered_capture(&path, 256 * 1024);
        let reclaimed = reclaim_ingested(&path, identity_of(&path), contents.len() as u64).unwrap();

        let retained = read_retained(&path).unwrap();

        assert!(!retained.contains(&0));
        // Everything after the first newline past the reclaimed prefix: the
        // line the prefix ends in may have lost its start.
        let cut = reclaimed as usize;
        let start = cut
            + contents[cut..]
                .iter()
                .position(|byte| *byte == b'\n')
                .unwrap()
            + 1;
        assert_eq!(retained, contents[start..]);
        // A capture nothing was reclaimed from reads whole.
        let small = tmp.path().join("small.stdout");
        std::fs::write(&small, b"one\ntwo\n").unwrap();
        assert_eq!(read_retained(&small).unwrap(), b"one\ntwo\n");
    }
}
