//! Mayo — time-series metrics database.
//!
//! Built on Arrow RecordBatches for in-memory storage, DataFusion for
//! SQL queries, Parquet for persistence, and object_store for
//! local/S3/GCS storage abstraction. The same architecture as
//! InfluxDB IOx.

pub mod alert;
pub mod collector;
pub mod flush_schedule;
pub mod job_metrics;
pub mod load;
pub mod query_fanout;
pub mod rollup;
pub mod rollup_generator;
pub mod rollup_store;
pub mod rollup_worker;
pub(crate) mod scan;
pub mod scrape;
pub mod series;
pub mod store;
pub mod types;
pub mod webhook;
