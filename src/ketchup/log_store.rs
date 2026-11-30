//! Arrow/DataFusion-based log store.
//!
//! Logs are buffered in memory, periodically flushed to Parquet, and
//! queryable via DataFusion SQL. Mirrors the MayoStore architecture
//! exactly — same engine for both metrics and logs.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use datafusion::arrow::array::UInt64Array;
use datafusion::arrow::array::{Array, StringArray};
use datafusion::arrow::datatypes::{DataType, Field, Schema};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::datasource::MemTable;
use datafusion::datasource::file_format::parquet::ParquetFormat;
use datafusion::datasource::listing::{
    ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
};
use datafusion::parquet::arrow::ArrowWriter;
use datafusion::parquet::basic::{Compression, ZstdLevel};
use datafusion::parquet::file::metadata::KeyValue;
use datafusion::parquet::file::properties::WriterProperties;
use datafusion::parquet::file::reader::FileReader;
use datafusion::parquet::file::serialized_reader::SerializedFileReader;
use datafusion::prelude::*;

use super::types::{KetchupError, LogEntry, LogStream};

/// Escape a value for safe interpolation into a single-quoted SQL string
/// literal (M1): a `'` is doubled, per standard SQL / DataFusion. Prevents
/// a log query param from breaking out of the literal to read other
/// tenants' logs.
pub(crate) fn escape_sql_literal(value: &str) -> String {
    value.replace('\'', "''")
}

/// Maximum rows the bounded raw-log SQL endpoint returns (OBS5).
///
/// The `/v1/logs/sql` endpoint wraps the caller's query in an outer `LIMIT`
/// of this, so an unbounded `SELECT * FROM logs` can't stream the whole
/// archive back through one response.
pub const MAX_LOG_SQL_ROWS: usize = 10_000;

/// Working-memory limit for a bounded raw-log SQL query (OBS5): 256 MiB.
///
/// A query that would need more than this to sort or aggregate errors rather
/// than exhausting the agent's memory.
pub const LOG_SQL_MEMORY_LIMIT_BYTES: usize = 256 * 1024 * 1024;

/// Lines a log query returns when the caller names no tail (#2382): the
/// newest ones, so `relish logs web` shows what's happening now instead of
/// sorting the app's whole history.
pub const DEFAULT_LOG_QUERY_ROWS: usize = 10_000;

/// The most lines one log query returns, however large a tail it asks for
/// (#2382).
pub const MAX_LOG_QUERY_ROWS: usize = 100_000;

/// How long one log query may run before it is refused (#2382). Under the
/// cross-node fan-out's ten-second wait, so a node answers "narrow the
/// query" before the caller gives up on it.
pub const LOG_QUERY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(8);

/// The lines a query with `tail` returns at most: the tail, or
/// [`DEFAULT_LOG_QUERY_ROWS`] without one, never above
/// [`MAX_LOG_QUERY_ROWS`].
pub fn query_row_limit(tail: Option<usize>) -> usize {
    tail.unwrap_or(DEFAULT_LOG_QUERY_ROWS)
        .min(MAX_LOG_QUERY_ROWS)
}

/// Run `query`, refusing it if it takes longer than `deadline` (#2382).
/// Dropping the query's future cancels it.
async fn within_deadline<T>(
    deadline: std::time::Duration,
    query: impl std::future::Future<Output = Result<T, KetchupError>>,
) -> Result<T, KetchupError> {
    tokio::time::timeout(deadline, query)
        .await
        .unwrap_or_else(|_| {
            Err(KetchupError::QueryRejected {
                reason: format!(
                    "the query ran past its {} s limit; narrow it with a time range, a grep or a tail",
                    deadline.as_secs()
                ),
            })
        })
}

/// Convert collected RecordBatches to JSON objects (one per row), mapping
/// `UInt64`/`Utf8` columns to numbers/strings.
fn batches_to_json(batches: &[RecordBatch]) -> Vec<serde_json::Value> {
    let mut results = Vec::new();
    for batch in batches {
        let schema = batch.schema();
        for row in 0..batch.num_rows() {
            let mut obj = serde_json::Map::new();
            for (col_idx, field) in schema.fields().iter().enumerate() {
                let col = batch.column(col_idx);
                let value = if let Some(arr) = col.as_any().downcast_ref::<UInt64Array>() {
                    serde_json::Value::Number(arr.value(row).into())
                } else if let Some(arr) = col
                    .as_any()
                    .downcast_ref::<datafusion::arrow::array::Int64Array>()
                {
                    // COUNT(*) and other aggregates come back as Int64.
                    serde_json::Value::Number(arr.value(row).into())
                } else if let Some(arr) = col.as_any().downcast_ref::<StringArray>() {
                    serde_json::Value::String(arr.value(row).to_string())
                } else {
                    serde_json::Value::String(format!("{:?}", col))
                };
                obj.insert(field.name().clone(), value);
            }
            results.push(serde_json::Value::Object(obj));
        }
    }
    results
}

/// Rows per Parquet row group for flushed log files.
///
/// Logs are written in small row groups so that row-group statistics and
/// bloom filters can skip irrelevant groups during archive queries. A
/// flush of a few thousand lines then spans several groups rather than one
/// monolithic block.
const LOG_ROW_GROUP_SIZE: usize = 8192;

/// Hard ceiling on unflushed log entries (M8). If flushing keeps failing (e.g.
/// disk full — logged every 60s by the flush task) the buffer would otherwise
/// grow without bound while containers keep logging, eventually OOM-ing the
/// node. At the cap the oldest entries are dropped: shedding the tail of the
/// log backlog is the lesser evil compared with killing the whole node.
/// RollupStore bounds itself the same way.
const MAX_BUFFER_ROWS: usize = 1_000_000;

/// The same ceiling in bytes: a million long lines would otherwise hold
/// gigabytes before the row cap applied.
const MAX_BUFFER_BYTES: usize = 256 * 1024 * 1024;

/// A buffer this many rows long asks to be flushed now rather than at the
/// next minute tick, so a burst from a chatty app reaches Parquet long
/// before the caps above shed anything.
const FLUSH_EARLY_ROWS: usize = 100_000;

/// The early-flush threshold in bytes.
const FLUSH_EARLY_BYTES: usize = 32 * 1024 * 1024;

/// How large the unflushed buffer may grow, and when it asks to be flushed.
#[derive(Debug, Clone, Copy)]
struct BufferLimits {
    /// Rows past this are shed, oldest first.
    max_rows: usize,
    /// Bytes past this are shed, oldest first.
    max_bytes: usize,
    /// At this many rows [`LogStore::flush_wanted`] says yes.
    flush_rows: usize,
    /// At this many bytes [`LogStore::flush_wanted`] says yes.
    flush_bytes: usize,
}

impl BufferLimits {
    const DEFAULT: Self = Self {
        max_rows: MAX_BUFFER_ROWS,
        max_bytes: MAX_BUFFER_BYTES,
        flush_rows: FLUSH_EARLY_ROWS,
        flush_bytes: FLUSH_EARLY_BYTES,
    };
}

/// Parquet writer properties for flushed log files.
///
/// Two optimisations, both of which only matter for the *archive* read
/// path (`relish logs-search` over exported Parquet), never the in-memory
/// hot path:
///
/// - **ZSTD compression** on every column chunk. Repetitive log lines
///   compress hard, and because Parquet compresses per row group the file
///   stays randomly accessible — any group decompresses on its own.
/// - **Bloom filters on `app` and `namespace`.** These are the columns
///   archive queries filter on with equality (`WHERE app = 'web'`), and a
///   bloom filter lets the reader skip a row group that definitely holds
///   no matching rows. We deliberately do *not* put one on `line`: a bloom
///   filter answers "is value X present", which does nothing for a
///   substring `LIKE '%error%'`. Substring scans rely on columnar pruning
///   and min/max statistics instead.
fn log_writer_properties() -> WriterProperties {
    // 1% target false-positive rate (Parquet's default is 5%), sized for up
    // to ~10k distinct values — generous for app/namespace names, and small
    // enough that the filter itself costs almost nothing.
    const BLOOM_FPP: f64 = 0.01;
    const BLOOM_NDV: u64 = 10_000;

    let mut builder = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::default()))
        .set_max_row_group_row_count(Some(LOG_ROW_GROUP_SIZE));
    for column in ["app", "namespace"] {
        builder = builder
            .set_column_bloom_filter_enabled(column.into(), true)
            .set_column_bloom_filter_fpp(column.into(), BLOOM_FPP)
            .set_column_bloom_filter_max_ndv(column.into(), BLOOM_NDV);
    }
    builder.build()
}

/// Arrow schema for the logs table.
///
/// `instance` is nullable because the node's own lines (`bun` startup
/// messages) come from no instance.
pub fn log_schema() -> Schema {
    Schema::new(vec![
        Field::new("timestamp", DataType::UInt64, false),
        Field::new("app", DataType::Utf8, false),
        Field::new("namespace", DataType::Utf8, false),
        Field::new("stream", DataType::Utf8, false),
        Field::new("line", DataType::Utf8, false),
        Field::new("sequence", DataType::UInt64, false),
        Field::new("instance", DataType::Utf8, true),
    ])
}

/// Turn query batches into [`LogEntry`] rows, reading columns by name.
///
/// A query must select `timestamp`, `stream` and `line`. When it leaves out
/// `sequence`, rows are numbered in the order the query returned them, which
/// is the order its own `ORDER BY` asked for.
pub(crate) fn batches_to_entries(batches: &[RecordBatch]) -> Result<Vec<LogEntry>, KetchupError> {
    let mut entries = Vec::new();
    for batch in batches {
        let timestamps = required_column::<UInt64Array>(batch, "timestamp")?;
        let streams = required_column::<StringArray>(batch, "stream")?;
        let lines = required_column::<StringArray>(batch, "line")?;
        let sequences = optional_column::<UInt64Array>(batch, "sequence");
        let instances = optional_column::<StringArray>(batch, "instance");
        for row in 0..batch.num_rows() {
            let stream = match streams.value(row) {
                "stderr" => LogStream::Stderr,
                _ => LogStream::Stdout,
            };
            let sequence = match sequences {
                Some(column) => column.value(row),
                None => entries.len() as u64,
            };
            let instance = instances
                .filter(|column| column.is_valid(row))
                .map(|column| column.value(row).to_string());
            entries.push(LogEntry {
                timestamp: timestamps.value(row),
                sequence,
                instance,
                node: None,
                stream,
                line: lines.value(row).to_string(),
            });
        }
    }
    Ok(entries)
}

fn required_column<'a, T: 'static>(
    batch: &'a RecordBatch,
    name: &str,
) -> Result<&'a T, KetchupError> {
    batch
        .column_by_name(name)
        .and_then(|column| column.as_any().downcast_ref::<T>())
        .ok_or_else(|| {
            KetchupError::Io(std::io::Error::other(format!(
                "query result has no usable {name} column"
            )))
        })
}

fn optional_column<'a, T: 'static>(batch: &'a RecordBatch, name: &str) -> Option<&'a T> {
    batch
        .column_by_name(name)
        .and_then(|column| column.as_any().downcast_ref::<T>())
}

/// Name of the ingest checkpoint kept beside the Parquet files.
const CHECKPOINT_FILE: &str = "ingest-checkpoint.json";
const CHECKPOINT_FOOTER: &str = "reliaburger.ingest-checkpoint.v1";

/// What the store has durably ingested, saved after every successful flush.
///
/// `offsets` is the highest capture-file offset whose line reached Parquet,
/// per capture file. A restarted agent's forwarders resume each capture file
/// at its offset (see [`LogStore::capture_offsets`]), and the store still
/// skips every line at or below it, so a line is never stored a second time
/// under a new timestamp. `files` records which file each offset belongs to
/// (device and inode, taken from the descriptor that supplied the bytes), so a capture file
/// replaced under the same path isn't mistaken for the one the offset
/// counted. `last_sequence` keeps [`LogEntry::sequence`] rising across a
/// restart even if the clock stepped back while the node was down.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct IngestCheckpoint {
    last_sequence: u64,
    offsets: std::collections::BTreeMap<PathBuf, u64>,
    files: std::collections::BTreeMap<PathBuf, FileIdentity>,
}

type FileIdentity = super::types::CaptureFileIdentity;

impl IngestCheckpoint {
    /// Load the checkpoint from `data_dir`. A missing or unreadable
    /// checkpoint starts empty: at worst the store ingests a line twice,
    /// never loses one.
    ///
    /// An offset survives only while it still describes its capture file:
    /// the file exists, is the same file (device and inode) the checkpoint
    /// counted, and is at least as long as the offset. A deleted, replaced
    /// (rotated) or truncated file is read again from byte 0, and every line
    /// in it is new.
    fn load(data_dir: &std::path::Path) -> Self {
        let path = data_dir.join(CHECKPOINT_FILE);
        let mut checkpoint = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                crate::diag!(
                    "ketchup: ignoring unreadable ingest checkpoint {}: {error}",
                    path.display()
                );
                Self::default()
            }),
            Err(_) => Self::default(),
        };
        // The Parquet footer and its rows are published by the same rename.
        // Recover the latest frozen checkpoint even if the later JSON update
        // was interrupted. Older files without this metadata remain readable.
        if let Ok(entries) = std::fs::read_dir(data_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .extension()
                    .is_none_or(|extension| extension != "parquet")
                {
                    continue;
                }
                let recovered = (|| {
                    let reader =
                        SerializedFileReader::new(std::fs::File::open(&path).ok()?).ok()?;
                    let metadata = reader.metadata().file_metadata().key_value_metadata()?;
                    let item = metadata.iter().find(|item| item.key == CHECKPOINT_FOOTER)?;
                    serde_json::from_str::<Self>(item.value.as_deref()?).ok()
                })();
                if let Some(recovered) = recovered
                    && recovered.last_sequence >= checkpoint.last_sequence
                {
                    checkpoint = recovered;
                }
            }
        }
        let files = std::mem::take(&mut checkpoint.files);
        checkpoint.offsets.retain(|file, offset| {
            let Ok(metadata) = std::fs::metadata(file) else {
                return false;
            };
            files.get(file) == Some(&FileIdentity::of(&metadata)) && metadata.len() >= *offset
        });
        checkpoint.files = files
            .into_iter()
            .filter(|(file, _)| checkpoint.offsets.contains_key(file))
            .collect();
        checkpoint
    }

    /// Drop, and return, the captures whose files are gone or replaced: a
    /// retired job instance deletes its capture files, and a restarted
    /// forwarder can't resume a file that isn't there. [`load`](Self::load)
    /// does the same at startup; doing it on each flush keeps a node that
    /// runs many printing jobs from holding every capture it ever read
    /// (#1417). Runs on the blocking pool: one `stat` per capture.
    fn forget_gone(&mut self) -> Vec<(PathBuf, FileIdentity)> {
        let gone: Vec<(PathBuf, FileIdentity)> = self
            .files
            .iter()
            .filter(|(file, identity)| {
                std::fs::metadata(file)
                    .map_or(true, |metadata| FileIdentity::of(&metadata) != **identity)
            })
            .map(|(file, identity)| (file.clone(), *identity))
            .collect();
        for (file, _) in &gone {
            self.files.remove(file);
            self.offsets.remove(file);
        }
        gone
    }

    /// Forget captures [`forget_gone`](Self::forget_gone) found gone, unless
    /// the path has since been ingested again as a different file.
    fn forget(&mut self, gone: Vec<(PathBuf, FileIdentity)>) {
        for (file, identity) in gone {
            if self.files.get(&file) == Some(&identity) {
                self.files.remove(&file);
                self.offsets.remove(&file);
            }
        }
    }

    /// The capture files this checkpoint has ingested far enough into to
    /// reclaim some of: past the window a tail keeps (#1418). Small captures,
    /// such as most jobs', never qualify, so a flush touches only the few
    /// files of long-running, chatty instances.
    fn reclaimable(&self) -> Vec<(PathBuf, FileIdentity, u64)> {
        self.offsets
            .iter()
            .filter(|(_, offset)| **offset > crate::grill::capture::RETAINED_CAPTURE_BYTES)
            .filter_map(|(file, offset)| Some((file.clone(), *self.files.get(file)?, *offset)))
            .collect()
    }

    /// Durably replace the checkpoint: a unique temp file, fsync, rename over
    /// the old one, then fsync the directory. A reader sees the old
    /// checkpoint or the new one, never half of either.
    ///
    /// Keeps the immutable identities captured with the input bytes. Re-statting
    /// a pathname here would bind an old offset to a later replacement.
    fn save(self, data_dir: &std::path::Path) -> Result<(), KetchupError> {
        let bytes = serde_json::to_vec(&self)
            .map_err(|error| KetchupError::Io(std::io::Error::other(error.to_string())))?;
        crate::sesame::identity::atomic_write(&data_dir.join(CHECKPOINT_FILE), &bytes)?;
        Ok(())
    }
}

