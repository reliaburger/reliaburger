//! Parquet files on disk outlive the Arrow release that wrote them.

use std::collections::BTreeMap;
use std::path::Path;

use reliaburger::ketchup::log_store::LogStore;
use reliaburger::ketchup::types::{LogRecord, LogStream};
use reliaburger::mayo::rollup::{NodeRollup, RollupAggregate, RollupEntry};
use reliaburger::mayo::rollup_store::RollupStore;
use reliaburger::mayo::store::MayoStore;
use reliaburger::mayo::types::{MetricKey, MetricName, Sample};
use reliaburger::meat::NodeId;

/// The first timestamp in the sample data: 1 January 2026, 00:00 UTC.
const START: u64 = 1_767_225_600;

/// Writes the same small data set through the log store, the metrics store
/// and the rollup store, flushing each to Parquet under `dir`.
async fn write_samples(dir: &Path) {
    let mut logs = LogStore::new(dir.join("logs"));
    for (offset, (stream, line)) in [
        (LogStream::Stdout, "listening on :8080"),
        (LogStream::Stderr, "warning: slow request, 2.5 s"),
        (LogStream::Stdout, "unicode survives: café ✓"),
    ]
    .into_iter()
    .enumerate()
    {
        logs.ingest_at(
            START + offset as u64,
            &LogRecord {
                app: "web".into(),
                namespace: "default".into(),
                instance: "web-0".into(),
                stream,
                line: line.into(),
                position: None,
            },
        );
    }
    logs.append_at(START + 3, "job", "batch", LogStream::Stdout, "no instance");
    logs.flush().await.unwrap();

    let mut metrics = MayoStore::new(dir.join("metrics"));
    let key = MetricKey {
        name: MetricName::new("http_requests_total"),
        labels: BTreeMap::from([("app".to_string(), "web".to_string())]),
    };
    for step in 0..4u64 {
        metrics.insert(
            &key,
            Sample {
                timestamp: START + step * 10,
                value: step as f64 * 1.5,
            },
        );
    }
    metrics.insert(
        &MetricKey::simple("node_cpu_usage_percent"),
        Sample {
            timestamp: START,
            value: 42.25,
        },
    );
    metrics.flush().await.unwrap();

    let mut rollups = RollupStore::new(dir.join("rollups"));
    rollups.ingest(&NodeRollup {
        node_id: NodeId("node-1".into()),
        timestamp: START,
        part: 0,
        entries: vec![RollupEntry {
            metric_name: "node_cpu_usage_percent".into(),
            labels: BTreeMap::from([("node".to_string(), "node-1".to_string())]),
            aggregate: RollupAggregate {
                min: 1.0,
                max: 9.0,
                sum: 20.0,
                count: 4,
            },
        }],
    });
    rollups.flush().await.unwrap();
}

/// `tests/fixtures/parquet-datafusion-55` holds what [`write_samples`] wrote
/// with DataFusion 55.3.0 and parquet 59.3.3, the versions 0.3.6 ships, before
/// #1366 moved to DataFusion 56 and parquet 60. Never regenerate it: it stands
/// for the files a running node already has on disk.
fn fixture() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/parquet-datafusion-55")
}

/// Copies the fixture into a fresh directory, so a store that opens it can
/// write next to the old files without touching the checked-in ones.
fn copy_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for store in ["logs", "metrics", "rollups"] {
        std::fs::create_dir(dir.path().join(store)).unwrap();
        for entry in std::fs::read_dir(fixture().join(store)).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), dir.path().join(store).join(entry.file_name())).unwrap();
        }
    }
    dir
}

fn log_lines(entries: &[reliaburger::ketchup::types::LogEntry]) -> Vec<(u64, Option<&str>, &str)> {
    entries
        .iter()
        .map(|entry| {
            (
                entry.timestamp,
                entry.instance.as_deref(),
                entry.line.as_str(),
            )
        })
        .collect()
}

#[tokio::test]
async fn log_files_from_datafusion_55_still_answer_queries_next_to_new_ones() {
    let dir = copy_fixture();
    let mut logs = LogStore::new(dir.path().join("logs"));
    let old = logs
        .query("web", "default", None, None, None, None)
        .await
        .unwrap();
    assert_eq!(
        log_lines(&old),
        vec![
            (START, Some("web-0"), "listening on :8080"),
            (START + 1, Some("web-0"), "warning: slow request, 2.5 s"),
            (START + 2, Some("web-0"), "unicode survives: café ✓"),
        ]
    );
    assert_eq!(old[1].stream, LogStream::Stderr);
    let grep = logs
        .query("web", "default", None, None, Some("caf.+✓"), None)
        .await
        .unwrap();
    assert_eq!(grep.len(), 1);

    // The checkpoint in the old file's footer still carries the sequence on,
    // and a new file lands beside the old one instead of over it.
    logs.append_at(
        START + 10,
        "web",
        "default",
        LogStream::Stdout,
        "after the upgrade",
    );
    logs.flush().await.unwrap();
    assert!(dir.path().join("logs/logs_000000.parquet").exists());
    assert!(dir.path().join("logs/logs_000001.parquet").exists());
    let both = logs
        .query("web", "default", None, None, None, None)
        .await
        .unwrap();
    assert_eq!(both.len(), 4);
    assert_eq!(both[3].line, "after the upgrade");
    assert!(both[3].sequence > both[2].sequence);
    let job = logs
        .query("job", "batch", None, None, None, None)
        .await
        .unwrap();
    assert_eq!(log_lines(&job), vec![(START + 3, None, "no instance")]);
}

