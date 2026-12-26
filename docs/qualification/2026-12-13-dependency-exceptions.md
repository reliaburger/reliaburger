# Dependency exception review, 13 December 2026

[#2036](https://github.com/reliaburger/reliaburger/issues/2036) tracks the
three "unmaintained" exceptions added on
[17 November](2026-11-17-dependency-exceptions.md) for chrono, chrono-tz and
humantime. This review removes one of them and keeps two.

## Removed: RUSTSEC-2026-0542 (humantime)

[object_store 0.14.3](https://crates.io/crates/object_store/0.14.3) no longer
depends on humantime; object_store was its only user in our graph. After
`cargo update -p object_store --precise 0.14.3`, Cargo.lock holds no
humantime, and `tests/suite/dependency_audit.rs` failed with
".cargo/audit.toml ignores RUSTSEC-2026-0542 but Cargo.lock no longer locks
humantime" until the exception went.

## Fewer users of chrono

The same refresh took two releases that moved to
[jiff](https://crates.io/crates/jiff):

- [rmcp 3.13.0](https://crates.io/crates/rmcp/3.13.0) makes chrono optional,
  and with it schemars no longer turns on its chrono feature.
- [prometheus-parse 0.3.0](https://crates.io/crates/prometheus-parse/0.3.0)
  uses jiff for sample timestamps. Its parsing API is unchanged, so
  `src/mayo/scrape.rs` builds as it was and its tests pass.

jiff 1.1 is now locked next to the jiff 0.2 that Reliaburger uses itself.

A new test, `only_known_dependencies_lock_chrono`, fails if any crate other
than these locks chrono.

## Kept: RUSTSEC-2026-0543 (chrono) and RUSTSEC-2026-0555 (chrono-tz)

Checked against crates.io on 13 December. No advisory lists a patched
version, and [chrono 0.4.46](https://crates.io/crates/chrono/0.4.46) is
covered like every other release.

| Crate (newest release) | chrono | What removing it would take |
| --- | --- | --- |
| [arrow-array 60.2.0](https://crates.io/crates/arrow-array/60.2.0), `-arith`, `-cast`, `-csv`, `-json`, [parquet 60.2.0](https://crates.io/crates/parquet/60.2.0) | required; chrono-tz optional | Replacing Arrow and Parquet as the metrics and log store format |
| [DataFusion 56.0.0](https://crates.io/crates/datafusion/56.0.0), eight crates | required; asks Arrow for chrono-tz itself | Replacing the query engine |
| [object_store 0.14.3](https://crates.io/crates/object_store/0.14.3) | required | Writing our own S3/GCS/file store client |
| [oci-client 0.18.0](https://crates.io/crates/oci-client/0.18.0) | required | Replacing the registry client used by image pulls and Pickle |
| openraft 0.9.26 | required | [openraft 0.10.2](https://crates.io/crates/openraft/0.10.2) has no chrono, but it's a breaking release of the crate whose storage and network traits our Raft layer implements: a migration of its own, likely with a protocol and state bump |

None of these is a small change, so both exceptions stay, under the existing
review date (`AUDIT_REVIEW_DUE`, 10 February 2027). The cheapest next step is
openraft 0.10, which would leave chrono only in the Arrow family,
object_store and oci-client; chrono-tz goes only when Arrow and DataFusion
drop it.