/// Give back the disk blocks of capture-file prefixes a durable checkpoint
/// covers (#1418). Without this a chatty instance's capture file held its
/// whole output for as long as it ran, next to the store's own copy. A
/// failure costs only disk space, so it is reported and the flush stands.
fn reclaim_captures(reclaimable: &[(PathBuf, FileIdentity, u64)]) {
    for (file, identity, ingested) in reclaimable {
        match crate::grill::capture::reclaim_ingested(file, *identity, *ingested) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {}
            Err(error) => crate::diag!(
                "ketchup: cannot reclaim ingested capture {}: {error}",
                file.display()
            ),
        }
    }
}

/// Returns the next flush counter for `data_dir`, one past the highest existing
/// `{prefix}_NNNNNN.parquet` file (or 0 if none), so restarts don't overwrite.
fn next_flush_counter(data_dir: &std::path::Path, prefix: &str) -> u64 {
    let mut max_seen: Option<u64> = None;
    if let Ok(entries) = std::fs::read_dir(data_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Some(rest) = name.strip_prefix(&format!("{prefix}_"))
                && let Some(digits) = rest.strip_suffix(".parquet")
                && let Ok(n) = digits.parse::<u64>()
            {
                max_seen = Some(max_seen.map_or(n, |m| m.max(n)));
            }
        }
    }
    max_seen.map_or(0, |m| m + 1)
}

/// Whether `data_dir` contains at least one `.parquet` file.
fn dir_has_parquet(data_dir: &std::path::Path) -> bool {
    std::fs::read_dir(data_dir)
        .map(|entries| {
            entries
                .flatten()
                .any(|e| e.path().extension().is_some_and(|x| x == "parquet"))
        })
        .unwrap_or(false)
}

#[cfg(test)]
#[derive(Default)]
struct LogFlushGate {
    entered: tokio::sync::Notify,
    released: std::sync::Mutex<bool>,
    release: std::sync::Condvar,
}

#[cfg(test)]
struct ReleaseLogFlushGate(Arc<LogFlushGate>);

#[cfg(test)]
impl Drop for ReleaseLogFlushGate {
    fn drop(&mut self) {
        *self.0.released.lock().unwrap() = true;
        self.0.release.notify_all();
    }
}

/// A drained log buffer ready to be written to Parquet, decoupled from the
/// store so the caller can release its lock before the (blocking) write (M7).
#[derive(Clone)]
pub struct LogPendingFlush {
    data_dir: std::path::PathBuf,
    path: std::path::PathBuf,
    batch: RecordBatch,
    /// What the batch's rows held in the buffer, counted against its cap
    /// until the batch is on disk.
    bytes: usize,
    /// What the store will have durably ingested once `batch` is on disk.
    checkpoint: IngestCheckpoint,
    // The store retains this batch. Each attempt holds this owned mutex guard
    // inside the blocking task, including when its async caller is canceled.
    writing: Arc<tokio::sync::Mutex<()>>,
    completed: Arc<AtomicBool>,
    /// Captures the flush found gone, for the store to forget once the
    /// flush is complete. A std mutex: the blocking writer fills it and
    /// `clear_completed_flush`, which is synchronous, empties it; neither
    /// holds it across an `.await`.
    gone: Arc<std::sync::Mutex<Vec<(PathBuf, FileIdentity)>>>,
    #[cfg(test)]
    test_gate: Arc<std::sync::Mutex<Option<Arc<LogFlushGate>>>>,
    #[cfg(test)]
    checkpoint_test_gate: Arc<std::sync::Mutex<Option<Arc<LogFlushGate>>>>,
    #[cfg(test)]
    test_dir_sync_failure: Arc<AtomicBool>,
    #[cfg(test)]
    test_parent_confirmation_fault: Arc<std::sync::Mutex<Option<Arc<LogParentConfirmationFault>>>>,
}

#[cfg(test)]
struct LogParentConfirmationFault {
    child: PathBuf,
    failing: AtomicBool,
    visits: std::sync::Mutex<Vec<PathBuf>>,
}