#[tokio::test]
async fn metric_files_from_datafusion_55_still_answer_queries_next_to_new_ones() {
    let dir = copy_fixture();
    let mut metrics = MayoStore::new(dir.path().join("metrics"));
    metrics.insert(
        &MetricKey::simple("node_cpu_usage_percent"),
        Sample {
            timestamp: START + 60,
            value: 7.5,
        },
    );
    metrics.flush().await.unwrap();

    let mut requests = metrics
        .query("http_requests_total", START, START + 100)
        .await
        .unwrap();
    requests.sort_by_key(|row| row.0);
    let values: Vec<(u64, &str, f64)> = requests
        .iter()
        .map(|(timestamp, _, labels, value)| (*timestamp, labels.as_str(), *value))
        .collect();
    assert_eq!(
        values,
        vec![
            (START, r#"{"app":"web"}"#, 0.0),
            (START + 10, r#"{"app":"web"}"#, 1.5),
            (START + 20, r#"{"app":"web"}"#, 3.0),
            (START + 30, r#"{"app":"web"}"#, 4.5),
        ]
    );
    let mut cpu = metrics
        .query("node_cpu_usage_percent", START, START + 100)
        .await
        .unwrap();
    cpu.sort_by_key(|row| row.0);
    let cpu: Vec<(u64, f64)> = cpu.iter().map(|row| (row.0, row.3)).collect();
    assert_eq!(cpu, vec![(START, 42.25), (START + 60, 7.5)]);
}

#[tokio::test]
async fn rollup_files_from_datafusion_55_still_answer_queries_and_dedupe() {
    let dir = copy_fixture();
    let mut rollups = RollupStore::new(dir.path().join("rollups"));
    rollups.hydrate_seen_windows().await.unwrap();
    let resent = NodeRollup {
        node_id: NodeId("node-1".into()),
        timestamp: START,
        part: 0,
        entries: Vec::new(),
    };
    assert!(
        !rollups.ingest(&resent),
        "the old file's window was not seen"
    );
    let rows = rollups
        .query_owned_rows(None, START, START + 60)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].row.metric_name, "node_cpu_usage_percent");
    assert_eq!(rows[0].row.value, 20.0);
    let aggregates = rollups
        .query_cluster_aggregates("node_cpu_usage_percent", START, START + 60)
        .await
        .unwrap();
    assert_eq!(aggregates.len(), 1);
}

/// What a reader of the file depends on, leaving out `created_by`, which
/// names the writer's version.
fn layout(path: &Path) -> Vec<String> {
    use datafusion::parquet::basic::Encoding;
    use datafusion::parquet::file::reader::{FileReader, SerializedFileReader};
    let reader = SerializedFileReader::new(std::fs::File::open(path).unwrap()).unwrap();
    let metadata = reader.metadata();
    let file = metadata.file_metadata();
    let mut layout = vec![format!("format version {}", file.version())];
    for (key, value) in file
        .key_value_metadata()
        .into_iter()
        .flatten()
        .map(|kv| (&kv.key, &kv.value))
    {
        // Mayo's publication id is random per flush; its presence is what matters.
        let value = if key == "reliaburger.mayo.publication" {
            None
        } else {
            value.as_ref()
        };
        layout.push(format!("metadata {key} = {value:?}"));
    }
    for column in file.schema_descr().columns() {
        layout.push(format!(
            "column {} {:?} {:?} {:?} max_def {}",
            column.path(),
            column.physical_type(),
            column.logical_type_ref(),
            column.converted_type(),
            column.max_def_level()
        ));
    }
    for group in metadata.row_groups() {
        for column in group.columns() {
            let has_levels = column.column_descr().max_def_level() > 0
                || column.column_descr().max_rep_level() > 0;
            // The chunk's encoding list is a summary; each page header names
            // its own encodings, and the page statistics below compare those.
            // Parquet 59 listed RLE, the level encoding, on every chunk;
            // parquet 60 lists it only on a column that has levels, which a
            // required column doesn't.
            assert!(
                column.page_encoding_stats().is_some()
                    || column.page_encoding_stats_mask().is_some(),
                "{} has no page encoding statistics",
                path.display()
            );
            let mut encodings: Vec<String> = column
                .encodings()
                .filter(|encoding| has_levels || *encoding != Encoding::RLE)
                .map(|encoding| format!("{encoding:?}"))
                .collect();
            encodings.sort();
            layout.push(format!(
                "chunk {} {:?} {encodings:?} pages {:?} statistics {}",
                column.column_path(),
                column.compression(),
                (
                    column.page_encoding_stats(),
                    column.page_encoding_stats_mask()
                ),
                column.statistics().is_some()
            ));
        }
    }
    layout
}

#[tokio::test]
async fn parquet_written_today_keeps_the_datafusion_55_layout() {
    let dir = tempfile::tempdir().unwrap();
    write_samples(dir.path()).await;
    for file in [
        "logs/logs_000000.parquet",
        "metrics/metrics_000000.parquet",
        "rollups/rollup_000000.parquet",
    ] {
        assert_eq!(
            layout(&dir.path().join(file)),
            layout(&fixture().join(file)),
            "{file} changed layout"
        );
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("logs/ingest-checkpoint.json")).unwrap(),
        std::fs::read_to_string(fixture().join("logs/ingest-checkpoint.json")).unwrap()
    );
}
