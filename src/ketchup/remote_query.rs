//! Query Parquet log archives via DataFusion.
//!
//! Given a directory of exported Parquet files, registers them as a
//! DataFusion `ListingTable` and executes SQL queries. The directory is a
//! local path or an `s3://` or `gs://` URL; for a URL, the session gets the
//! bucket's object store, built from the standard environment by
//! [`crate::object_storage::open`] (#3069).

use std::sync::Arc;

use datafusion::arrow::array::StringArray;
use datafusion::arrow::array::UInt64Array;
use datafusion::datasource::file_format::parquet::ParquetFormat;
use datafusion::datasource::listing::{
    ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
};
use datafusion::prelude::*;

use super::log_store::log_schema;
use super::types::{KetchupError, LogEntry};

/// Working-memory ceiling for an operator log-search query (O13). `relish
/// logs-search` runs arbitrary SQL against a Parquet archive on the operator's
/// own host; an unbounded aggregation or sort would OOM it. This makes such a
/// query *error* instead. Generous (512 MiB) since it's local and interactive.
const QUERY_MEMORY_LIMIT_BYTES: usize = 512 * 1024 * 1024;

/// Session settings for reading an archive. An export files each node's logs
/// in its own subdirectory, so searching an archive means searching those too;
/// left to its default, DataFusion looks only at files directly in the
/// directory and a search of the archive's root finds nothing, without an
/// error (#1499).
fn archive_session_config() -> SessionConfig {
    let mut config = SessionConfig::new();
    config
        .options_mut()
        .execution
        .listing_table_ignore_subdirectory = false;
    config
}

/// A DataFusion session with the working-memory limit applied (O13).
fn bounded_session(config: SessionConfig) -> Result<SessionContext, KetchupError> {
    let runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .with_memory_limit(QUERY_MEMORY_LIMIT_BYTES, 1.0)
        .build_arc()
        .map_err(|e| KetchupError::Io(std::io::Error::other(e.to_string())))?;
    Ok(SessionContext::new_with_config_rt(config, runtime))
}

/// Register the archive at `source_path` as the `logs` table, with the
/// object store it lives in.
fn register_logs_table(ctx: &SessionContext, source_path: &str) -> Result<(), KetchupError> {
    let table_url = ListingTableUrl::parse(source_path).map_err(|e| {
        KetchupError::Io(std::io::Error::other(format!("invalid source path: {e}")))
    })?;
    register_source_store(ctx, &table_url, std::env::vars())?;

    let listing_options =
        ListingOptions::new(Arc::new(ParquetFormat::default())).with_file_extension(".parquet");

    // The table gets our schema rather than one inferred from the files, so
    // an empty archive still answers (with no rows).
    let config = ListingTableConfig::new(table_url)
        .with_listing_options(listing_options)
        .with_schema(Arc::new(log_schema()));

    let table = ListingTable::try_new(config).map_err(|e| {
        KetchupError::Io(std::io::Error::other(format!(
            "failed to create listing table: {e}"
        )))
    })?;

    ctx.register_table("logs", Arc::new(table)).map_err(|e| {
        KetchupError::Io(std::io::Error::other(format!(
            "failed to register table: {e}"
        )))
    })?;
    Ok(())
}

/// Give `ctx` the object store `table_url` lives in.
///
/// A DataFusion session knows only the local filesystem until it's told
/// otherwise: without this, a search of `s3://bucket/logs` fails at execution
/// with "No suitable object store found" (#3069). For an `s3://` or `gs://`
/// URL this builds the bucket's store with [`crate::object_storage`], whose
/// credentials, region and endpoint come from `env` (the backend's standard
/// variables), and registers it for `scheme://bucket`. A local path needs
/// nothing. Any other scheme is refused here, before the query is planned.
fn register_source_store<I>(
    ctx: &SessionContext,
    table_url: &ListingTableUrl,
    env: I,
) -> Result<(), KetchupError>
where
    I: IntoIterator<Item = (String, String)>,
{
    match table_url.scheme() {
        "file" => return Ok(()),
        "s3" | "gs" => {}
        other => {
            return Err(KetchupError::QueryRejected {
                reason: format!(
                    "can't search a {other}:// archive: give a local directory, an s3:// URL or a gs:// URL"
                ),
            });
        }
    }
    // `object_store()` is the URL with its path dropped: `s3://bucket/`.
    let bucket_url = table_url.object_store();
    let (store, _) =
        crate::object_storage::open_with_env(bucket_url.as_ref(), env).map_err(|e| {
            KetchupError::Io(std::io::Error::other(format!(
                "can't open the object store at {}: {e}",
                bucket_url.as_str()
            )))
        })?;
    ctx.register_object_store(bucket_url.as_ref(), Arc::from(store));
    Ok(())
}