/// Sync each newly created directory's parent before descending further.
/// An existing directory also re-confirms its parent: it may be a visible
/// mkdir left by an earlier failed sync. Preserve the configured path aliases.
fn prepare_log_directory(
    data_dir: &std::path::Path,
    #[cfg(test)] fault: Option<&LogParentConfirmationFault>,
) -> std::io::Result<()> {
    match std::fs::metadata(data_dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(std::io::Error::other("log directory is not a directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = data_dir
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                prepare_log_directory(
                    parent,
                    #[cfg(test)]
                    fault,
                )?;
            }
            if let Err(error) = std::fs::create_dir(data_dir)
                && (error.kind() != std::io::ErrorKind::AlreadyExists
                    || !std::fs::metadata(data_dir)?.is_dir())
            {
                return Err(error);
            }
        }
        Err(error) => return Err(error),
    }
    if let Some(parent) = data_dir.parent() {
        let parent = if parent.as_os_str().is_empty() {
            std::path::Path::new(".")
        } else {
            parent
        };
        #[cfg(test)]
        if let Some(fault) = fault {
            fault.visits.lock().unwrap().push(data_dir.to_path_buf());
            if fault.child == data_dir && fault.failing.load(Ordering::Acquire) {
                return Err(std::io::Error::other(
                    "controlled log parent-entry confirmation failure",
                ));
            }
        }
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// Persist a [`LogPendingFlush`] on the blocking pool, with no lock held so
/// concurrent appends/queries proceed while the write is in flight (M7).
/// Durable write (M6): temp file, fsync, atomic rename, dir fsync. The ingest
/// frozen checkpoint also lives in the Parquet footer. A restart recovers that
/// checkpoint when the later JSON replace fails, without replaying stored rows.
pub async fn write_log_pending(pending: LogPendingFlush) -> Result<(), KetchupError> {
    let writing = pending.writing.clone().lock_owned().await;
    #[cfg(test)]
    let test_gate = pending.test_gate.lock().unwrap().clone();
    #[cfg(test)]
    let checkpoint_test_gate = pending.checkpoint_test_gate.lock().unwrap().clone();
    #[cfg(test)]
    let test_dir_sync_failure = pending.test_dir_sync_failure.clone();
    #[cfg(test)]
    let test_parent_confirmation_fault = pending
        .test_parent_confirmation_fault
        .lock()
        .unwrap()
        .clone();
    let LogPendingFlush {
        data_dir,
        path,
        batch,
        mut checkpoint,
        completed,
        gone,
        ..
    } = pending;
    tokio::task::spawn_blocking(move || -> Result<(), KetchupError> {
        let _writing = writing;
        if completed.load(Ordering::Acquire) {
            return Ok(());
        }
        #[cfg(test)]
        if let Some(gate) = test_gate {
            gate.entered.notify_one();
            let mut released = gate.released.lock().unwrap();
            while !*released {
                released = gate.release.wait(released).unwrap();
            }
        }
        prepare_log_directory(
            &data_dir,
            #[cfg(test)]
            test_parent_confirmation_fault.as_deref(),
        )?;
        let forgotten = checkpoint.forget_gone();
        let tmp = path.with_extension("parquet.tmp");
        let file = std::fs::File::create(&tmp)?;
        let checkpoint_json = serde_json::to_string(&checkpoint)
            .map_err(|error| KetchupError::Io(std::io::Error::other(error.to_string())))?;
        let properties = log_writer_properties()
            .into_builder()
            .set_key_value_metadata(Some(vec![KeyValue {
                key: CHECKPOINT_FOOTER.into(),
                value: Some(checkpoint_json),
            }]))
            .build();
        let mut writer = ArrowWriter::try_new(file, Arc::new(log_schema()), Some(properties))
            .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
        writer
            .write(&batch)
            .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
        let file = writer
            .into_inner()
            .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        let directory_sync = (|| -> std::io::Result<()> {
            #[cfg(test)]
            if test_dir_sync_failure.load(Ordering::Acquire) {
                return Err(std::io::Error::other("injected log directory sync failure"));
            }
            let directory = path
                .parent()
                .ok_or_else(|| std::io::Error::other("log file path has no directory"))?;
            std::fs::File::open(directory)?.sync_all()
        })();
        // A visible rename alone is not acknowledgement of durable publication.
        directory_sync?;
        #[cfg(test)]
        if let Some(gate) = checkpoint_test_gate {
            gate.entered.notify_one();
            let mut released = gate.released.lock().unwrap();
            while !*released {
                released = gate.release.wait(released).unwrap();
            }
        }
        let reclaimable = checkpoint.reclaimable();
        checkpoint.save(&data_dir)?;
        *gone
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = forgotten;
        completed.store(true, Ordering::Release);
        reclaim_captures(&reclaimable);
        Ok(())
    })
    .await
    .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?
}

/// Flush a shared log store without holding its write lock across the (blocking)
/// encode + write (M7). Drains under a brief lock, releases it, then writes on
/// the blocking pool. Returns `true` if a file was written.
///
/// Extracted from the `bun` shutdown path (OBS7) so the "flush the shared
/// buffer on stop" step is unit-tested here instead of living only in the
/// binary.
pub async fn flush_shared(
    store: &std::sync::Arc<tokio::sync::RwLock<LogStore>>,
) -> Result<bool, KetchupError> {
    // Flush the rows already owned when this call began. A canceled attempt
    // leaves its batch in the store; later callers must complete it before a
    // newer checkpoint can advance beyond it.
    let target = store.read().await.ingested.last_sequence;
    let mut wrote = false;
    loop {
        let pending = store.write().await.take_flush_batch()?;
        let Some(pending) = pending else {
            return Ok(wrote);
        };
        let through = pending.checkpoint.last_sequence;
        write_log_pending(pending).await?;
        wrote = true;
        store.write().await.clear_completed_flush();
        if through >= target {
            return Ok(true);
        }
    }
}

/// A buffered log entry waiting to be flushed.
struct BufferedLogEntry {
    timestamp: u64,
    sequence: u64,
    app: String,
    namespace: String,
    instance: Option<String>,
    stream: LogStream,
    line: String,
}

impl BufferedLogEntry {
    /// Roughly the memory the entry holds: the struct and its strings.
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.app.len()
            + self.namespace.len()
            + self.instance.as_ref().map_or(0, String::len)
            + self.line.len()
    }
}

/// Whose log a dropped line belonged to: app, namespace and instance.
type LogOwner = (String, String, Option<String>);

/// Lines one log lost to a full buffer, stored as one marker line where
/// they were (#2057).
#[derive(Debug, Clone, Copy)]
struct DropMarker {
    /// How many lines were dropped.
    count: u64,
    /// The last dropped line's timestamp and sequence: the marker sorts
    /// where the gap is.
    timestamp: u64,
    sequence: u64,
}

impl DropMarker {
    fn line(&self) -> String {
        match self.count {
            1 => "1 log line dropped: the log store fell behind".to_string(),
            count => format!("{count} log lines dropped: the log store fell behind"),
        }
    }
}

/// Arrow/DataFusion log store.
///
/// Same architecture as MayoStore: buffer in memory, flush to Parquet, query
/// via DataFusion SQL over the on-disk Parquet directory unioned with the
/// unflushed buffer. Persisted logs survive restarts and in-memory use stays
/// bounded to the buffer.
pub struct LogStore {
    /// Unflushed lines, oldest first. A ring buffer, so shedding the oldest
    /// when full moves nothing (#2450).
    buffer: std::collections::VecDeque<BufferedLogEntry>,
    pending: Option<LogPendingFlush>,
    data_dir: PathBuf,
    /// Seeded past any existing `logs_NNNNNN.parquet` so restarts don't clobber.
    flush_counter: u64,
    /// Everything ingested so far, flushed or not. Flushing saves a copy.
    ingested: IngestCheckpoint,
    /// Bytes the rows in `buffer` hold, by [`BufferedLogEntry::size`].
    buffer_bytes: usize,
    limits: BufferLimits,
    /// Per log, the lines a full buffer dropped since the last flush. Each
    /// becomes a marker line in the next flush; markers are never shed.
    drop_markers: std::collections::BTreeMap<LogOwner, DropMarker>,
    /// Lines dropped since the store opened, for the node's metrics.
    dropped_lines: u64,
    /// Lines dropped since the last flush reported them in Bun's log.
    dropped_unreported: u64,
}

impl LogStore {
    /// Open (or create) a log store writing Parquet to `data_dir`.
    ///
    /// Existing `logs_NNNNNN.parquet` files remain queryable, the flush
    /// counter resumes past the highest one, and the ingest checkpoint picks
    /// up where the last successful flush left it.
    pub fn new(data_dir: PathBuf) -> Self {
        let flush_counter = next_flush_counter(&data_dir, "logs");
        let ingested = IngestCheckpoint::load(&data_dir);
        Self {
            buffer: std::collections::VecDeque::new(),
            pending: None,
            data_dir,
            flush_counter,
            ingested,
            buffer_bytes: 0,
            limits: BufferLimits::DEFAULT,
            drop_markers: std::collections::BTreeMap::new(),
            dropped_lines: 0,
            dropped_unreported: 0,
        }
    }

    /// How many log lines this store has dropped since it opened, because
    /// its buffer was full.
    pub fn dropped_lines(&self) -> u64 {
        self.dropped_lines
    }

    /// Whether the buffer has grown enough to flush now instead of waiting
    /// for the next periodic flush.
    pub fn flush_wanted(&self) -> bool {
        self.buffer.len() >= self.limits.flush_rows || self.buffer_bytes >= self.limits.flush_bytes
    }

    /// Where the store has read each capture file up to, for forwarders to
    /// resume from (#308).
    ///
    /// Right after [`new`](Self::new) this is the loaded checkpoint, already
    /// cleared of files that were deleted, replaced or truncated.
    pub fn capture_offsets(&self) -> super::types::CaptureOffsets {
        super::types::CaptureOffsets(self.ingested.offsets.clone(), self.ingested.files.clone())
    }

    /// The directory where Parquet files are stored.
    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    /// When the newest line this store ingested arrived, Unix milliseconds:
    /// proof that log ingestion is live. `None` before the first line.
    ///
    /// Each line's sequence is its ingest time in nanoseconds, bumped by
    /// one when two lines share a clock reading, and the checkpoint keeps
    /// it across restarts, so this costs no extra bookkeeping.
    pub fn newest_line_unix_ms(&self) -> Option<u64> {
        let sequence = self.ingested.last_sequence;
        (sequence > 0).then_some(sequence / 1_000_000)
    }

    /// Append a line the node itself wrote (not a workload's output).
    pub fn append(&mut self, app: &str, namespace: &str, stream: LogStream, line: &str) {
        let now = now_nanos();
        self.push(
            now / NANOS_PER_SECOND,
            now,
            app,
            namespace,
            None,
            stream,
            line,
        );
    }

    /// Append a log line with an explicit timestamp (for testing).
    pub fn append_at(
        &mut self,
        timestamp: u64,
        app: &str,
        namespace: &str,
        stream: LogStream,
        line: &str,
    ) {
        let nanos = timestamp.saturating_mul(NANOS_PER_SECOND);
        self.push(timestamp, nanos, app, namespace, None, stream, line);
    }

    /// Ingest a workload line from a log forwarder, stamped with the current
    /// time.
    ///
    /// Returns `false`, storing nothing, when the line's capture position is
    /// at or below what this store already holds from that file: those lines
    /// are already here under their original timestamps. Forwarders resume
    /// past them after a restart, but a line re-read for any other reason
    /// still lands only once.
    pub fn ingest(&mut self, record: &super::types::LogRecord) -> bool {
        self.ingest_at_nanos(now_nanos(), record)
    }

    /// As [`ingest`](Self::ingest) with an explicit wall-clock time (for
    /// testing).
    pub fn ingest_at(&mut self, timestamp: u64, record: &super::types::LogRecord) -> bool {
        self.ingest_at_nanos(timestamp.saturating_mul(NANOS_PER_SECOND), record)
    }

    fn ingest_at_nanos(&mut self, nanos: u64, record: &super::types::LogRecord) -> bool {
        if let Some(position) = &record.position
            && let Some(identity) = position.identity
        {
            let same_file = self.ingested.files.get(&position.file) == Some(&identity);
            let seen = self.ingested.offsets.get(&position.file).copied();
            if same_file && seen.is_some_and(|offset| position.end_offset <= offset) {
                return false;
            }
            self.ingested.files.insert(position.file.clone(), identity);
            self.ingested
                .offsets
                .insert(position.file.clone(), position.end_offset);
        }
        // An unknown identity is not evidence for skipping future bytes.
        // Such a line remains queryable but cannot advance a durable offset.
        self.push(
            nanos / NANOS_PER_SECOND,
            nanos,
            &record.app,
            &record.namespace,
            Some(record.instance.clone()),
            record.stream,
            &record.line,
        );
        true
    }

    // One argument per stored column; a struct would only rename them.
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        timestamp: u64,
        nanos: u64,
        app: &str,
        namespace: &str,
        instance: Option<String>,
        stream: LogStream,
        line: &str,
    ) {
        self.clear_completed_flush();
        // Wall-clock nanoseconds order lines across nodes; the bump keeps the
        // order strict within this node when two lines share a clock reading
        // or the clock steps back.
        let sequence = nanos.max(self.ingested.last_sequence.saturating_add(1));
        self.ingested.last_sequence = sequence;
        let entry = BufferedLogEntry {
            timestamp,
            sequence,
            app: app.to_string(),
            namespace: namespace.to_string(),
            instance,
            stream,
            line: line.to_string(),
        };
        self.buffer_bytes += entry.size();
        self.buffer.push_back(entry);
        self.shed_overflow();
    }

    /// Bound memory if flushing can't keep up (M8): shed the oldest entries
    /// rather than let a stuck flush grow the buffer until the node OOMs.
    /// A flush still being written counts against both caps.
    ///
    /// A shed line is a counted loss (#2057). Early flushes and the byte cap
    /// make shedding rare, so we don't replay it: the checkpoint moves on as
    /// usual, the line's log gets a marker saying how many lines went, and
    /// the store counts them.
    fn shed_overflow(&mut self) {
        let (pending_rows, pending_bytes) = self
            .pending
            .as_ref()
            .map_or((0, 0), |pending| (pending.batch.num_rows(), pending.bytes));
        let row_limit = self.limits.max_rows.saturating_sub(pending_rows);
        let byte_limit = self.limits.max_bytes.saturating_sub(pending_bytes);
        let mut overflow = 0;
        // `pop_front` on a `VecDeque` is O(1); the `Vec` this used to be
        // moved every remaining line on each shed (#2450).
        while self.buffer.len() > row_limit || self.buffer_bytes > byte_limit {
            let Some(entry) = self.buffer.pop_front() else {
                break;
            };
            overflow += 1;
            self.buffer_bytes -= entry.size();
            let owner = (entry.app, entry.namespace, entry.instance);
            // Lines arrive in sequence order, so the last one shed is where
            // the gap ends.
            let marker = self.drop_markers.entry(owner).or_insert(DropMarker {
                count: 0,
                timestamp: entry.timestamp,
                sequence: entry.sequence,
            });
            marker.count += 1;
            marker.timestamp = entry.timestamp;
            marker.sequence = entry.sequence;
        }
        self.dropped_lines += overflow as u64;
        self.dropped_unreported += overflow as u64;
    }

    /// Number of unflushed entries.
    pub fn buffer_len(&self) -> usize {
        self.buffer.len()
            + self
                .pending
                .as_ref()
                .filter(|pending| !pending.completed.load(Ordering::Acquire))
                .map_or(0, |pending| pending.batch.num_rows())
    }

    fn clear_completed_flush(&mut self) {
        if let Some(pending) = self
            .pending
            .take_if(|pending| pending.completed.load(Ordering::Acquire))
        {
            let gone = std::mem::take(
                &mut *pending
                    .gone
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            self.ingested.forget(gone);
        }
    }

    /// Convert the buffer to an Arrow RecordBatch.
    fn buffer_to_batch(&self) -> Result<Option<RecordBatch>, KetchupError> {
        if self.buffer.is_empty() && self.drop_markers.is_empty() {
            return Ok(None);
        }

        // The buffered lines, then one marker per log that lost lines.
        let marker_lines: Vec<String> = self.drop_markers.values().map(DropMarker::line).collect();
        let owners = self.drop_markers.keys();
        let markers = self.drop_markers.values();
        let timestamps: Vec<u64> = self
            .buffer
            .iter()
            .map(|e| e.timestamp)
            .chain(markers.clone().map(|marker| marker.timestamp))
            .collect();
        let apps: Vec<&str> = self
            .buffer
            .iter()
            .map(|e| e.app.as_str())
            .chain(owners.clone().map(|(app, _, _)| app.as_str()))
            .collect();
        let namespaces: Vec<&str> = self
            .buffer
            .iter()
            .map(|e| e.namespace.as_str())
            .chain(owners.clone().map(|(_, namespace, _)| namespace.as_str()))
            .collect();
        let streams: Vec<&str> = self
            .buffer
            .iter()
            .map(|e| e.stream.as_str())
            .chain(markers.clone().map(|_| LogStream::Stderr.as_str()))
            .collect();
        let lines: Vec<&str> = self
            .buffer
            .iter()
            .map(|e| e.line.as_str())
            .chain(marker_lines.iter().map(String::as_str))
            .collect();
        let sequences: Vec<u64> = self
            .buffer
            .iter()
            .map(|e| e.sequence)
            .chain(markers.map(|marker| marker.sequence))
            .collect();
        let instances: Vec<Option<&str>> = self
            .buffer
            .iter()
            .map(|e| e.instance.as_deref())
            .chain(owners.map(|(_, _, instance)| instance.as_deref()))
            .collect();

        let batch = RecordBatch::try_new(
            Arc::new(log_schema()),
            vec![
                Arc::new(UInt64Array::from(timestamps)),
                Arc::new(StringArray::from(apps)),
                Arc::new(StringArray::from(namespaces)),
                Arc::new(StringArray::from(streams)),
                Arc::new(StringArray::from(lines)),
                Arc::new(UInt64Array::from(sequences)),
                Arc::new(StringArray::from(instances)),
            ],
        )
        .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;

        Ok(Some(batch))
    }

    /// Reserve a self-contained [`LogPendingFlush`] for I/O outside the store
    /// lock. The store keeps the batch and its file name until Parquet and its
    /// checkpoint are durable; failures and canceled callers retry that batch
    /// before newer rows. Returns `None` when nothing remains to flush.
    pub fn take_flush_batch(&mut self) -> Result<Option<LogPendingFlush>, KetchupError> {
        self.clear_completed_flush();
        if let Some(pending) = &self.pending {
            return Ok(Some(pending.clone()));
        }
        let Some(batch) = self.buffer_to_batch()? else {
            return Ok(None);
        };
        let filename = format!("logs_{:06}.parquet", self.flush_counter);
        let path = self.data_dir.join(filename);
        if self.dropped_unreported > 0 {
            crate::diag!(
                "ketchup: the log buffer was full and dropped {} line(s); each log that lost lines has a marker line where they were",
                self.dropped_unreported
            );
            self.dropped_unreported = 0;
        }
        let bytes = std::mem::take(&mut self.buffer_bytes);
        self.buffer.clear();
        self.drop_markers.clear();
        self.flush_counter += 1;
        let pending = LogPendingFlush {
            data_dir: self.data_dir.clone(),
            path,
            batch,
            bytes,
            checkpoint: self.ingested.clone(),
            writing: Arc::new(tokio::sync::Mutex::new(())),
            completed: Arc::new(AtomicBool::new(false)),
            gone: Arc::new(std::sync::Mutex::new(Vec::new())),
            #[cfg(test)]
            test_gate: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(test)]
            checkpoint_test_gate: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(test)]
            test_dir_sync_failure: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            test_parent_confirmation_fault: Arc::new(std::sync::Mutex::new(None)),
        };
        self.pending = Some(pending.clone());
        Ok(Some(pending))
    }

    /// Flush the buffer to Parquet.
    ///
    /// Convenience keeping the whole operation under `&mut self`; the encode +
    /// write runs on the blocking pool (M7). Callers holding a shared lock
    /// across readers should prefer [`take_flush_batch`](Self::take_flush_batch)
    /// + [`write_log_pending`] so the lock is released during the I/O.
    pub async fn flush(&mut self) -> Result<(), KetchupError> {
        let target = self.ingested.last_sequence;
        while let Some(pending) = self.take_flush_batch()? {
            let through = pending.checkpoint.last_sequence;
            write_log_pending(pending).await?;
            self.clear_completed_flush();
            if through >= target {
                break;
            }
        }
        Ok(())
    }

    /// Build a DataFusion session exposing a `logs` table over the on-disk
    /// Parquet directory unioned with the unflushed buffer, optionally
    /// capping the query's working memory. A limit makes a runaway aggregation or sort *error* instead of
    /// exhausting the host (OBS5).
    async fn session_with_memory_limit(
        &self,
        memory_limit_bytes: Option<usize>,
    ) -> Result<SessionContext, KetchupError> {
        // Read Parquet string columns as `Utf8`, not `Utf8View`, so on-disk
        // batches share the canonical `log_schema` with the in-memory buffer.
        let mut config = SessionConfig::new().set_bool(
            "datafusion.execution.parquet.schema_force_view_types",
            false,
        );
        if memory_limit_bytes.is_some() {
            // One partition, as Mayo's streaming session uses: a bounded
            // query shouldn't fan out over a thread per CPU (#2382).
            config = config.with_target_partitions(1);
        }
        let ctx = if let Some(limit) = memory_limit_bytes {
            let runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_limit(limit, 1.0)
                .build_arc()
                .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
            SessionContext::new_with_config_rt(config, runtime)
        } else {
            SessionContext::new_with_config(config)
        };
        let schema = Arc::new(log_schema());

        // On-disk logs: a streaming `ListingTable` over the Parquet directory
        // (M19), so a large archive is scanned incrementally and charged to the
        // memory pool — the old code `.collect()`ed every Parquet row into a
        // MemTable before planning, so the OBS5 limit covered only aggregation,
        // not the dominant base scan. An empty directory registers an empty
        // table so the union view below always resolves.
        // Listing the directory is a disk read: do it off the runtime (#1860).
        let listed = self.data_dir.clone();
        let has_parquet = tokio::task::spawn_blocking(move || dir_has_parquet(&listed))
            .await
            .unwrap_or(false);
        if has_parquet {
            let url = ListingTableUrl::parse(self.data_dir.to_string_lossy().as_ref())
                .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
            let options = ListingOptions::new(Arc::new(ParquetFormat::default()))
                .with_file_extension(".parquet");
            let listing = ListingTableConfig::new(url)
                .with_listing_options(options)
                .with_schema(schema.clone());
            let table = ListingTable::try_new(listing)
                .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
            ctx.register_table("logs_disk", Arc::new(table))
                .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
        } else {
            let empty = MemTable::try_new(schema.clone(), vec![vec![]])
                .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
            ctx.register_table("logs_disk", Arc::new(empty))
                .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
        }

        // A query keeps its own batch/range snapshot. A concurrent Parquet
        // rename must not make the same pending rows appear on disk and in
        // memory, even if the disk scan starts after that rename.
        let mut memory_batches = Vec::new();
        if let Some(batch) = self.buffer_to_batch()? {
            memory_batches.push(batch)
        }
        let disk_selection = if let Some(pending) = &self.pending {
            memory_batches.push(pending.batch.clone());
            let sequence = pending
                .batch
                .column_by_name("sequence")
                .and_then(|column| column.as_any().downcast_ref::<UInt64Array>())
                .ok_or_else(|| {
                    KetchupError::Io(std::io::Error::other(
                        "pending log batch has no u64 sequence column",
                    ))
                })?;
            format!(
                "SELECT * FROM logs_disk WHERE sequence < {} OR sequence > {}",
                sequence.value(0),
                sequence.value(sequence.len() - 1)
            )
        } else {
            "SELECT * FROM logs_disk".to_owned()
        };
        let buffer_table = MemTable::try_new(schema.clone(), vec![memory_batches])
            .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
        ctx.register_table("logs_buffer", Arc::new(buffer_table))
            .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
        ctx.sql(&format!(
            "CREATE VIEW logs AS {disk_selection} UNION ALL SELECT * FROM logs_buffer"
        ))
        .await
        .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
        Ok(ctx)
    }

    /// What one query reads, captured now: the Parquet directory and a
    /// copy of the unflushed lines, as a session limited to
    /// [`LOG_SQL_MEMORY_LIMIT_BYTES`]. Take it in one statement, so the
    /// store's read guard is dropped at the semicolon, then query it holding
    /// nothing:
    ///
    /// ```ignore
    /// let snapshot = log_store.read().await.snapshot().await?;
    /// let entries = snapshot.query_with("web", "default", &filter).await?;
    /// ```
    ///
    /// The log drain asks for the write lock once per line, and tokio's
    /// `RwLock` is fair, so a query that held the guard stalled ingestion
    /// and every read queued behind it (#2449).
    pub async fn snapshot(&self) -> Result<LogSnapshot, KetchupError> {
        Ok(LogSnapshot {
            ctx: self
                .session_with_memory_limit(Some(LOG_SQL_MEMORY_LIMIT_BYTES))
                .await?,
        })
    }

    /// See [`LogSnapshot::query_sql_json_bounded`].
    pub async fn query_sql_json_bounded(
        &self,
        sql: &str,
    ) -> Result<Vec<serde_json::Value>, KetchupError> {
        self.snapshot().await?.query_sql_json_bounded(sql).await
    }

    /// See [`LogSnapshot::query_sql`].
    pub async fn query_sql(&self, sql: &str) -> Result<Vec<LogEntry>, KetchupError> {
        self.snapshot().await?.query_sql(sql).await
    }

    /// See [`LogSnapshot::query`].
    pub async fn query(
        &self,
        app: &str,
        namespace: &str,
        start: Option<u64>,
        end: Option<u64>,
        grep: Option<&str>,
        tail: Option<usize>,
    ) -> Result<Vec<LogEntry>, KetchupError> {
        self.snapshot()
            .await?
            .query(app, namespace, start, end, grep, tail)
            .await
    }

    /// See [`LogSnapshot::query_with`].
    pub async fn query_with(
        &self,
        app: &str,
        namespace: &str,
        filter: &LogFilter,
    ) -> Result<Vec<LogEntry>, KetchupError> {
        self.snapshot()
            .await?
            .query_with(app, namespace, filter)
            .await
    }
}

