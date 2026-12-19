# One zstd line: DataFusion 56 and Arrow 60, 8 December 2026

This records how the last of the zstd 0.13 work in
[#1366](https://github.com/reliaburger/reliaburger/issues/1366) was finished,
on branch `0-4-0/datafusion-56` for 0.4.0. It removes no exception from
`.cargo/audit.toml` and adds none.

The 13 zstd advisories themselves
([RUSTSEC-2026-0391](https://rustsec.org/advisories/RUSTSEC-2026-0391) and
0395 to 0406) left `.cargo/audit.toml` on 12 November, when zstd 0.13.4 and
zstd-safe 7.4.0 patched the old line
([the 12 November review](2026-11-12-dependency-exceptions.md)). What was
left was moving Arrow and Parquet onto zstd 0.14, so `Cargo.lock` holds one
zstd line, and a test that keeps it there.

## What moved

`datafusion = "55"` became `"56"` in `Cargo.toml`, and
`cargo update -p datafusion` moved the lockfile. Reliaburger takes Arrow and
Parquet only through DataFusion's re-exports, so nothing else in
`Cargo.toml` changed.

| Crate | Before | After |
| --- | --- | --- |
| [datafusion](https://crates.io/crates/datafusion/56.0.0) and its 30 sub-crates | 55.3.0 | 56.0.0 |
| [arrow](https://crates.io/crates/arrow/60.2.0) and its 13 sub-crates, plus the new `arrow-cmp` | 59.3.2 / 59.3.3 | 60.2.0 |
| [parquet](https://crates.io/crates/parquet/60.2.0) | 59.3.3 | 60.2.0 |
| [zstd](https://crates.io/crates/zstd/0.14.3) | 0.13.4 and 0.14.3 | 0.14.3 |
| [zstd-safe](https://crates.io/crates/zstd-safe/8.2.0) | 7.4.0 and 8.2.0 | 8.2.0 |
| [object_store](https://crates.io/crates/object_store/0.14.2) | 0.13.2 and 0.14.2 | 0.14.2 |
| [sqlparser](https://crates.io/crates/sqlparser/0.63.0) | 0.62.0 | 0.63.0 |
| [brotli](https://crates.io/crates/brotli/9.1.5), brotli-decompressor, alloc-no-stdlib, alloc-stdlib | 8.0.4, 5.0.3, 2.0.4, 0.2.4 | 9.1.5, 6.4.2, 3.0.0, 0.3.0 |
| [comfy-table](https://crates.io/crates/comfy-table/8.0.1), atoi, blake2 | 7.2.2, 2.0.0, 0.10.6 | 8.0.1, 3.1.1, 0.11.0 |
| [parking_lot](https://crates.io/crates/parking_lot/0.13.0), parking_lot_core, lock_api | 0.12.5, 0.9.12, 0.4.14 | 0.12.5 and 0.13.0, 0.9.12 and 0.10.0, 0.4.14 and 0.5.0 |
| cmov, ctutils (through blake2 0.11) | none | 0.5.4, 0.4.9 |

`Cargo.lock` went from 747 to 751 packages. `cargo tree -d -e normal,build
--target all` lists 56 crates with more than one version, one more than
before: zstd, zstd-safe and object_store dropped out; parking_lot,
parking_lot_core, lock_api and redox_syscall (Redox only, never compiled for
our targets) came in, because DataFusion 56 asks for parking_lot 0.13 while
tokio, crossterm, object_store and i18n-embed stay on 0.12.

[include-flate-compress](https://crates.io/crates/include-flate-compress/0.3.5),
which rust-embed's compression feature uses, already required `zstd ^0.14`
from 0.3.5, so it needed nothing.

## Code

One signature changed. `TableProvider::scan` takes its projection as
`Option<&[usize]>` instead of `Option<&Vec<usize>>`, so Mayo's streamed
Parquet table in `src/mayo/scan.rs` follows it. Nothing else in `src/`
needed a change, and clippy (1.98.0, `-D warnings`) reports no new
deprecation.

## Parquet on disk

Every node has log, metric and rollup files that Parquet 59 wrote, so before
the bump we flushed a fixed data set through each of the three stores with
DataFusion 55.3.0 and Parquet 59.3.3 and committed the files as
`tests/fixtures/parquet-datafusion-55/`. `tests/suite/parquet_format.rs`
checks, with the new versions:

- each store answers queries from the old files, including a regular
  expression over a non-ASCII line and a nullable column;
- the log store resumes its sequence from the old file's footer checkpoint
  and writes its next file beside the old one, and a query reads both;
- the rollup store hydrates its seen windows from the old file and refuses a
  re-sent window;
- a file written today has the fixture's schema, codecs, footer metadata
  and page encodings.

The one difference was in the column chunk's list of encodings, a summary
field. Parquet 59 always listed RLE there, the encoding of definition and
repetition levels; Parquet 60 lists it only for a column that has levels, so
required columns now list `PLAIN, RLE_DICTIONARY`. The pages are encoded as
before and readers don't decode from that list. pyarrow 26.0.1 read the
fixture and the new files and returned the same rows. On-disk data didn't
change, so `state` in `src/compatibility.rs` stays as it is.

## The guard

`lock_file_has_only_zstd_0_14_3_and_audit_needs_no_exception_for_it` in
`tests/suite/dependency_audit.rs` replaces the two zstd tests. It fails if
`Cargo.lock` holds any zstd older than 0.14.3 or zstd-safe older than 8.2.0,
if it holds more than one copy of either, or if `.cargo/audit.toml` ignores
any of the 13 IDs. It failed before the bump and passes after it.

## The audit

`make audit` passes against RustSec database commit
[`b5747e8b`](https://github.com/rustsec/advisory-db/commit/b5747e8b3a855e37e7667a550df07110e553de13).
With `.cargo/audit.toml` moved aside, `cargo audit` reports exactly the six
findings we already excuse, so none of them became stale:

| Advisory | Locked package | Still locked by |
| --- | --- | --- |
| [RUSTSEC-2026-0542](https://rustsec.org/advisories/RUSTSEC-2026-0542) | humantime 2.4.0 | object_store 0.14.2 only, now that 0.13.2 is gone |
| [RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543) | chrono 0.4.45 | Arrow 60, Parquet 60, DataFusion 56, object_store, oci-client, openraft, prometheus-parse, rmcp, schemars |
| [RUSTSEC-2026-0555](https://rustsec.org/advisories/RUSTSEC-2026-0555) | chrono-tz 0.10.4 | arrow-array 60.2.0, datafusion-functions 56.0.0 |
| [RUSTSEC-2026-0374](https://rustsec.org/advisories/RUSTSEC-2026-0374) | basic-toml 0.1.10 | i18n-config, through age 0.11.5 |
| [RUSTSEC-2026-0173](https://rustsec.org/advisories/RUSTSEC-2026-0173) | proc-macro-error2 2.0.1 | i18n-embed-fl 0.9.4, through age 0.11.5 |
| [RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620) | curve25519-dalek 4.1.3 | x25519-dalek 2, through age 0.11.5 |

What changed for the next review: RUSTSEC-2026-0542 now needs only an
object_store 0.14 release carrying
[apache/arrow-rs-object-store#938](https://github.com/apache/arrow-rs-object-store/pull/938),
since DataFusion 56 dropped object_store 0.13.2. The review date,
10 February 2027, doesn't move.

## Build

Release builds on the M-series laptop, `cargo build --release --bins -j 3`,
`CARGO_INCREMENTAL=0`:

| | DataFusion 55 | DataFusion 56 |
| --- | --- | --- |
| `bun` | 116,218,224 bytes | 122,239,552 bytes (+6.0 MB, +5.2%) |
| `relish` | 113,022,336 bytes | 118,560,992 bytes (+5.5 MB, +4.9%) |
| Wall time | 1,555 s, from an empty target directory (550 crates) | 1,228 s, rebuilding the 82 crates the bump changed |

The two times aren't a like-for-like pair: the second build reused every
crate the bump didn't touch, and a clean build on DataFusion 56 wasn't
timed. The size growth is
DataFusion's and Arrow's own; Reliaburger's code didn't grow. Trimming
DataFusion's default features (its bzip2, xz and gzip codecs and its
crypto, encoding and Unicode functions, which Mayo and Ketchup may not use)
could win some of it back, but that is a separate change with its own query
tests, not part of this move.