/// Query exported Parquet log files using SQL.
///
/// `source_path` is a directory containing `.parquet` files (e.g.,
/// `/tmp/export/node-1/` or `s3://bucket/logs/node-1/`).
///
/// The SQL query runs against a `logs` table with columns:
/// `timestamp (u64)`, `app (utf8)`, `namespace (utf8)`,
/// `stream (utf8)`, `line (utf8)`, `sequence (u64)`, `instance (utf8)`.
/// The query must select `timestamp`, `stream` and `line`.
pub async fn query_remote(source_path: &str, sql: &str) -> Result<Vec<LogEntry>, KetchupError> {
    // Turn on Parquet bloom-filter pruning for the read path. We write
    // bloom filters on the `app` and `namespace` columns at flush time, so
    // an equality filter like `WHERE app = 'web'` can skip whole row groups
    // that hold no matching rows. (It's on by default in DataFusion, but we
    // set it explicitly so the behaviour can't silently regress.)
    let mut config = archive_session_config();
    config.options_mut().execution.parquet.bloom_filter_on_read = true;
    let ctx = bounded_session(config)?;
    register_logs_table(&ctx, source_path)?;

    // Execute the query
    let df = ctx
        .sql(sql)
        .await
        .map_err(|e| KetchupError::Io(std::io::Error::other(format!("query failed: {e}"))))?;

    let batches = df.collect().await.map_err(|e| {
        KetchupError::Io(std::io::Error::other(format!(
            "query execution failed: {e}"
        )))
    })?;

    super::log_store::batches_to_entries(&batches)
}