/// What [`LogStore::snapshot`] captured: the session one query runs on,
/// independent of the store's lock.
pub struct LogSnapshot {
    ctx: SessionContext,
}

impl LogSnapshot {
    /// Query logs using SQL under safety bounds (OBS5).
    ///
    /// The public `/v1/logs/sql` endpoint used to hand `?q=` straight to
    /// DataFusion with no guardrail. This method:
    ///
    /// - accepts only a read-only `SELECT`/`WITH` query (no `INSERT`,
    ///   `CREATE`, `DROP`, `COPY`, …), so the endpoint can't mutate anything;
    /// - runs against a session that registers only the `logs` table, so a
    ///   reference to any other table fails to plan rather than reading it;
    /// - caps the rows returned to [`MAX_LOG_SQL_ROWS`] by wrapping the query
    ///   in an outer `LIMIT`; and
    /// - runs under a [`LOG_SQL_MEMORY_LIMIT_BYTES`] working-memory limit, so a
    ///   runaway aggregation errors rather than exhausting the host.
    pub async fn query_sql_json_bounded(
        &self,
        sql: &str,
    ) -> Result<Vec<serde_json::Value>, KetchupError> {
        let ctx = &self.ctx;

        // Reject non-read statements up front, before planning, so an error
        // message names the problem clearly.
        let trimmed = sql.trim_start();
        let head = trimmed
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        if head != "SELECT" && head != "WITH" {
            return Err(KetchupError::QueryRejected {
                reason: "only read-only SELECT/WITH queries are allowed".to_string(),
            });
        }

        // `logs` is the only table this session registers, so any reference to
        // another table fails to plan below — a query can't escape the log
        // table to read other data. Cap the result set by wrapping the query
        // in an outer LIMIT, which bounds rows regardless of the inner query.
        let bounded = format!("SELECT * FROM ({trimmed}) AS bounded LIMIT {MAX_LOG_SQL_ROWS}");
        let batches = within_deadline(LOG_QUERY_DEADLINE, async {
            ctx.sql(&bounded)
                .await
                .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?
                .collect()
                .await
                .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))
        })
        .await?;

        Ok(batches_to_json(&batches))
    }

    /// Query logs using SQL, returning structured LogEntry results.
    ///
    /// The query must select at least `timestamp`, `stream` and `line`; see
    /// [`batches_to_entries`] for how the optional columns are read.
    ///
    /// The query runs under [`LOG_SQL_MEMORY_LIMIT_BYTES`] of working memory
    /// and is refused after [`LOG_QUERY_DEADLINE`] (#2382).
    pub async fn query_sql(&self, sql: &str) -> Result<Vec<LogEntry>, KetchupError> {
        let ctx = &self.ctx;
        let batches = within_deadline(LOG_QUERY_DEADLINE, async {
            ctx.sql(sql)
                .await
                .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?
                .collect()
                .await
                .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))
        })
        .await?;
        batches_to_entries(&batches)
    }

    /// Query one app's logs by time range and grep pattern, oldest first.
    /// See [`Self::query_with`].
    pub async fn query(
        &self,
        app: &str,
        namespace: &str,
        start: Option<u64>,
        end: Option<u64>,
        grep: Option<&str>,
        tail: Option<usize>,
    ) -> Result<Vec<LogEntry>, KetchupError> {
        let filter = LogFilter {
            start,
            end,
            grep: grep.map(str::to_string),
            instance: None,
            stream: None,
            tail,
        };
        self.query_with(app, namespace, &filter).await
    }

    /// Query one app's logs through `filter`, oldest first.
    ///
    /// Rows come back in ingest order (`sequence`), which is emission order
    /// per instance. Only the newest [`query_row_limit`] matching rows come
    /// back, still oldest first: `tail` of them, or
    /// [`DEFAULT_LOG_QUERY_ROWS`] without one (#2382). `grep` is a regular
    /// expression; one that doesn't compile is refused before any query
    /// runs.
    pub async fn query_with(
        &self,
        app: &str,
        namespace: &str,
        filter: &LogFilter,
    ) -> Result<Vec<LogEntry>, KetchupError> {
        // M1: escape single quotes so an app/namespace/grep param can't
        // break out of the SQL string literal and read other tenants' logs.
        let app = escape_sql_literal(app);
        let namespace = escape_sql_literal(namespace);
        let mut conditions = vec![
            format!("app = '{app}'"),
            format!("namespace = '{namespace}'"),
        ];
        if let Some(s) = filter.start {
            conditions.push(format!("timestamp >= {s}"));
        }
        if let Some(e) = filter.end {
            conditions.push(format!("timestamp <= {e}"));
        }
        if let Some(g) = &filter.grep {
            validate_grep(g)?;
            let g = escape_sql_literal(g);
            conditions.push(format!("regexp_like(line, '{g}')"));
        }
        if let Some(instance) = &filter.instance {
            let instance = escape_sql_literal(instance);
            conditions.push(format!("instance = '{instance}'"));
        }
        if let Some(stream) = filter.stream {
            conditions.push(format!("stream = '{}'", stream.as_str()));
        }

        let where_clause = conditions.join(" AND ");
        let select = format!(
            "SELECT timestamp, app, namespace, stream, line, sequence, instance \
             FROM logs WHERE {where_clause}"
        );
        // Every query takes the newest rows, then puts them back in order:
        // without a limit, one request sorted the app's whole history in
        // memory (#2382).
        let limit = query_row_limit(filter.tail);
        let sql = format!(
            "SELECT * FROM ({select} ORDER BY sequence DESC LIMIT {limit}) AS tailed \
             ORDER BY sequence"
        );
        self.query_sql(&sql).await
    }
}

/// What a log query keeps. Every field narrows the result; the default keeps
/// the newest [`DEFAULT_LOG_QUERY_ROWS`] lines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogFilter {
    /// Seconds since the epoch, inclusive.
    pub start: Option<u64>,
    /// Seconds since the epoch, inclusive.
    pub end: Option<u64>,
    /// A regular expression a line must match somewhere.
    pub grep: Option<String>,
    /// Only this instance's lines (`default__web-0`).
    pub instance: Option<String>,
    /// Only the lines written to this stream.
    pub stream: Option<LogStream>,
    /// Only the newest N matching lines. Without it a query returns the
    /// newest [`DEFAULT_LOG_QUERY_ROWS`]; above [`MAX_LOG_QUERY_ROWS`] it
    /// is clamped.
    pub tail: Option<usize>,
}

/// Refuse a `grep` pattern that won't compile, with the reason, before it
/// reaches the query engine (whose error would read as a server fault).
pub fn validate_grep(pattern: &str) -> Result<(), KetchupError> {
    regex::Regex::new(pattern)
        .map(|_| ())
        .map_err(|error| KetchupError::QueryRejected {
            reason: format!("grep pattern {pattern:?} isn't a valid regular expression: {error}"),
        })
}

const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// Wall-clock nanoseconds since the Unix epoch, saturating far in the future.
fn now_nanos() -> u64 {
    let since_epoch = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since_epoch.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store() -> (LogStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = LogStore::new(dir.path().to_path_buf());
        (store, dir)
    }

    /// OBS7: a clean shutdown must flush whatever the buffer still holds, so
    /// the last lines survive a restart instead of being dropped.
    #[tokio::test]
    async fn flush_shared_persists_the_buffer_on_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(tokio::sync::RwLock::new(LogStore::new(
            dir.path().to_path_buf(),
        )));
        store.write().await.append_at(
            1,
            "web",
            "default",
            LogStream::Stdout,
            "last line before stop",
        );

        assert!(flush_shared(&store).await.unwrap(), "buffer should flush");
        assert_eq!(store.read().await.buffer_len(), 0);

        // A fresh store over the same dir sees the flushed line.
        let reopened = LogStore::new(dir.path().to_path_buf());
        let results = reopened
            .query("web", "default", None, None, None, None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].line, "last line before stop");
    }

    #[tokio::test]
    async fn flush_shared_reports_empty_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(tokio::sync::RwLock::new(LogStore::new(
            dir.path().to_path_buf(),
        )));
        assert!(!flush_shared(&store).await.unwrap(), "nothing to flush");
    }

    #[test]
    fn the_newest_line_time_follows_ingestion() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = LogStore::new(dir.path().to_path_buf());
        assert_eq!(store.newest_line_unix_ms(), None);
        store.append_at(1_700_000_000, "web", "default", LogStream::Stdout, "one");
        assert_eq!(store.newest_line_unix_ms(), Some(1_700_000_000_000));
        store.append_at(1_700_000_005, "web", "default", LogStream::Stdout, "two");
        assert_eq!(store.newest_line_unix_ms(), Some(1_700_000_005_000));
    }

    #[tokio::test]
    async fn append_and_query_without_flush() {
        let (mut store, _dir) = test_store();
        store.append_at(1000, "web", "default", LogStream::Stdout, "hello world");

        let results = store
            .query("web", "default", None, None, None, None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].line, "hello world");
        assert_eq!(results[0].timestamp, 1000);
    }

    // --- OBS5: bounded raw-log SQL ----------------------------------------

    #[tokio::test]
    async fn bounded_sql_runs_a_plain_select() {
        let (mut store, _dir) = test_store();
        store.append_at(1, "web", "default", LogStream::Stdout, "hello");
        let rows = store
            .query_sql_json_bounded("SELECT line FROM logs")
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["line"], "hello");
    }

    #[tokio::test]
    async fn bounded_sql_rejects_non_select() {
        let (store, _dir) = test_store();
        for sql in [
            "DROP TABLE logs",
            "INSERT INTO logs VALUES (1,'a','b','stdout','x')",
            "CREATE TABLE evil AS SELECT * FROM logs",
        ] {
            let err = store.query_sql_json_bounded(sql).await.unwrap_err();
            assert!(
                matches!(err, KetchupError::QueryRejected { .. }),
                "{sql} was not rejected: {err:?}"
            );
        }
    }

    /// A query naming any table other than `logs` must fail — whether the
    /// bounded validator rejects it, or DataFusion refuses to plan an
    /// unregistered table. Either way it must NOT return that table's data.
    #[tokio::test]
    async fn bounded_sql_rejects_other_tables() {
        let (store, _dir) = test_store();
        for sql in [
            "SELECT * FROM information_schema.tables",
            "SELECT * FROM secrets",
        ] {
            assert!(
                store.query_sql_json_bounded(sql).await.is_err(),
                "{sql} was not rejected"
            );
        }
    }

    #[tokio::test]
    async fn bounded_sql_runs_a_join_and_aggregate_over_logs_only() {
        let (mut store, _dir) = test_store();
        store.append_at(1, "web", "default", LogStream::Stdout, "a");
        store.append_at(2, "web", "default", LogStream::Stdout, "b");
        // A self-referential query over `logs` (a CTE) still plans and runs.
        let rows = store
            .query_sql_json_bounded(
                "WITH c AS (SELECT app, COUNT(*) n FROM logs GROUP BY app) SELECT app, n FROM c",
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["n"], 2);
    }

    #[tokio::test]
    async fn bounded_sql_caps_returned_rows() {
        let (mut store, _dir) = test_store();
        // More rows than the cap; an unbounded SELECT would return them all.
        for i in 0..(MAX_LOG_SQL_ROWS as u64 + 500) {
            store.append_at(i, "web", "default", LogStream::Stdout, "row");
        }
        let rows = store
            .query_sql_json_bounded("SELECT timestamp FROM logs")
            .await
            .unwrap();
        assert_eq!(
            rows.len(),
            MAX_LOG_SQL_ROWS,
            "row cap not enforced (got {} rows)",
            rows.len()
        );
    }

    #[test]
    fn escape_sql_literal_doubles_quotes() {
        assert_eq!(escape_sql_literal("web"), "web");
        assert_eq!(escape_sql_literal("a' OR '1'='1"), "a'' OR ''1''=''1");
    }

    /// M1: an injection payload in the app filter must not read another
    /// tenant's logs.
    #[tokio::test]
    async fn query_app_injection_is_neutralised() {
        let (mut store, _dir) = test_store();
        store.append_at(1, "secret", "prod", LogStream::Stdout, "top secret");

        let results = store
            .query("x' OR '1'='1", "default", None, None, None, None)
            .await
            .unwrap();
        assert!(results.is_empty(), "SQL injection leaked logs: {results:?}");
    }

    #[tokio::test]
    async fn reopen_reads_persisted_logs_without_clobbering() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = LogStore::new(dir.path().to_path_buf());
            store.append_at(1, "web", "default", LogStream::Stdout, "first");
            store.flush().await.unwrap();
            store.append_at(2, "web", "default", LogStream::Stdout, "second");
            store.flush().await.unwrap();
        }

        // Reopen over the same dir: prior logs are queryable, files untouched.
        let mut store = LogStore::new(dir.path().to_path_buf());
        let results = store
            .query("web", "default", None, None, None, None)
            .await
            .unwrap();
        assert_eq!(
            results.len(),
            2,
            "persisted logs not reloaded after restart"
        );

        store.append_at(3, "web", "default", LogStream::Stdout, "third");
        store.flush().await.unwrap();
        let files = std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|x| x == "parquet")
            })
            .count();
        assert_eq!(files, 3, "restart clobbered an existing log file");
    }

    /// V02 soak regression: `relish logs --tail N` must return the newest N
    /// lines, oldest first, even when they all share one second and straddle
    /// several Parquet files and the unflushed buffer.
    #[tokio::test]
    async fn tail_returns_the_newest_lines_in_emission_order() {
        let (mut store, _dir) = test_store();
        for i in 0..30 {
            store.append_at(
                7,
                "writer",
                "default",
                LogStream::Stdout,
                &format!("ACK {i}"),
            );
            if i % 8 == 7 {
                store.flush().await.unwrap();
            }
        }

        let lines: Vec<String> = store
            .query("writer", "default", None, None, None, Some(10))
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.line)
            .collect();
        let expected: Vec<String> = (20..30).map(|i| format!("ACK {i}")).collect();
        assert_eq!(lines, expected);
    }

    /// #1493's shape: a quiet app beside a chatty one, an hour of flushes. A
    /// quiet app's rows are a sliver of each file, and the row groups of the
    /// busy one split every flush, yet its tail must follow every flush.
    #[tokio::test]
    async fn tail_follows_a_quiet_app_through_many_flushes() {
        let (mut store, _dir) = test_store();
        let mut acks = 0;
        for flush in 0..40u64 {
            let time = 1_793_000_000 + flush * 60;
            // Past LOG_ROW_GROUP_SIZE, so a flush holds several row groups.
            for line in 0..9_000 {
                store.append_at(
                    time,
                    "spam",
                    "default",
                    LogStream::Stdout,
                    &format!("{line}"),
                );
            }
            for _ in 0..7 {
                acks += 1;
                let line = format!("ACK {acks}");
                store.append_at(time, "writer", "default", LogStream::Stdout, &line);
            }
            store.flush().await.unwrap();

            let tail = store
                .query("writer", "default", None, None, None, Some(20))
                .await
                .unwrap();
            let oldest = (acks - 19_i32).max(1);
            let newest: Vec<String> = (oldest..=acks).map(|n| format!("ACK {n}")).collect();
            assert_eq!(lines(&tail), newest, "after flush {flush}");
        }
    }

    /// The newest lines sit in the buffer, or in a batch still being written.
    /// A tail straddles both and the Parquet files behind them, with no line
    /// twice and none missing.
    #[tokio::test]
    async fn tail_crosses_parquet_a_flush_in_flight_and_the_buffer() {
        let (mut store, _dir) = test_store();
        let add = |store: &mut LogStore, from: u32, to: u32| {
            for n in from..=to {
                store.append_at(
                    7,
                    "writer",
                    "default",
                    LogStream::Stdout,
                    &format!("ACK {n}"),
                );
            }
        };
        add(&mut store, 1, 10);
        store.flush().await.unwrap();
        add(&mut store, 11, 20);
        store.flush().await.unwrap();
        add(&mut store, 21, 25);
        let in_flight = store.take_flush_batch().unwrap().unwrap();
        add(&mut store, 26, 30);

        let expected: Vec<String> = (16..=30).map(|n| format!("ACK {n}")).collect();
        let tail = store
            .query("writer", "default", None, None, None, Some(15))
            .await
            .unwrap();
        assert_eq!(lines(&tail), expected, "with the batch unwritten");

        write_log_pending(in_flight).await.unwrap();
        let tail = store
            .query("writer", "default", None, None, None, Some(15))
            .await
            .unwrap();
        assert_eq!(lines(&tail), expected, "with the batch on disk");
    }

    /// Disk pressure prunes the oldest files under a live store. What's left
    /// still ends at the newest line.
    #[tokio::test]
    async fn tail_survives_the_oldest_files_being_pruned() {
        let (mut store, dir) = test_store();
        for n in 1..=30 {
            store.append_at(
                n,
                "writer",
                "default",
                LogStream::Stdout,
                &format!("ACK {n}"),
            );
            if n % 10 == 0 {
                store.flush().await.unwrap();
            }
        }
        std::fs::remove_file(dir.path().join("logs_000000.parquet")).unwrap();

        let tail = store
            .query("writer", "default", None, None, None, Some(3))
            .await
            .unwrap();
        assert_eq!(lines(&tail), ["ACK 28", "ACK 29", "ACK 30"]);
    }

    /// A writer logging ten lines a second puts ten rows under every
    /// one-second timestamp. Sorting on the timestamp alone left their order
    /// to DataFusion, which interleaved Parquet files (`ACK 968, 974, 969`).
    #[tokio::test]
    async fn lines_within_one_second_keep_emission_order_across_flushes() {
        let (mut store, _dir) = test_store();
        for i in 0..200 {
            store.append_at(
                7,
                "writer",
                "default",
                LogStream::Stdout,
                &format!("ACK {i}"),
            );
            if i % 9 == 8 {
                store.flush().await.unwrap();
            }
        }

        let lines: Vec<String> = store
            .query("writer", "default", None, None, None, None)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.line)
            .collect();
        let expected: Vec<String> = (0..200).map(|i| format!("ACK {i}")).collect();
        assert_eq!(lines, expected);
    }

    /// Small limits so a test can fill the buffer with a handful of lines.
    fn tiny_limits() -> BufferLimits {
        BufferLimits {
            max_rows: 2,
            max_bytes: usize::MAX,
            flush_rows: 3,
            flush_bytes: usize::MAX,
        }
    }

    /// Flushes ran only once a minute, so a burst of more than a million
    /// lines inside one minute overflowed the buffer on a healthy disk. A
    /// busy buffer now asks to be flushed straight away.
    #[tokio::test]
    async fn a_busy_buffer_asks_for_an_early_flush() {
        let (mut store, _dir) = test_store();
        store.limits = BufferLimits {
            max_rows: 100,
            ..tiny_limits()
        };
        store.ingest_at(1, &record("default__web-0", "one"));
        store.ingest_at(2, &record("default__web-0", "two"));
        assert!(!store.flush_wanted());
        store.ingest_at(3, &record("default__web-0", "three"));
        assert!(store.flush_wanted());
        store.flush().await.unwrap();
        assert!(!store.flush_wanted());
    }

    /// The cap counted rows, so a million long lines could hold gigabytes.
    /// It counts bytes too, and still keeps the newest lines.
    #[test]
    fn the_buffer_is_capped_by_bytes_as_well_as_rows() {
        let (mut store, _dir) = test_store();
        store.limits = BufferLimits {
            max_rows: usize::MAX,
            max_bytes: 64 * 1024,
            flush_rows: usize::MAX,
            flush_bytes: usize::MAX,
        };
        let long = "x".repeat(4096);
        for n in 0..100 {
            store.ingest_at(n, &record("default__web-0", &format!("{n} {long}")));
        }
        assert!(store.buffer_bytes <= 64 * 1024, "{}", store.buffer_bytes);
        assert!(store.buffer_len() < 100);
        assert!(store.buffer.back().unwrap().line.starts_with("99 "));
    }

    /// A burst that outruns flushing sheds the oldest buffered lines. They
    /// are a counted loss, not a silent one (#2057): the instance's own log
    /// says how many lines went missing where they went missing, and the
    /// store counts them.
    #[tokio::test]
    async fn shed_lines_are_counted_and_marked_in_the_instance_log() {
        let dir = tempfile::tempdir().unwrap();
        let capture = capture_file(&dir, "chatty.stdout");
        let mut store = LogStore::new(dir.path().join("logs"));
        store.limits = tiny_limits();
        assert!(store.ingest(&writer_line(&capture, 1)));
        assert!(store.ingest(&writer_line(&capture, 2)));
        store.flush().await.unwrap();
        // Lines 3, 4 and 5 are shed to keep two rows.
        for n in 3..=7 {
            assert!(store.ingest(&writer_line(&capture, n)));
        }
        store.flush().await.unwrap();

        assert_eq!(
            writer_lines(&store).await,
            [
                "ACK 0001",
                "ACK 0002",
                "3 log lines dropped: the log store fell behind",
                "ACK 0006",
                "ACK 0007",
            ]
        );
        assert_eq!(store.dropped_lines(), 3);
    }

    /// #2450: a full buffer shed its oldest line with `Vec::drain`, which
    /// moved every other line down, under the write lock and once per
    /// ingested line. Shedding now moves nothing, and keeps the newest.
    #[tokio::test]
    async fn shedding_from_a_full_log_buffer_moves_nothing_and_keeps_the_newest() {
        let (mut store, _dir) = test_store();
        store.limits = BufferLimits {
            max_rows: 100,
            max_bytes: usize::MAX,
            flush_rows: usize::MAX,
            flush_bytes: usize::MAX,
        };
        for n in 1..=250 {
            store.append_at(n, "web", "default", LogStream::Stdout, &format!("{n}"));
        }
        assert_eq!(store.buffer_len(), 100);
        store.flush().await.unwrap();
        let entries = store
            .query("web", "default", None, None, None, None)
            .await
            .unwrap();
        let kept: Vec<&str> = entries
            .iter()
            .map(|entry| entry.line.as_str())
            .filter(|line| !line.contains("dropped"))
            .collect();
        let expected: Vec<String> = (151..=250).map(|n| n.to_string()).collect();
        assert_eq!(kept, expected);
    }

    /// The first fix held a capture's checkpoint at the first shed line for
    /// the rest of Bun's life. A restart then stored every later line a
    /// second time, and the capture was never reclaimed past that point. A
    /// shed line is now a counted loss, and the checkpoint moves on.
    #[tokio::test]
    async fn a_restart_after_a_shed_stores_nothing_twice() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let capture = capture_file(&dir, "chatty.stdout");
        let mut store = LogStore::new(logs.clone());
        store.limits = tiny_limits();
        for n in 1..=7 {
            assert!(store.ingest(&writer_line(&capture, n)));
        }
        store.flush().await.unwrap();
        let before = writer_lines(&store).await;
        drop(store);

        let mut reopened = LogStore::new(logs);
        assert_eq!(
            reopened.capture_offsets().0.get(&capture),
            Some(&(7 * LINE_BYTES))
        );
        // A forwarder that re-reads the capture stores nothing again.
        for n in 1..=7 {
            assert!(!reopened.ingest(&writer_line(&capture, n)), "line {n}");
        }
        reopened.flush().await.unwrap();
        assert_eq!(writer_lines(&reopened).await, before);
    }

    /// A shed must not stop the capture reclaim: the first fix pinned the
    /// checkpoint at the first shed line, so the capture grew for good.
    #[tokio::test]
    async fn the_capture_is_reclaimed_after_a_shed() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = captures.path().join("spammer.stdout");
        let line = "spam the quick brown fox jumps over the lazy dog\n";
        let contents = line.repeat(4 * 1024 * 1024 / line.len());
        std::fs::write(&file, &contents).unwrap();
        let allocated = || std::fs::metadata(&file).unwrap().blocks() * 512;
        let mut store = LogStore::new(directory.path().to_path_buf());
        // Far fewer rows than the capture holds, so most of it is shed.
        store.limits = BufferLimits {
            max_rows: 1000,
            ..BufferLimits::DEFAULT
        };
        let mut reader =
            crate::grill::capture::CaptureReader::new(LogStream::Stdout, Some(file.clone()));
        loop {
            let bytes = reader.read_chunk().await.unwrap();
            if bytes.is_empty() {
                break;
            }
            for line in reader.push(&bytes) {
                store.ingest_at(
                    100,
                    &crate::ketchup::types::LogRecord {
                        app: "spammer".into(),
                        namespace: "default".into(),
                        instance: "spammer-0".into(),
                        stream: line.stream,
                        line: line.line,
                        position: line.position,
                    },
                );
            }
        }
        assert!(store.dropped_lines() > 0, "the test must shed");

        store.flush().await.unwrap();

        assert!(
            allocated() <= crate::grill::capture::RETAINED_CAPTURE_BYTES + 256 * 1024,
            "{} bytes of the capture are still allocated",
            allocated()
        );
    }

    #[tokio::test]
    async fn the_checkpoint_forgets_captures_whose_files_are_gone() {
        // #1417: every singleton job that printed added its capture file to
        // the checkpoint, and only a restart dropped the files its retired
        // instance had deleted. A node running thousands of such jobs held
        // them all, and cloned and serialised them on every flush.
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let mut store = LogStore::new(logs.clone());
        let kept = capture_file(&dir, "kept.stdout");
        assert!(store.ingest(&writer_line(&kept, 1)));
        let mut retired = Vec::new();
        for job in 0..200 {
            let capture = capture_file(&dir, &format!("job-{job}.stdout"));
            assert!(store.ingest(&writer_line(&capture, 1)));
            retired.push(capture);
        }
        for capture in &retired {
            std::fs::remove_file(capture).unwrap();
        }
        store.flush().await.unwrap();
        // The capture that is still there keeps moving on.
        assert!(store.ingest(&writer_line(&kept, 2)));
        store.flush().await.unwrap();

        let offsets = store.capture_offsets();
        assert_eq!(offsets.0.keys().collect::<Vec<_>>(), vec![&kept]);
        assert_eq!(offsets.1.keys().collect::<Vec<_>>(), vec![&kept]);
        let saved: IngestCheckpoint =
            serde_json::from_slice(&std::fs::read(logs.join(CHECKPOINT_FILE)).unwrap()).unwrap();
        assert_eq!(saved.offsets.keys().collect::<Vec<_>>(), vec![&kept]);
        assert_eq!(saved.offsets.get(&kept), Some(&(2 * LINE_BYTES)));
    }

    /// A line the writer app printed, as the forwarder hands it over: `ACK n`
    /// is the n-th line of `file`, and every line is `LINE_BYTES` long.
    fn writer_line(file: &std::path::Path, n: u64) -> crate::ketchup::types::LogRecord {
        crate::ketchup::types::LogRecord {
            app: "writer".to_string(),
            namespace: "default".to_string(),
            instance: "writer-0".to_string(),
            stream: LogStream::Stdout,
            line: format!("ACK {n:04}"),
            position: Some(crate::ketchup::types::CapturePosition {
                file: file.to_path_buf(),
                end_offset: n * LINE_BYTES,
                identity: std::fs::metadata(file)
                    .ok()
                    .map(|metadata| FileIdentity::of(&metadata)),
            }),
        }
    }

    const LINE_BYTES: u64 = "ACK 0000\n".len() as u64;

    /// Lines a test capture file holds: more than any test ingests.
    const CAPTURE_LINES: u64 = 16;

    /// A capture file holding `CAPTURE_LINES` writer lines, so the
    /// checkpoint doesn't forget it as deleted or truncated.
    fn capture_file(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        let path = dir.path().join(name);
        let lines: String = (1..=CAPTURE_LINES)
            .map(|n| format!("ACK {n:04}\n"))
            .collect();
        std::fs::write(&path, lines).unwrap();
        path
    }

    async fn writer_lines(store: &LogStore) -> Vec<String> {
        store
            .query("writer", "default", None, None, None, None)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.line)
            .collect()
    }

    fn acks(range: std::ops::RangeInclusive<u64>) -> Vec<String> {
        range.map(|n| format!("ACK {n:04}")).collect()
    }

    /// V02 soak regression: after a SIGKILLed or powered-off Bun came back,
    /// the forwarder re-read every adopted container's capture file from the
    /// start and the store took all of it again under new timestamps, so
    /// hour-old lines showed up as the newest.
    #[tokio::test]
    async fn restart_does_not_reingest_lines_already_flushed() {
        let dir = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = capture_file(&captures, "writer.stdout");
        {
            let mut store = LogStore::new(dir.path().to_path_buf());
            for n in 1..=10 {
                assert!(store.ingest_at(100, &writer_line(&file, n)));
            }
            store.flush().await.unwrap();
        }

        // The restarted agent replays the whole file, then new output follows.
        let mut store = LogStore::new(dir.path().to_path_buf());
        for n in 1..=10 {
            assert!(
                !store.ingest_at(4_000, &writer_line(&file, n)),
                "line {n} was ingested twice"
            );
        }
        for n in 11..=12 {
            assert!(store.ingest_at(4_000, &writer_line(&file, n)));
        }

        assert_eq!(writer_lines(&store).await, acks(1..=12));
        let tail = store
            .query("writer", "default", None, None, None, Some(1))
            .await
            .unwrap();
        assert_eq!(tail[0].line, "ACK 0012");
    }

    /// Lines still in the buffer when the node died never reached Parquet,
    /// so the replay after the restart must store them rather than skip them.
    #[tokio::test]
    async fn lines_lost_with_the_buffer_are_ingested_again_after_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = capture_file(&captures, "writer.stdout");
        {
            let mut store = LogStore::new(dir.path().to_path_buf());
            for n in 1..=5 {
                store.ingest_at(100, &writer_line(&file, n));
            }
            store.flush().await.unwrap();
            for n in 6..=8 {
                store.ingest_at(100, &writer_line(&file, n));
            }
            // Power cut: dropped without a flush.
        }

        let mut store = LogStore::new(dir.path().to_path_buf());
        let stored: Vec<bool> = (1..=8)
            .map(|n| store.ingest_at(200, &writer_line(&file, n)))
            .collect();
        assert_eq!(
            stored,
            vec![false, false, false, false, false, true, true, true]
        );
        assert_eq!(writer_lines(&store).await, acks(1..=8));
    }

    /// A restarted instance writes a new capture file (a new generation), so
    /// the old file's offsets say nothing about it.
    #[tokio::test]
    async fn a_new_capture_file_starts_from_its_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let old = capture_file(&captures, "generation-1.stdout");
        let new = capture_file(&captures, "generation-2.stdout");
        let mut store = LogStore::new(dir.path().to_path_buf());
        for n in 1..=3 {
            store.ingest_at(100, &writer_line(&old, n));
        }
        store.flush().await.unwrap();

        let mut store = LogStore::new(dir.path().to_path_buf());
        assert!(store.ingest_at(200, &writer_line(&new, 1)));
    }

    /// Sequence order must survive a restart even if the clock stepped back
    /// while the node was down, or the newest lines would sort first.
    #[tokio::test]
    async fn sequence_keeps_rising_across_a_restart_when_the_clock_steps_back() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = LogStore::new(dir.path().to_path_buf());
            store.append_at(1_000, "writer", "default", LogStream::Stdout, "ACK 0001");
            store.flush().await.unwrap();
        }
        let mut store = LogStore::new(dir.path().to_path_buf());
        store.append_at(5, "writer", "default", LogStream::Stdout, "ACK 0002");

        assert_eq!(writer_lines(&store).await, acks(1..=2));
    }

    /// A torn or hand-edited checkpoint must not stop the node logging; the
    /// worst case is ingesting some lines a second time.
    #[tokio::test]
    async fn unreadable_checkpoint_opens_an_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = capture_file(&captures, "writer.stdout");
        std::fs::write(dir.path().join(CHECKPOINT_FILE), b"{\"last_seq").unwrap();

        let mut store = LogStore::new(dir.path().to_path_buf());
        assert!(store.ingest_at(100, &writer_line(&file, 1)));
        assert_eq!(writer_lines(&store).await, acks(1..=1));
    }

    /// Each flush replaces the checkpoint wholesale through a temp file and a
    /// rename, so no temp file is left behind and the file on disk is always
    /// one complete checkpoint.
    #[tokio::test]
    async fn flush_replaces_the_checkpoint_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = capture_file(&captures, "writer.stdout");
        let mut store = LogStore::new(dir.path().to_path_buf());
        for n in 1..=2 {
            store.ingest_at(100, &writer_line(&file, n));
            store.flush().await.unwrap();
        }

        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| !name.ends_with(".parquet"))
            .collect();
        assert_eq!(names, vec![CHECKPOINT_FILE.to_string()]);
        let saved: IngestCheckpoint =
            serde_json::from_slice(&std::fs::read(dir.path().join(CHECKPOINT_FILE)).unwrap())
                .unwrap();
        assert_eq!(saved.offsets.get(&file), Some(&(2 * LINE_BYTES)));
        assert_eq!(saved.offsets, store.ingested.offsets);
        assert_eq!(saved.last_sequence, store.ingested.last_sequence);
        assert!(saved.files.contains_key(&file), "{saved:?}");
    }

    /// #308: a restarted store hands its forwarders the offsets it
    /// checkpointed, so they resume there instead of at byte 0.
    #[tokio::test]
    async fn a_reopened_store_offers_its_checkpointed_capture_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = capture_file(&captures, "writer.stdout");
        let mut store = LogStore::new(dir.path().to_path_buf());
        for n in 1..=3 {
            store.ingest_at(100, &writer_line(&file, n));
        }
        store.flush().await.unwrap();

        let store = LogStore::new(dir.path().to_path_buf());
        assert_eq!(store.capture_offsets().get(&file), Some(3 * LINE_BYTES));
    }

    /// A capture file cut shorter than its checkpoint (truncated, or
    /// rewritten in place) holds only new lines. The store forgets its
    /// offset, so the forwarder reads it from byte 0 and the store keeps
    /// every line it finds.
    #[tokio::test]
    async fn a_truncated_capture_file_is_read_again_from_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = capture_file(&captures, "writer.stdout");
        let mut store = LogStore::new(dir.path().to_path_buf());
        for n in 1..=3 {
            store.ingest_at(100, &writer_line(&file, n));
        }
        store.flush().await.unwrap();
        std::fs::write(&file, "ACK 0001\n").unwrap();

        let mut store = LogStore::new(dir.path().to_path_buf());
        assert_eq!(store.capture_offsets().get(&file), None);
        assert!(store.ingest_at(200, &writer_line(&file, 1)));
    }

    /// A capture file replaced under the same path (rotated) is a different
    /// file, even when it has grown past the old offset. The checkpoint's
    /// offset counted the old one, so the new one starts at byte 0.
    #[tokio::test]
    async fn a_rotated_capture_file_is_read_again_from_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = capture_file(&captures, "writer.stdout");
        let mut store = LogStore::new(dir.path().to_path_buf());
        for n in 1..=3 {
            store.ingest_at(100, &writer_line(&file, n));
        }
        store.flush().await.unwrap();
        // Keep the old inode alive so the new file can't reuse its number.
        let rotated = captures.path().join("writer.stdout.1");
        std::fs::rename(&file, &rotated).unwrap();
        capture_file(&captures, "writer.stdout");

        let mut store = LogStore::new(dir.path().to_path_buf());
        assert_eq!(store.capture_offsets().get(&file), None);
        assert!(store.ingest_at(200, &writer_line(&file, 1)));
    }

    #[tokio::test]
    async fn ingested_entries_keep_their_instance_and_stream() {
        let (mut store, _dir) = test_store();
        let mut record = writer_line(std::path::Path::new("/nonexistent/writer.stderr"), 1);
        record.stream = LogStream::Stderr;
        store.ingest_at(100, &record);
        store.flush().await.unwrap();
        store.append_at(101, "writer", "default", LogStream::Stdout, "from the node");

        let entries = store
            .query("writer", "default", None, None, None, None)
            .await
            .unwrap();
        assert_eq!(entries[0].instance.as_deref(), Some("writer-0"));
        assert_eq!(entries[0].stream, LogStream::Stderr);
        assert_eq!(entries[0].timestamp, 100);
        assert_eq!(entries[1].instance, None);
        assert!(entries[0].sequence < entries[1].sequence);
    }

    #[tokio::test]
    async fn query_after_flush() {
        let (mut store, _dir) = test_store();
        store.append_at(1000, "web", "default", LogStream::Stdout, "flushed line");
        store.flush().await.unwrap();

        let results = store
            .query("web", "default", None, None, None, None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].line, "flushed line");
    }

    #[tokio::test]
    async fn query_sees_flushed_and_unflushed() {
        let (mut store, _dir) = test_store();
        store.append_at(1, "web", "default", LogStream::Stdout, "old");
        store.flush().await.unwrap();
        store.append_at(2, "web", "default", LogStream::Stdout, "new");

        let results = store
            .query("web", "default", None, None, None, None)
            .await
            .unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].line, "old");
        assert_eq!(results[1].line, "new");
    }

    #[tokio::test]
    async fn query_filters_by_app() {
        let (mut store, _dir) = test_store();
        store.append_at(1, "web", "default", LogStream::Stdout, "web log");
        store.append_at(1, "api", "default", LogStream::Stdout, "api log");

        let results = store
            .query("web", "default", None, None, None, None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].line, "web log");
    }

    #[tokio::test]
    async fn query_filters_by_time_range() {
        let (mut store, _dir) = test_store();
        store.append_at(100, "web", "default", LogStream::Stdout, "early");
        store.append_at(200, "web", "default", LogStream::Stdout, "middle");
        store.append_at(300, "web", "default", LogStream::Stdout, "late");

        let results = store
            .query("web", "default", Some(150), Some(250), None, None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].line, "middle");
    }

    #[tokio::test]
    async fn query_with_grep() {
        let (mut store, _dir) = test_store();
        store.append_at(1, "web", "default", LogStream::Stdout, "INFO starting");
        store.append_at(2, "web", "default", LogStream::Stderr, "ERROR failed");
        store.append_at(3, "web", "default", LogStream::Stdout, "INFO ready");

        let results = store
            .query("web", "default", None, None, Some("ERROR"), None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].line.contains("ERROR"));
        assert_eq!(results[0].stream, LogStream::Stderr);
    }

    fn record(instance: &str, line: &str) -> super::super::types::LogRecord {
        super::super::types::LogRecord {
            app: "web".into(),
            namespace: "default".into(),
            instance: instance.into(),
            stream: LogStream::Stdout,
            line: line.into(),
            position: None,
        }
    }

    fn lines(entries: &[LogEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.line.as_str()).collect()
    }

    /// F07 part 2: `--grep` is a regular expression, as in grep itself.
    #[tokio::test]
    async fn grep_is_a_regular_expression() {
        let (mut store, _dir) = test_store();
        store.append_at(1, "web", "default", LogStream::Stdout, "GET /healthz 200");
        store.append_at(2, "web", "default", LogStream::Stdout, "GET /ready 200");
        store.append_at(3, "web", "default", LogStream::Stdout, "POST /orders 503");
        store.append_at(4, "web", "default", LogStream::Stdout, "it's fine");

        for (pattern, want) in [
            (
                "GET /(healthz|ready)",
                vec!["GET /healthz 200", "GET /ready 200"],
            ),
            (r"5\d\d$", vec!["POST /orders 503"]),
            ("it's", vec!["it's fine"]),
            ("orders", vec!["POST /orders 503"]),
        ] {
            let filter = LogFilter {
                grep: Some(pattern.into()),
                ..LogFilter::default()
            };
            let found = store.query_with("web", "default", &filter).await.unwrap();
            assert_eq!(lines(&found), want, "{pattern}");
        }
    }

    #[tokio::test]
    async fn an_invalid_grep_pattern_is_rejected() {
        let (store, _dir) = test_store();
        let filter = LogFilter {
            grep: Some("(unclosed".into()),
            ..LogFilter::default()
        };
        let error = store
            .query_with("web", "default", &filter)
            .await
            .unwrap_err();
        assert!(
            matches!(error, KetchupError::QueryRejected { .. }),
            "{error}"
        );
    }

    /// F07 part 2: `--instance` keeps one replica's lines.
    #[tokio::test]
    async fn query_filters_by_instance() {
        let (mut store, _dir) = test_store();
        store.ingest_at(1, &record("default__web-0", "from zero"));
        store.ingest_at(2, &record("default__web-1", "from one"));
        store.ingest_at(3, &record("default__web-0", "zero again"));

        let filter = LogFilter {
            instance: Some("default__web-0".into()),
            ..LogFilter::default()
        };
        let found = store.query_with("web", "default", &filter).await.unwrap();
        assert_eq!(lines(&found), ["from zero", "zero again"]);
    }

    /// F07 part 2: `--stream stderr` keeps the lines a workload wrote to
    /// stderr.
    #[tokio::test]
    async fn query_filters_by_stream() {
        let (mut store, _dir) = test_store();
        store.append_at(1, "web", "default", LogStream::Stdout, "all good");
        store.append_at(2, "web", "default", LogStream::Stderr, "panic: oh no");
        store.append_at(3, "web", "default", LogStream::Stdout, "still good");

        let filter = LogFilter {
            stream: Some(LogStream::Stderr),
            ..LogFilter::default()
        };
        let found = store.query_with("web", "default", &filter).await.unwrap();
        assert_eq!(lines(&found), ["panic: oh no"]);
        let filter = LogFilter {
            stream: Some(LogStream::Stdout),
            ..LogFilter::default()
        };
        let found = store.query_with("web", "default", &filter).await.unwrap();
        assert_eq!(lines(&found), ["all good", "still good"]);
    }

    #[test]
    fn stream_names_round_trip() {
        for stream in [LogStream::Stdout, LogStream::Stderr] {
            assert_eq!(LogStream::parse(stream.as_str()), Some(stream));
        }
        assert_eq!(LogStream::parse("stdin"), None);
    }

    /// `--until` is the existing `end`, inclusive.
    #[tokio::test]
    async fn query_stops_at_the_end_time() {
        let (mut store, _dir) = test_store();
        for second in 1..=4 {
            store.append_at(
                second,
                "web",
                "default",
                LogStream::Stdout,
                &format!("at {second}"),
            );
        }
        let filter = LogFilter {
            start: Some(2),
            end: Some(3),
            ..LogFilter::default()
        };
        let found = store.query_with("web", "default", &filter).await.unwrap();
        assert_eq!(lines(&found), ["at 2", "at 3"]);
    }

    #[tokio::test]
    async fn query_with_limit() {
        let (mut store, _dir) = test_store();
        for i in 0..10 {
            store.append_at(i, "web", "default", LogStream::Stdout, &format!("line {i}"));
        }

        let results = store
            .query("web", "default", None, None, None, Some(3))
            .await
            .unwrap();
        assert_eq!(results.len(), 3);
    }

    /// #2382: a query with no tail used to sort and return every line the
    /// app ever wrote. It now keeps the newest `DEFAULT_LOG_QUERY_ROWS`.
    #[tokio::test]
    async fn a_query_without_a_tail_returns_at_most_the_default_row_cap() {
        let (mut store, _dir) = test_store();
        for _ in 0..DEFAULT_LOG_QUERY_ROWS + 10 {
            store.append("web", "default", LogStream::Stdout, "x");
        }
        let newest = store.ingested.last_sequence;

        let entries = store
            .query_with("web", "default", &LogFilter::default())
            .await
            .unwrap();
        assert_eq!(entries.len(), DEFAULT_LOG_QUERY_ROWS);
        assert_eq!(entries.last().unwrap().sequence, newest, "newest kept");
        assert!(
            entries
                .windows(2)
                .all(|pair| pair[0].sequence < pair[1].sequence),
            "still oldest first"
        );
    }

    /// #2382: a tail above the maximum is clamped to it.
    #[test]
    fn a_tail_is_clamped_to_the_maximum() {
        assert_eq!(query_row_limit(None), DEFAULT_LOG_QUERY_ROWS);
        assert_eq!(query_row_limit(Some(5)), 5);
        assert_eq!(query_row_limit(Some(usize::MAX)), MAX_LOG_QUERY_ROWS);
    }

    /// #2382: a query that runs past its deadline is refused within it, as
    /// the caller's mistake, instead of holding the node until it ends.
    #[tokio::test]
    async fn a_query_past_its_deadline_is_refused_within_the_deadline() {
        let started = std::time::Instant::now();
        let result: Result<(), KetchupError> = within_deadline(
            std::time::Duration::from_millis(50),
            std::future::pending::<Result<(), KetchupError>>(),
        )
        .await;
        assert!(
            matches!(result, Err(KetchupError::QueryRejected { .. })),
            "{result:?}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn query_empty_store() {
        let (store, _dir) = test_store();
        let results = store
            .query("web", "default", None, None, None, None)
            .await
            .unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn flush_creates_parquet() {
        let (mut store, dir) = test_store();
        store.append_at(1, "web", "default", LogStream::Stdout, "test");
        store.flush().await.unwrap();

        let files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "parquet"))
            .collect();
        assert_eq!(files.len(), 1);
    }

    #[tokio::test]
    async fn flush_clears_buffer() {
        let (mut store, _dir) = test_store();
        store.append_at(1, "web", "default", LogStream::Stdout, "test");
        assert_eq!(store.buffer_len(), 1);
        store.flush().await.unwrap();
        assert_eq!(store.buffer_len(), 0);
    }

    #[tokio::test]
    async fn multiple_apps_filtered() {
        let (mut store, _dir) = test_store();
        store.append_at(1, "web", "prod", LogStream::Stdout, "web prod");
        store.append_at(1, "api", "prod", LogStream::Stdout, "api prod");
        store.append_at(1, "web", "staging", LogStream::Stdout, "web staging");

        let results = store
            .query("web", "prod", None, None, None, None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].line, "web prod");
    }

    #[tokio::test]
    async fn schema_has_seven_columns() {
        let schema = log_schema();
        assert_eq!(schema.fields().len(), 7);
        assert_eq!(schema.field(0).name(), "timestamp");
        assert_eq!(schema.field(1).name(), "app");
        assert_eq!(schema.field(2).name(), "namespace");
        assert_eq!(schema.field(3).name(), "stream");
        assert_eq!(schema.field(4).name(), "line");
        assert_eq!(schema.field(5).name(), "sequence");
        assert_eq!(schema.field(6).name(), "instance");
    }

    // --- Phase 12: ZSTD compression + bloom filters (archive path) ---

    use datafusion::parquet::file::properties::ReaderProperties;
    use datafusion::parquet::file::reader::{FileReader, SerializedFileReader};
    use datafusion::parquet::file::serialized_reader::ReadOptionsBuilder;

    /// Write one Parquet file from `batch` with `props`; return (tempdir, path).
    fn write_parquet(
        batch: &RecordBatch,
        props: WriterProperties,
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs_000000.parquet");
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = ArrowWriter::try_new(file, Arc::new(log_schema()), Some(props)).unwrap();
        writer.write(batch).unwrap();
        writer.close().unwrap();
        (dir, path)
    }

    /// A log batch with the given `app` and `line` columns and realistic
    /// values everywhere else: one-second timestamps, nanosecond sequences
    /// roughly 10 ms apart, and a handful of instances.
    fn batch_of(apps: Vec<&str>, lines: Vec<&str>) -> RecordBatch {
        let rows = lines.len();
        let base = 1_790_368_624_000_000_000u64;
        let sequences: Vec<u64> = (0..rows as u64).map(|i| base + i * 10_000_371).collect();
        let timestamps: Vec<u64> = sequences.iter().map(|s| s / NANOS_PER_SECOND).collect();
        let instances: Vec<Option<&str>> = (0..rows)
            .map(|i| Some(["web-0", "web-1", "web-2"][i % 3]))
            .collect();
        RecordBatch::try_new(
            Arc::new(log_schema()),
            vec![
                Arc::new(UInt64Array::from(timestamps)),
                Arc::new(StringArray::from(apps)),
                Arc::new(StringArray::from(vec!["default"; rows])),
                Arc::new(StringArray::from(vec!["stdout"; rows])),
                Arc::new(StringArray::from(lines)),
                Arc::new(UInt64Array::from(sequences)),
                Arc::new(StringArray::from(instances)),
            ],
        )
        .unwrap()
    }

    /// A batch of semi-realistic, semi-repetitive log lines.
    fn log_batch(rows: usize) -> (RecordBatch, usize) {
        let apps: Vec<&str> = (0..rows)
            .map(|i| if i % 2 == 0 { "web" } else { "api" })
            .collect();
        let lines: Vec<String> = (0..rows)
            .map(|i| format!("GET /api/v1/users/{} 200 OK in {}ms", i % 100, i % 50))
            .collect();
        // Raw-text size: roughly what the flat .log file would hold.
        let raw_text_bytes: usize = lines
            .iter()
            .enumerate()
            .map(|(i, l)| l.len() + i.to_string().len() + 3) // "{ts} O {line}\n"
            .sum();
        let line_refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        (batch_of(apps, line_refs), raw_text_bytes)
    }

    #[test]
    fn zstd_parquet_is_over_5x_smaller_than_raw_text() {
        let (batch, raw_text_bytes) = log_batch(20_000);
        let (_dir, path) = write_parquet(&batch, log_writer_properties());
        let compressed = std::fs::metadata(&path).unwrap().len() as usize;
        assert!(
            raw_text_bytes > compressed * 5,
            "expected >5x vs raw text: raw={raw_text_bytes} compressed={compressed}"
        );
    }

    #[tokio::test]
    async fn zstd_archive_round_trips_through_remote_query() {
        let (mut store, dir) = test_store();
        for i in 0..1000 {
            store.append_at(i, "web", "default", LogStream::Stdout, "round trip line");
        }
        store.flush().await.unwrap();

        let rows = crate::ketchup::remote_query::query_remote(
            dir.path().to_str().unwrap(),
            "SELECT timestamp, app, namespace, stream, line FROM logs ORDER BY timestamp",
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1000);
        assert_eq!(rows[0].line, "round trip line");
        assert_eq!(rows[999].timestamp, 999);
    }

    #[tokio::test]
    async fn bloom_filters_written_on_app_and_namespace_only() {
        let (mut store, dir) = test_store();
        store.append_at(1, "web", "default", LogStream::Stdout, "x");
        store.flush().await.unwrap();

        let path = dir.path().join("logs_000000.parquet");
        let reader = SerializedFileReader::new(std::fs::File::open(&path).unwrap()).unwrap();
        let rg = reader.metadata().row_group(0);
        // columns: 0=timestamp 1=app 2=namespace 3=stream 4=line
        assert!(
            rg.column(1).bloom_filter_offset().is_some(),
            "app needs a bloom filter"
        );
        assert!(
            rg.column(2).bloom_filter_offset().is_some(),
            "namespace needs a bloom filter"
        );
        assert!(
            rg.column(4).bloom_filter_offset().is_none(),
            "line must NOT have one"
        );
        assert!(
            rg.column(0).bloom_filter_offset().is_none(),
            "timestamp must NOT have one"
        );
    }

    #[tokio::test]
    async fn equality_query_on_archive_returns_correct_app() {
        let (mut store, dir) = test_store();
        store.append_at(1, "web", "default", LogStream::Stdout, "web line");
        store.append_at(2, "api", "default", LogStream::Stdout, "api line");
        store.flush().await.unwrap();

        let rows = crate::ketchup::remote_query::query_remote(
            dir.path().to_str().unwrap(),
            "SELECT timestamp, app, namespace, stream, line FROM logs WHERE app = 'web'",
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].line, "web line");
    }

    #[tokio::test]
    async fn time_range_random_access_across_row_groups() {
        // More than LOG_ROW_GROUP_SIZE rows, so the file spans several row
        // groups; a time-range query must still read just the right slice.
        let (mut store, dir) = test_store();
        let total = (LOG_ROW_GROUP_SIZE as u64) * 3;
        for i in 0..total {
            store.append_at(i, "web", "default", LogStream::Stdout, "line");
        }
        store.flush().await.unwrap();

        let rows = crate::ketchup::remote_query::query_remote(
            dir.path().to_str().unwrap(),
            "SELECT timestamp, app, namespace, stream, line FROM logs \
             WHERE timestamp >= 10000 AND timestamp < 10010",
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 10);
    }

    #[test]
    fn bloom_filter_false_positive_rate_under_one_percent() {
        // Write 2000 distinct app values, then probe 10k absent values and
        // measure the observed false-positive rate against our 1% target.
        let n = 2000usize;
        let apps: Vec<String> = (0..n).map(|i| format!("app-{i}")).collect();
        let app_refs: Vec<&str> = apps.iter().map(|s| s.as_str()).collect();
        let batch = batch_of(app_refs, vec!["x"; n]);
        let (_dir, path) = write_parquet(&batch, log_writer_properties());

        let props = ReaderProperties::builder()
            .set_read_bloom_filter(true)
            .build();
        let opts = ReadOptionsBuilder::new()
            .with_reader_properties(props)
            .build();
        let reader =
            SerializedFileReader::new_with_options(std::fs::File::open(&path).unwrap(), opts)
                .unwrap();
        let rg = reader.get_row_group(0).unwrap();
        let sbbf = rg
            .get_column_bloom_filter(1)
            .expect("app bloom filter present");

        // Bloom filters never report a false negative: present values must hit.
        for a in &apps[..100] {
            assert!(sbbf.check(&a.as_str()), "present value {a} not found");
        }

        let probes = 10_000usize;
        let fp = (0..probes)
            .filter(|i| {
                let absent = format!("absent-{i}");
                sbbf.check(&absent.as_str())
            })
            .count();
        let rate = fp as f64 / probes as f64;
        assert!(
            rate < 0.01,
            "false-positive rate {rate} exceeds 1% ({fp}/{probes})"
        );
    }
    async fn assert_failed_flush_preserves_capture_rows(shared: bool, checkpoint_failure: bool) {
        let root = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let capture = capture_file(&captures, "writer.stdout");
        let directory = root.path().join("logs");
        if checkpoint_failure {
            std::fs::create_dir_all(directory.join(CHECKPOINT_FILE)).unwrap();
        } else {
            std::fs::write(&directory, "temporary filesystem obstruction").unwrap();
        }
        let store = Arc::new(tokio::sync::RwLock::new(LogStore::new(directory.clone())));
        store
            .write()
            .await
            .ingest_at(100, &writer_line(&capture, 1));
        let failed = if shared {
            flush_shared(&store).await.map(|_| ())
        } else {
            store.write().await.flush().await
        };
        assert!(failed.is_err());
        assert_eq!(
            store.read().await.buffer_len(),
            1,
            "failed batch is no longer owned by the store"
        );
        assert_eq!(writer_lines(&*store.read().await).await, acks(1..=1));
        assert!(
            !store
                .write()
                .await
                .ingest_at(101, &writer_line(&capture, 1)),
            "retained capture row was duplicated"
        );
        store
            .write()
            .await
            .ingest_at(102, &writer_line(&capture, 2));
        if checkpoint_failure {
            std::fs::remove_dir(directory.join(CHECKPOINT_FILE)).unwrap();
        } else {
            std::fs::remove_file(&directory).unwrap();
            std::fs::create_dir(&directory).unwrap();
        }
        if shared {
            assert!(flush_shared(&store).await.unwrap());
        } else {
            store.write().await.flush().await.unwrap();
        }
        assert_eq!(store.read().await.buffer_len(), 0);
        let reopened = LogStore::new(directory);
        assert_eq!(
            reopened.capture_offsets().get(&capture),
            Some(2 * LINE_BYTES)
        );
        assert_eq!(writer_lines(&reopened).await, acks(1..=2));
    }

    #[tokio::test]
    async fn failed_direct_flush_preserves_rows_until_data_and_checkpoint_are_durable() {
        for checkpoint_failure in [false, true] {
            assert_failed_flush_preserves_capture_rows(false, checkpoint_failure).await;
        }
    }

    #[tokio::test]
    async fn failed_shared_flush_preserves_rows_until_data_and_checkpoint_are_durable() {
        for checkpoint_failure in [false, true] {
            assert_failed_flush_preserves_capture_rows(true, checkpoint_failure).await;
        }
    }
    #[tokio::test]
    async fn canceling_an_inflight_log_flush_keeps_rows_queryable_and_retryable() {
        let directory = tempfile::tempdir().unwrap();
        let capture = capture_file(&directory, "writer.stdout");
        let logs = directory.path().join("logs");
        let store = Arc::new(tokio::sync::RwLock::new(LogStore::new(logs.clone())));
        let line_one = writer_line(&capture, 1);
        assert!(store.write().await.ingest_at(100, &line_one));
        let pending = store.write().await.take_flush_batch().unwrap().unwrap();
        let gate = Arc::new(LogFlushGate::default());
        let _release_on_failure = ReleaseLogFlushGate(gate.clone());
        *pending.test_gate.lock().unwrap() = Some(gate.clone());
        let first_store = store.clone();
        let first = tokio::spawn(async move { flush_shared(&first_store).await });
        tokio::time::timeout(std::time::Duration::from_secs(10), gate.entered.notified())
            .await
            .unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        // A canceled async writer must not own the only copy. Reads and new
        // appends still proceed while its blocking task is explicitly paused.
        assert_eq!(writer_lines(&*store.read().await).await, acks(1..=1));
        assert!(
            store
                .write()
                .await
                .ingest_at(101, &writer_line(&capture, 2))
        );
        assert_eq!(writer_lines(&*store.read().await).await, acks(1..=2));
        let retry_store = store.clone();
        let retry = tokio::spawn(async move { flush_shared(&retry_store).await });
        *gate.released.lock().unwrap() = true;
        gate.release.notify_all();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(10), retry)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        );
        assert_eq!(store.read().await.buffer_len(), 0);
        assert_eq!(writer_lines(&*store.read().await).await, acks(1..=2));
        let reopened = LogStore::new(logs);
        assert_eq!(
            reopened.capture_offsets().get(&capture),
            Some(2 * LINE_BYTES)
        );
        assert_eq!(writer_lines(&reopened).await, acks(1..=2));
    }

    /// Stop after Parquet publication but before checkpoint publication, then
    /// reopen as a restarted node would. Replaying the capture is not allowed
    /// to duplicate records already stored in the durable Parquet file.
    #[tokio::test]
    async fn restart_recovers_capture_offsets_after_parquet_before_checkpoint_failure() {
        let dir = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = capture_file(&captures, "writer.stdout");
        let checkpoint = dir.path().join(CHECKPOINT_FILE);
        {
            let mut store = LogStore::new(dir.path().to_path_buf());
            for n in 1..=2 {
                assert!(store.ingest_at(100, &writer_line(&file, n)));
            }
            store.flush().await.unwrap();
            // A directory refuses only the later atomic checkpoint replace.
            // The production writer has already published its Parquet file.
            std::fs::remove_file(&checkpoint).unwrap();
            std::fs::create_dir(&checkpoint).unwrap();
            for n in 3..=4 {
                assert!(store.ingest_at(200, &writer_line(&file, n)));
            }
            assert!(
                store.flush().await.is_err(),
                "checkpoint fault must remain visible"
            );
            let parquet = std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .path()
                        .extension()
                        .is_some_and(|extension| extension == "parquet")
                })
                .count();
            assert_eq!(
                parquet, 2,
                "fault must follow the second Parquet publication"
            );
        }
        std::fs::remove_dir(checkpoint).unwrap();
        let mut reopened = LogStore::new(dir.path().to_path_buf());
        for n in 1..=4 {
            assert!(
                !reopened.ingest_at(4000, &writer_line(&file, n)),
                "persisted capture line {n} was replayed after restart"
            );
        }
        assert_eq!(writer_lines(&reopened).await, acks(1..=4));
        assert_eq!(reopened.capture_offsets().0[&file], 4 * LINE_BYTES);
    }

    // Final #555 draft only: insert in log_store.rs tests. This uses the same
    // opened/read capture bytes and CaptureReader path as the runtime, rather
    // than inventing offsets through writer_line(). Compile/red still required.
    async fn read_identity_test_capture(
        file: &std::path::Path,
        offsets: &crate::ketchup::types::CaptureOffsets,
    ) -> Vec<crate::ketchup::types::LogRecord> {
        let mut reader = crate::grill::capture::CaptureReader::resume(
            LogStream::Stdout,
            file.to_path_buf(),
            offsets,
        )
        .await;
        let bytes = reader.read_chunk().await.unwrap();
        reader
            .push(&bytes)
            .into_iter()
            .map(|line| crate::ketchup::types::LogRecord {
                app: "writer".into(),
                namespace: "default".into(),
                instance: "writer-0".into(),
                stream: line.stream,
                line: line.line,
                position: line.position,
            })
            .collect()
    }

    async fn assert_capture_replacement_after_read_before_checkpoint(publication_gate: bool) {
        let directory = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = captures.path().join("writer.stdout");
        std::fs::write(&file, b"old-line\n").unwrap();
        let mut store = LogStore::new(directory.path().to_path_buf());
        let records = read_identity_test_capture(&file, &Default::default()).await;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].line, "old-line");
        assert!(store.ingest_at(100, &records[0]));
        // Keep the old inode alive so the filesystem cannot reuse it and
        // accidentally make a replacement control look like the same file.
        let old_file = std::fs::File::open(&file).unwrap();
        let replacement = captures.path().join("replacement.stdout");
        std::fs::write(&replacement, b"new-line\nreplacement-longer-than-old\n").unwrap();

        if publication_gate {
            // The tests-only gate draft below belongs immediately after the
            // Parquet rename, before checkpoint.save. It acknowledges the
            // actual publication so this has no timing-dependent sleeps.
            let pending = store.take_flush_batch().unwrap().unwrap();
            let gate = Arc::new(LogFlushGate::default());
            let _release_on_failure = ReleaseLogFlushGate(gate.clone());
            *pending.checkpoint_test_gate.lock().unwrap() = Some(gate.clone());
            let flushing = tokio::spawn(write_log_pending(pending));
            tokio::time::timeout(std::time::Duration::from_secs(10), gate.entered.notified())
                .await
                .unwrap();
            let parquet_count = std::fs::read_dir(directory.path())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .path()
                        .extension()
                        .is_some_and(|extension| extension == "parquet")
                })
                .count();
            assert_eq!(
                parquet_count, 1,
                "gate must follow durable Parquet publication"
            );
            std::fs::rename(&replacement, &file).unwrap();
            *gate.released.lock().unwrap() = true;
            gate.release.notify_all();
            tokio::time::timeout(std::time::Duration::from_secs(10), flushing)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        } else {
            // The old line is already emitted and ingested. No writer has
            // started yet; changing the name now proves that freeze-at-flush
            // or re-stat-at-save cannot establish where those bytes came from.
            std::fs::rename(&replacement, &file).unwrap();
            store.flush().await.unwrap();
        }
        drop(store);
        let mut reopened = LogStore::new(directory.path().to_path_buf());
        assert_eq!(
            reopened.capture_offsets().get(&file),
            None,
            "offset from the old opened capture must not be bound to the replacement inode"
        );
        let replacement_lines =
            read_identity_test_capture(&file, &reopened.capture_offsets()).await;
        assert_eq!(
            replacement_lines
                .iter()
                .map(|record| record.line.as_str())
                .collect::<Vec<_>>(),
            ["new-line", "replacement-longer-than-old"],
            "replacement must resume at byte zero"
        );
        for record in &replacement_lines {
            assert!(reopened.ingest_at(200, record));
        }
        assert_eq!(
            writer_lines(&reopened).await,
            ["old-line", "new-line", "replacement-longer-than-old"]
        );
        drop(old_file);
    }

    #[tokio::test]
    async fn replacement_after_capture_read_before_flush_does_not_skip_the_replacement() {
        assert_capture_replacement_after_read_before_checkpoint(false).await;
    }

    #[tokio::test]
    async fn replacement_after_parquet_publication_before_checkpoint_does_not_skip_the_replacement()
    {
        assert_capture_replacement_after_read_before_checkpoint(true).await;
    }

    async fn assert_footer_recovers_without_checkpoint(corrupt: bool) {
        let logs = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = capture_file(&captures, "writer.stdout");
        let mut store = LogStore::new(logs.path().to_path_buf());
        for n in 1..=3 {
            assert!(store.ingest_at(100, &writer_line(&file, n)));
        }
        store.flush().await.unwrap();
        let sequence = store.ingested.last_sequence;
        drop(store);
        let checkpoint = logs.path().join(CHECKPOINT_FILE);
        if corrupt {
            std::fs::write(checkpoint, b"{broken checkpoint").unwrap();
        } else {
            std::fs::remove_file(checkpoint).unwrap();
        }
        let mut reopened = LogStore::new(logs.path().to_path_buf());
        for n in 1..=3 {
            assert!(
                !reopened.ingest_at(1, &writer_line(&file, n)),
                "durable footer did not suppress capture replay {n}"
            );
        }
        assert_eq!(reopened.ingested.last_sequence, sequence);
        assert!(reopened.ingest_at(1, &writer_line(&file, 4)));
        assert!(reopened.ingested.last_sequence > sequence);
        reopened.flush().await.unwrap();
        assert_eq!(writer_lines(&reopened).await, acks(1..=4));
    }

    #[tokio::test]
    async fn missing_json_checkpoint_recovers_capture_and_sequence_from_parquet_footer() {
        assert_footer_recovers_without_checkpoint(false).await;
    }

    #[tokio::test]
    async fn corrupt_json_checkpoint_recovers_capture_and_sequence_from_parquet_footer() {
        assert_footer_recovers_without_checkpoint(true).await;
    }

    #[tokio::test]
    async fn replacement_between_checkpoint_load_and_reader_resume_starts_at_byte_zero() {
        let logs = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = captures.path().join("writer.stdout");
        std::fs::write(&file, b"old-line\n").unwrap();
        let mut store = LogStore::new(logs.path().to_path_buf());
        for record in read_identity_test_capture(&file, &Default::default()).await {
            assert!(store.ingest_at(100, &record));
        }
        store.flush().await.unwrap();
        let reopened = LogStore::new(logs.path().to_path_buf());
        let offsets = reopened.capture_offsets();
        assert_eq!(offsets.get(&file), Some(9));
        let held_old_inode = std::fs::File::open(&file).unwrap();
        let replacement = captures.path().join("replacement.stdout");
        std::fs::write(&replacement, b"new-line\nlonger-replacement\n").unwrap();
        std::fs::rename(replacement, &file).unwrap();
        let records = read_identity_test_capture(&file, &offsets).await;
        assert_eq!(
            records
                .iter()
                .map(|row| row.line.as_str())
                .collect::<Vec<_>>(),
            ["new-line", "longer-replacement"]
        );
        drop(held_old_inode);
    }

    #[tokio::test]
    async fn directory_sync_failure_keeps_log_batch_owned_and_retryable() {
        let logs = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = capture_file(&captures, "writer.stdout");
        let mut store = LogStore::new(logs.path().to_path_buf());
        for n in 1..=2 {
            assert!(store.ingest_at(100, &writer_line(&file, n)));
        }
        let pending = store.take_flush_batch().unwrap().unwrap();
        pending.test_dir_sync_failure.store(true, Ordering::Release);
        let result = write_log_pending(pending.clone()).await;
        assert!(
            result.is_err(),
            "directory sync failure was acknowledged as durable"
        );
        assert!(!pending.completed.load(Ordering::Acquire));
        assert!(!logs.path().join(CHECKPOINT_FILE).exists());
        assert_eq!(store.buffer_len(), 2);
        assert_eq!(writer_lines(&store).await, acks(1..=2));
        pending
            .test_dir_sync_failure
            .store(false, Ordering::Release);
        store.flush().await.unwrap();
        assert_eq!(store.buffer_len(), 0);
        assert_eq!(writer_lines(&store).await, acks(1..=2));
    }

    fn inject_log_parent_confirmation(
        pending: &LogPendingFlush,
        child: &std::path::Path,
    ) -> Arc<LogParentConfirmationFault> {
        let fault = Arc::new(LogParentConfirmationFault {
            child: child.to_path_buf(),
            failing: AtomicBool::new(true),
            visits: std::sync::Mutex::new(Vec::new()),
        });
        *pending.test_parent_confirmation_fault.lock().unwrap() = Some(fault.clone());
        fault
    }

    async fn assert_parent_retry_has_one_durable_capture_copy(
        store: &mut LogStore,
        logs: &std::path::Path,
        capture: &std::path::Path,
    ) {
        use datafusion::parquet::file::reader::FileReader;
        store.flush().await.unwrap();
        assert_eq!(store.buffer_len(), 0);
        assert_eq!(writer_lines(store).await, acks(1..=2));
        let checkpoint: IngestCheckpoint =
            serde_json::from_slice(&std::fs::read(logs.join(CHECKPOINT_FILE)).unwrap()).unwrap();
        assert_eq!(checkpoint.offsets.get(capture), Some(&(2 * LINE_BYTES)));
        let parquet: Vec<_> = std::fs::read_dir(logs)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "parquet")
            })
            .collect();
        assert_eq!(parquet.len(), 1, "retry allocated a duplicate publication");
        let reader = datafusion::parquet::file::serialized_reader::SerializedFileReader::new(
            std::fs::File::open(&parquet[0]).unwrap(),
        )
        .unwrap();
        let metadata = reader
            .metadata()
            .file_metadata()
            .key_value_metadata()
            .unwrap();
        let footer = metadata
            .iter()
            .find(|item| item.key == "reliaburger.ingest-checkpoint.v1")
            .expect("durable publication must carry the frozen checkpoint");
        let recovered: IngestCheckpoint =
            serde_json::from_str(footer.value.as_deref().unwrap()).unwrap();
        assert_eq!(recovered, checkpoint);
        // The JSON and footer must independently preserve the same position.
        let with_json = LogStore::new(logs.to_path_buf());
        assert_eq!(
            with_json.capture_offsets().get(capture),
            Some(2 * LINE_BYTES)
        );
        assert_eq!(writer_lines(&with_json).await, acks(1..=2));
        std::fs::remove_file(logs.join(CHECKPOINT_FILE)).unwrap();
        let mut footer_only = LogStore::new(logs.to_path_buf());
        assert_eq!(
            footer_only.capture_offsets().get(capture),
            Some(2 * LINE_BYTES)
        );
        assert_eq!(footer_only.ingested.last_sequence, checkpoint.last_sequence);
        for n in 1..=2 {
            assert!(!footer_only.ingest_at(1, &writer_line(capture, n)));
        }
        assert_eq!(writer_lines(&footer_only).await, acks(1..=2));
    }

    #[tokio::test]
    async fn missing_log_ancestor_confirmation_fails_before_child_creation_and_retries() {
        let root = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let capture = capture_file(&captures, "writer.stdout");
        let ancestor = root.path().join("owned-outer");
        let child = ancestor.join("owned-inner");
        let logs = child.join("logs");
        let mut store = LogStore::new(logs.clone());
        for n in 1..=2 {
            assert!(store.ingest_at(100, &writer_line(&capture, n)));
        }
        let pending = store.take_flush_batch().unwrap().unwrap();
        let fault = inject_log_parent_confirmation(&pending, &ancestor);
        let result = write_log_pending(pending.clone()).await;
        assert!(
            matches!(result, Err(KetchupError::Io(ref error))
            if error.to_string().contains("controlled log parent-entry confirmation failure")),
            "ancestor confirmation was not refused: {result:?}"
        );
        assert!(ancestor.is_dir(), "fault must follow the real mkdir");
        assert!(
            !child.exists(),
            "child created before its ancestor entry was confirmed"
        );
        assert!(!logs.exists());
        assert!(!pending.completed.load(Ordering::Acquire));
        assert_eq!(store.buffer_len(), 2);
        assert_eq!(writer_lines(&store).await, acks(1..=2));
        assert_eq!(
            fault
                .visits
                .lock()
                .unwrap()
                .iter()
                .filter(|path| *path == &ancestor)
                .count(),
            1
        );
        fault.failing.store(false, Ordering::Release);
        assert_parent_retry_has_one_durable_capture_copy(&mut store, &logs, &capture).await;
        assert_eq!(
            fault
                .visits
                .lock()
                .unwrap()
                .iter()
                .filter(|path| *path == &ancestor)
                .count(),
            2,
            "retry forgot the visible ancestor left by its failed confirmation"
        );
    }

    #[tokio::test]
    async fn fresh_log_store_reconfirms_a_visible_directory_entry_before_publication() {
        let root = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let capture = capture_file(&captures, "writer.stdout");
        let logs = root.path().join("owned-logs");
        let mut first = LogStore::new(logs.clone());
        first.append_at(
            100,
            "writer",
            "default",
            LogStream::Stdout,
            "unacknowledged-old-buffer",
        );
        let first_pending = first.take_flush_batch().unwrap().unwrap();
        let first_fault = inject_log_parent_confirmation(&first_pending, &logs);
        let result = write_log_pending(first_pending.clone()).await;
        assert!(
            matches!(result, Err(KetchupError::Io(ref error))
            if error.to_string().contains("controlled log parent-entry confirmation failure")),
            "first writer never reached visible-entry uncertainty: {result:?}"
        );
        assert!(logs.is_dir());
        assert!(!first_pending.completed.load(Ordering::Acquire));
        assert_eq!(first.buffer_len(), 1);
        assert_eq!(
            writer_lines(&first).await,
            vec!["unacknowledged-old-buffer"]
        );
        assert_eq!(
            first_fault
                .visits
                .lock()
                .unwrap()
                .iter()
                .filter(|path| *path == &logs)
                .count(),
            1
        );
        assert_eq!(std::fs::read_dir(&logs).unwrap().count(), 0);
        drop(first_pending);
        drop(first);
        // No Parquet was published. Process loss cannot preserve an uncommitted
        // in-memory buffer; this control asserts only fresh entry confirmation.
        let mut fresh = LogStore::new(logs.clone());
        for n in 1..=2 {
            assert!(fresh.ingest_at(101, &writer_line(&capture, n)));
        }
        let pending = fresh.take_flush_batch().unwrap().unwrap();
        let fault = inject_log_parent_confirmation(&pending, &logs);
        let result = write_log_pending(pending.clone()).await;
        assert!(
            matches!(result, Err(KetchupError::Io(ref error))
            if error.to_string().contains("controlled log parent-entry confirmation failure")),
            "fresh store acknowledged an unconfirmed visible entry: {result:?}"
        );
        assert!(!pending.completed.load(Ordering::Acquire));
        assert_eq!(&*fault.visits.lock().unwrap(), std::slice::from_ref(&logs));
        assert_eq!(
            std::fs::read_dir(&logs).unwrap().count(),
            0,
            "publication or JSON checkpoint preceded parent confirmation"
        );
        assert_eq!(fresh.buffer_len(), 2);
        assert_eq!(writer_lines(&fresh).await, acks(1..=2));
        fault.failing.store(false, Ordering::Release);
        assert_parent_retry_has_one_durable_capture_copy(&mut fresh, &logs, &capture).await;
        assert_eq!(&*fault.visits.lock().unwrap(), &[logs.clone(), logs]);
    }

    /// #1418: the soak's log spammer grew its capture file by about 40 MiB an
    /// hour on top of the store's own copy. Once a flush makes the lines
    /// durable, the capture's ingested prefix is reclaimed, never before.
    #[tokio::test]
    async fn a_durable_flush_reclaims_the_ingested_capture_prefix() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let captures = tempfile::tempdir().unwrap();
        let file = captures.path().join("spammer.stdout");
        let line = "spam the quick brown fox jumps over the lazy dog\n";
        let contents = line.repeat(4 * 1024 * 1024 / line.len());
        std::fs::write(&file, &contents).unwrap();
        let allocated = || std::fs::metadata(&file).unwrap().blocks() * 512;
        let mut store = LogStore::new(directory.path().to_path_buf());
        let mut reader =
            crate::grill::capture::CaptureReader::new(LogStream::Stdout, Some(file.clone()));
        loop {
            let bytes = reader.read_chunk().await.unwrap();
            if bytes.is_empty() {
                break;
            }
            for line in reader.push(&bytes) {
                store.ingest_at(
                    100,
                    &crate::ketchup::types::LogRecord {
                        app: "spammer".into(),
                        namespace: "default".into(),
                        instance: "spammer-0".into(),
                        stream: line.stream,
                        line: line.line,
                        position: line.position,
                    },
                );
            }
        }
        assert!(
            allocated() >= contents.len() as u64,
            "nothing is reclaimed before the lines are durable"
        );

        store.flush().await.unwrap();

        assert_eq!(
            std::fs::metadata(&file).unwrap().len(),
            contents.len() as u64
        );
        assert!(
            allocated() <= crate::grill::capture::RETAINED_CAPTURE_BYTES + 256 * 1024,
            "{} bytes of the capture are still allocated",
            allocated()
        );
        assert_eq!(store.capture_offsets().0[&file], contents.len() as u64);
    }
}