/// Query exported Parquet logs and return results as formatted JSON.
///
/// Like `query_remote` but returns arbitrary SQL result columns as
/// JSON values (useful for aggregation queries like COUNT, AVG).
pub async fn query_remote_json(
    source_path: &str,
    sql: &str,
) -> Result<Vec<serde_json::Value>, KetchupError> {
    let ctx = bounded_session(archive_session_config())?;
    register_logs_table(&ctx, source_path)?;

    let df = ctx
        .sql(sql)
        .await
        .map_err(|e| KetchupError::Io(std::io::Error::other(format!("query failed: {e}"))))?;

    let batches = df.collect().await.map_err(|e| {
        KetchupError::Io(std::io::Error::other(format!(
            "query execution failed: {e}"
        )))
    })?;

    let mut rows = Vec::new();
    for batch in &batches {
        let schema = batch.schema();
        for i in 0..batch.num_rows() {
            let mut row = serde_json::Map::new();
            for (col_idx, field) in schema.fields().iter().enumerate() {
                let col = batch.column(col_idx);
                let value = if let Some(arr) = col.as_any().downcast_ref::<StringArray>() {
                    serde_json::Value::String(arr.value(i).to_string())
                } else if let Some(arr) = col.as_any().downcast_ref::<UInt64Array>() {
                    serde_json::Value::Number(arr.value(i).into())
                } else if let Some(arr) = col
                    .as_any()
                    .downcast_ref::<datafusion::arrow::array::Int64Array>()
                {
                    serde_json::Value::Number(arr.value(i).into())
                } else if let Some(arr) = col
                    .as_any()
                    .downcast_ref::<datafusion::arrow::array::Float64Array>()
                {
                    serde_json::json!(arr.value(i))
                } else {
                    serde_json::Value::String(format!("{:?}", col))
                };
                row.insert(field.name().clone(), value);
            }
            rows.push(serde_json::Value::Object(row));
        }
    }

    Ok(rows)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::ketchup::log_store::LogStore;
    use crate::ketchup::types::LogStream;

    /// Helper: create a LogStore, insert entries, flush to Parquet.
    async fn store_with_entries(
        dir: &Path,
        entries: &[(u64, &str, &str, LogStream, &str)],
    ) -> LogStore {
        let mut store = LogStore::new(dir.to_path_buf());
        for &(ts, app, ns, stream, line) in entries {
            store.append_at(ts, app, ns, stream, line);
        }
        store.flush().await.unwrap();
        store
    }

    #[tokio::test]
    async fn query_local_parquet_files() {
        let dir = tempfile::tempdir().unwrap();
        let _store = store_with_entries(
            dir.path(),
            &[
                (1000, "web", "default", LogStream::Stdout, "hello"),
                (1001, "web", "default", LogStream::Stderr, "error"),
                (1002, "api", "default", LogStream::Stdout, "started"),
            ],
        )
        .await;

        let entries = query_remote(
            dir.path().to_str().unwrap(),
            "SELECT timestamp, app, namespace, stream, line FROM logs ORDER BY timestamp",
        )
        .await
        .unwrap();

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].timestamp, 1000);
        assert_eq!(entries[0].line, "hello");
        assert_eq!(entries[1].stream, LogStream::Stderr);
        assert_eq!(entries[2].line, "started");
    }

    #[tokio::test]
    async fn query_with_where_filter() {
        let dir = tempfile::tempdir().unwrap();
        let _store = store_with_entries(
            dir.path(),
            &[
                (1, "web", "default", LogStream::Stdout, "INFO ok"),
                (2, "web", "default", LogStream::Stderr, "ERROR bad"),
                (3, "api", "default", LogStream::Stdout, "INFO ready"),
            ],
        )
        .await;

        let entries = query_remote(
            dir.path().to_str().unwrap(),
            "SELECT timestamp, app, namespace, stream, line FROM logs WHERE app = 'web' ORDER BY timestamp",
        )
        .await
        .unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].line, "INFO ok");
        assert_eq!(entries[1].line, "ERROR bad");
    }

    #[tokio::test]
    async fn query_time_range() {
        let dir = tempfile::tempdir().unwrap();
        let _store = store_with_entries(
            dir.path(),
            &[
                (100, "web", "default", LogStream::Stdout, "early"),
                (200, "web", "default", LogStream::Stdout, "middle"),
                (300, "web", "default", LogStream::Stdout, "late"),
            ],
        )
        .await;

        let entries = query_remote(
            dir.path().to_str().unwrap(),
            "SELECT timestamp, app, namespace, stream, line FROM logs WHERE timestamp >= 150 AND timestamp <= 250 ORDER BY timestamp",
        )
        .await
        .unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].line, "middle");
    }

    #[tokio::test]
    async fn query_empty_directory() {
        let dir = tempfile::tempdir().unwrap();

        let entries = query_remote(
            dir.path().to_str().unwrap(),
            "SELECT timestamp, app, namespace, stream, line FROM logs",
        )
        .await
        .unwrap();

        assert!(entries.is_empty());
    }

    #[tokio::test]
    async fn query_json_aggregation() {
        let dir = tempfile::tempdir().unwrap();
        let _store = store_with_entries(
            dir.path(),
            &[
                (1, "web", "default", LogStream::Stdout, "line1"),
                (2, "web", "default", LogStream::Stdout, "line2"),
                (3, "api", "default", LogStream::Stdout, "line3"),
            ],
        )
        .await;

        let rows = query_remote_json(
            dir.path().to_str().unwrap(),
            "SELECT app, COUNT(*) as cnt FROM logs GROUP BY app ORDER BY app",
        )
        .await
        .unwrap();

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["app"], "api");
        assert_eq!(rows[0]["cnt"], 1);
        assert_eq!(rows[1]["app"], "web");
        assert_eq!(rows[1]["cnt"], 2);
    }

    fn s3_env() -> Vec<(String, String)> {
        [
            ("AWS_REGION", "eu-west-2"),
            ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE"),
            ("AWS_SECRET_ACCESS_KEY", "secret"),
        ]
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
    }

    /// The store a session holds for `url`, or the error DataFusion gives
    /// when it holds none.
    fn store_for(
        ctx: &SessionContext,
        url: &str,
    ) -> datafusion::error::Result<Arc<dyn object_store::ObjectStore>> {
        let url = datafusion::execution::object_store::ObjectStoreUrl::parse(url).unwrap();
        ctx.runtime_env().object_store(&url)
    }

    #[test]
    fn an_s3_archive_gets_its_bucket_store_from_the_environment() {
        let ctx = SessionContext::new();
        // The session starts with no S3 store: the #3069 failure.
        assert!(store_for(&ctx, "s3://soak-export/").is_err());

        let url = ListingTableUrl::parse("s3://soak-export/logs/rb-1").unwrap();
        register_source_store(&ctx, &url, s3_env()).unwrap();

        // Registered for the bucket, so every prefix inside it resolves, and
        // configured from the environment it was given.
        let store = store_for(&ctx, "s3://soak-export/").unwrap();
        let described = format!("{store:?}");
        assert!(described.contains("soak-export"), "{described}");
        assert!(described.contains("eu-west-2"), "{described}");
        // Another bucket gets nothing.
        assert!(store_for(&ctx, "s3://elsewhere/").is_err());
    }

    #[test]
    fn a_gcs_archive_gets_its_bucket_store() {
        let ctx = SessionContext::new();
        let url = ListingTableUrl::parse("gs://soak-export/logs").unwrap();
        register_source_store(&ctx, &url, Vec::new()).unwrap();
        let store = store_for(&ctx, "gs://soak-export/").unwrap();
        assert!(format!("{store:?}").contains("soak-export"), "{store:?}");
    }

    #[test]
    fn a_local_archive_needs_no_extra_store() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = SessionContext::new();
        let url = ListingTableUrl::parse(dir.path().to_str().unwrap()).unwrap();
        register_source_store(&ctx, &url, Vec::new()).unwrap();
        assert!(store_for(&ctx, "s3://soak-export/").is_err());
    }

    #[tokio::test]
    async fn an_unsupported_scheme_is_refused_before_the_query_runs() {
        let error = query_remote_json("ftp://example.invalid/logs", "SELECT 1")
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            matches!(error, KetchupError::QueryRejected { .. }),
            "{message}"
        );
        assert!(message.contains("ftp://"), "{message}");
        assert!(message.contains("s3://"), "{message}");
    }

    // The search over a real bucket, against what `make test-s3` provides: a
    // throwaway SeaweedFS (or the real bucket in RELIABURGER_TEST_S3_URL),
    // with its endpoint and credentials in the standard AWS_* variables.
    // It uploads the checked-in fixture archive and searches the URL (#3069).
    #[tokio::test]
    #[ignore = "needs an S3 server, which make test-s3 starts (or a real bucket in RELIABURGER_TEST_S3_URL); run with make test-s3"]
    async fn logs_search_reads_an_s3_archive() {
        use object_store::ObjectStoreExt;
        let Ok(base) = std::env::var("RELIABURGER_TEST_S3_URL") else {
            panic!("run this suite with make test-s3, which sets RELIABURGER_TEST_S3_URL");
        };
        let archive = format!(
            "{}/logs-search-{}",
            base.trim_end_matches('/'),
            std::process::id()
        );
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/parquet-datafusion-55/logs/logs_000000.parquet");
        let bytes = std::fs::read(&fixture).unwrap();

        let (store, prefix) =
            crate::object_storage::open(&url::Url::parse(&archive).unwrap()).unwrap();
        // In a node's subdirectory, as an export files it.
        let key = prefix.join("node-1").join("abc-logs_000000.parquet");
        store.put(&key, bytes.into()).await.unwrap();

        let local = tempfile::tempdir().unwrap();
        std::fs::copy(&fixture, local.path().join("logs_000000.parquet")).unwrap();
        let count = "SELECT count(*) AS n FROM logs";
        let expected = query_remote_json(local.path().to_str().unwrap(), count)
            .await
            .unwrap();
        assert!(expected[0]["n"].as_i64().unwrap() > 0, "{expected:?}");

        let rows = query_remote_json(&archive, count).await.unwrap();
        assert_eq!(rows, expected);

        let entries = query_remote(
            &archive,
            "SELECT timestamp, app, namespace, stream, line FROM logs ORDER BY timestamp",
        )
        .await
        .unwrap();
        assert_eq!(entries.len() as i64, expected[0]["n"].as_i64().unwrap());

        store.delete(&key).await.unwrap();
    }
}
