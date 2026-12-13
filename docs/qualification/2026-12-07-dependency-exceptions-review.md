# Dependency exception review, 7 December 2026

This is the review the 10 December deadline asked for. `make audit` fails on
every pull request and merge group from 00:00 UTC on 11 December until the
date moves, so the review has to land before then.

It keeps all six exceptions in `.cargo/audit.toml` and removes none. No
release we could take with `cargo update` drops any of the crates, and no new
advisory touches our lockfile. Upstream is moving, though: two releases and
one merged change since 17 November take us closer, and they're listed below
so the next review knows where to look.

The next review is due by **10 February 2027**, nine weeks from today. That
date is a proposal, and the maintainer's call: it lives in one place,
`AUDIT_REVIEW_DUE` in the `Makefile`, and
`audit_review_date_is_one_date_in_the_makefile_and_audit_toml` in
`tests/suite/dependency_audit.rs` fails unless the `Next review:` line in
`.cargo/audit.toml` names the same date.

## What `cargo audit` reports

With the exceptions moved aside, `cargo audit` against RustSec database
commit [`3fb8d8a3`](https://github.com/rustsec/advisory-db/commit/3fb8d8a3cefedbe6f98a6ecea0b2af55080e800b)
(1,627 advisories) reports exactly the six findings we already excuse:

| Advisory | Locked package | Patched |
| --- | --- | --- |
| [RUSTSEC-2026-0542](https://rustsec.org/advisories/RUSTSEC-2026-0542) | humantime 2.4.0 | none |
| [RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543) | chrono 0.4.45 | none |
| [RUSTSEC-2026-0555](https://rustsec.org/advisories/RUSTSEC-2026-0555) | chrono-tz 0.10.4 | none |
| [RUSTSEC-2026-0374](https://rustsec.org/advisories/RUSTSEC-2026-0374) | basic-toml 0.1.10 | none |
| [RUSTSEC-2026-0173](https://rustsec.org/advisories/RUSTSEC-2026-0173) | proc-macro-error2 2.0.1 | none |
| [RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620) | curve25519-dalek 4.1.3 | `>=5.1.0` |

With them in place, `make audit` passes. That's the `release-1-3-6` train at
`fc2a8a02b`: 747 locked packages, lockfile SHA-256
`a7ed7bcb753d50eddc5352f8da4e2db245db3e692e6f01b18fda6bb17a1dc1fc`. This
review doesn't change the train's lockfile.

### On `main`

`main` at `e2cd49f50` has the same six exceptions and the same paths to each
excused crate, but it still locked serde_json 1.0.154, so `cargo audit`
there also reported two vulnerabilities RustSec published on 6 December:
[RUSTSEC-2026-0649](https://rustsec.org/advisories/RUSTSEC-2026-0649)
(deserializing `RawValue` from a `Map` skips JSON validation) and
[RUSTSEC-2026-0650](https://rustsec.org/advisories/RUSTSEC-2026-0650)
(parsing a `Value` from untrusted input can overflow the stack). Both are
patched in [serde_json 1.0.157](https://crates.io/crates/serde_json/1.0.157),
which the train has locked since
[`c3f40aea`](https://github.com/reliaburger/reliaburger/commit/c3f40aea2b5a19b72d078a44eedacee00ce7ca66).
`main` takes the same `cargo update -p serde_json --precise 1.0.157`, a
lockfile-only change. After it, `make audit` passes on `main` with 747
locked packages and lockfile SHA-256
`3a96f24c87867062fd65a86e6eeb33903be6c3550f308f061c0d0165fbf40cf0`.

### The red audits of 22 and 23 November

`ci.yml`'s nightly on `main` failed its dependency advisory audit on
[22 November](https://github.com/reliaburger/reliaburger/actions/runs/45017121517)
and [23 November](https://github.com/reliaburger/reliaburger/actions/runs/45176349150),
and `security.yml`'s weekly audit failed on
[23 November](https://github.com/reliaburger/reliaburger/actions/runs/45194909794).
Those were new vulnerabilities, not the exceptions: RustSec published
[RUSTSEC-2026-0592](https://rustsec.org/advisories/RUSTSEC-2026-0592)
(url 2.5.8, stack overflow in `Url::origin()` on nested `blob:` URLs) on
20 November and
[RUSTSEC-2026-0595](https://rustsec.org/advisories/RUSTSEC-2026-0595)
(parquet 59.3.2, Bloom filters written as plaintext in encrypted Parquet) on
23 November. Both had patched releases, and we took them:
[`01ddf00f`](https://github.com/reliaburger/reliaburger/commit/01ddf00fa07521df2e599af9a47b31430a8fa377)
raised url to 2.5.9 and
[`ef897788`](https://github.com/reliaburger/reliaburger/commit/ef897788cf48fef0e0d90b1426d8a28339b207c4)
raised parquet to 59.3.3. The
[nightly of 24 November](https://github.com/reliaburger/reliaburger/actions/runs/45406224170)
was green again. So a red audit with a dated `Solution: Upgrade to` line is a
new advisory to upgrade past; only the message `dependency advisory exceptions
expired` means this review is due.

## Kept: chrono, chrono-tz and humantime (#2036)

`cargo tree -i <crate> -e normal,build --depth 1` on the train:

- **chrono 0.4.45**: arrow 59.3.2 and 59.3.3 (`arrow-arith`, `-array`,
  `-cast`, `-csv`, `-json`), parquet 59.3.3, eight DataFusion 55.3.0 crates,
  chrono-tz, object_store 0.13.2 and 0.14.2, oci-client 0.18.0, openraft
  0.9.26 and openraft-macros 0.9.25, prometheus-parse 0.2.5, rmcp 3.11.0
  and schemars 1.2.3.
- **chrono-tz 0.10.4**: arrow-array 59.3.3 and datafusion-functions 55.3.0.
- **humantime 2.4.0**: object_store 0.13.2 (through DataFusion 55) and
  0.14.2 (ours).

[chrono 0.4.45](https://crates.io/crates/chrono),
[chrono-tz 0.10.4](https://crates.io/crates/chrono-tz) and
[humantime 2.4.0](https://crates.io/crates/humantime) are still the newest
releases, and none of the advisories lists a patched version.

### Upstream, as of 7 December

| Crate | Locked | Newest | Newest still needs | Semver-compatible? | Removes an exception? |
| --- | --- | --- | --- | --- | --- |
| [arrow / parquet](https://crates.io/crates/arrow) | 59.3.2 / 59.3.3 | [60.2.0](https://crates.io/crates/arrow/60.2.0) (21 Nov) | chrono (`arrow-arith`, `-array`, `-cast`, `-csv`, `-json`, [parquet](https://crates.io/crates/parquet/60.2.0)); chrono-tz optional in [arrow-array](https://crates.io/crates/arrow-array/60.2.0) | No (#1366) | No |
| [DataFusion](https://crates.io/crates/datafusion) | 55.3.0 | [56.0.0](https://crates.io/crates/datafusion/56.0.0) (24 Nov) | `chrono ^0.4.45`; arrow `^60.1.0` with `features = ["prettyprint", "chrono-tz"]`; [datafusion-functions](https://crates.io/crates/datafusion-functions/56.0.0) `chrono-tz ^0.10.4`; `object_store ^0.14.2` | No (#1366) | No. It would drop object_store 0.13.2, but 0.14.2 still needs humantime |
| [object_store](https://crates.io/crates/object_store) | 0.13.2, 0.14.2 | [0.14.2](https://crates.io/crates/object_store/0.14.2) (15 Sep) | chrono, humantime | n/a | Not yet: see below |
| [openraft](https://crates.io/crates/openraft) | 0.9.26 | [0.10.2](https://crates.io/crates/openraft/0.10.2) (30 Nov) | nothing: 0.10.1 and 0.10.2 dropped chrono ([0.10.0](https://crates.io/crates/openraft/0.10.0) still had it) | No (0.9 to 0.10 is a breaking API change) | No: the others still lock chrono |
| [oci-client](https://crates.io/crates/oci-client) | 0.18.0 | [0.18.0](https://crates.io/crates/oci-client/0.18.0) | `chrono ^0.4` | n/a | No |
| [rmcp](https://crates.io/crates/rmcp) | 3.11.0 | [3.12.1](https://crates.io/crates/rmcp/3.12.1) (2 Dec) | `jiff ^1`; chrono only behind its default `chrono` feature, which our `default-features = false` leaves off | Yes | No: the others still lock chrono |
| [schemars](https://crates.io/crates/schemars) | 1.2.3 | [1.2.3](https://crates.io/crates/schemars/1.2.3) | chrono optional (`chrono04`), which rmcp 3.11 turns on | n/a | No |
| [prometheus-parse](https://crates.io/crates/prometheus-parse) | 0.2.5 | [0.3.0](https://crates.io/crates/prometheus-parse/0.3.0) (2 Dec) | `jiff ^1`, no chrono | No (0.2 to 0.3) | No: the others still lock chrono |

So `cargo update` can't remove any of the three. `cargo update --dry-run`
would take rmcp 3.12.1 and openraft-macros 0.9.26, and chrono stays locked
through a dozen other crates, so this review doesn't take them: they'd add
jiff 1.1.0 next to the jiff 0.2.46 we already lock and retire nothing.

What moved since 17 November:

- **humantime is on its way out of object_store.**
  [apache/arrow-rs-object-store#938](https://github.com/apache/arrow-rs-object-store/pull/938),
  merged on 5 December, replaces the dependency with a copy of the code
  ([#910](https://github.com/apache/arrow-rs-object-store/issues/910) is
  closed). No release carries it yet: the newest
  [tag](https://github.com/apache/arrow-rs-object-store/tags) is v0.14.2.
  Once a 0.14.x release ships it, `cargo update -p object_store@0.14.2`
  removes humantime from our own object_store, but DataFusion 55 still locks
  object_store 0.13.2. Removing RUSTSEC-2026-0542 needs both that release and
  the DataFusion 56 move in #1366 (DataFusion 56 requires
  `object_store ^0.14.2`), unless a 0.13.x backport appears. chrono in
  object_store is still open
  ([#909](https://github.com/apache/arrow-rs-object-store/issues/909)).
- **Arrow is starting on chrono.**
  [apache/arrow-rs#12343](https://github.com/apache/arrow-rs/issues/12343),
  making parquet's chrono dependency optional, was closed as completed on
  23 November, but parquet 60.2.0 still requires it, so the change is
  unreleased. Replacing chrono with jiff across Arrow is still open
  ([apache/arrow-rs#9183](https://github.com/apache/arrow-rs/issues/9183)).
- **openraft 0.10.2, rmcp 3.12 and prometheus-parse 0.3.0 no longer need
  chrono.** Each removes one path to chrono, not chrono itself. prometheus-parse
  0.3.0, its first release since December 2023, also answers #2036's question
  about whether it's unmaintained.

## Kept: basic-toml and proc-macro-error2 (#1271)

| Advisory and locked package | What we checked | Verdict |
| --- | --- | --- |
| [RUSTSEC-2026-0374](https://rustsec.org/advisories/RUSTSEC-2026-0374), basic-toml 0.1.10 | [basic-toml 0.1.10](https://crates.io/crates/basic-toml/0.1.10) is still the newest. It comes only from [i18n-config 0.4.8](https://crates.io/crates/i18n-config/0.4.8), still the newest, which requires `basic-toml ^0.1`. Every age release, [age 0.13.0](https://crates.io/crates/age/0.13.0) included, reaches it through `i18n-embed-fl`. Compile time only. | Kept until 10 February 2027 ([#1271](https://github.com/reliaburger/reliaburger/issues/1271)). |
| [RUSTSEC-2026-0173](https://rustsec.org/advisories/RUSTSEC-2026-0173), proc-macro-error2 2.0.1 | [proc-macro-error2 2.0.1](https://crates.io/crates/proc-macro-error2/2.0.1) is still the newest. It comes only from i18n-embed-fl 0.9.4, through age 0.11.5. [age 0.13.0](https://crates.io/crates/age/0.13.0), published 1 December, takes `i18n-embed-fl ^0.10`, whose [0.10.1](https://crates.io/crates/i18n-embed-fl/0.10.1) uses `proc-macro-error3`. | Kept until 10 February 2027. age 0.13 would remove it. |

## Kept: curve25519-dalek 4.1.3 (#2568)

[RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620) is
still excused for the reason the
[29 November review](2026-11-29-dependency-exceptions.md) gives: the AVX-512
backend isn't compiled on stable. What changed is that there's now a release
to move to. [age 0.13.0](https://crates.io/crates/age/0.13.0) (1 December)
requires `x25519-dalek ^3` and `curve25519-dalek ^5`, which brings in
[curve25519-dalek 5.1.0](https://crates.io/crates/curve25519-dalek/5.1.0),
the patched release. It also requires `p256 ^0.14`, whose
[elliptic-curve 0.14](https://crates.io/crates/elliptic-curve/0.14.0) takes
`crypto-bigint ^0.7.5`, so it doesn't bring back the crypto-bigint 0.5 of
[RUSTSEC-2026-0387](https://rustsec.org/advisories/RUSTSEC-2026-0387)
that sent us back from age 0.12. `lock_file_has_no_crypto_bigint_with_timing_leaks_and_audit_needs_no_exception_for_it`
still checks that every locked crypto-bigint is 0.7.6 or newer.

age 0.11 to 0.13 is a breaking upgrade, so it isn't part of this review. It
belongs to [#2568](https://github.com/reliaburger/reliaburger/issues/2568),
and it would remove two exceptions at once: RUSTSEC-2026-0620 and
RUSTSEC-2026-0173. basic-toml would stay.

## What would remove what

| Change | Owner | Removes |
| --- | --- | --- |
| age 0.11.5 to 0.13.0 | [#2568](https://github.com/reliaburger/reliaburger/issues/2568) | RUSTSEC-2026-0620, RUSTSEC-2026-0173 |
| DataFusion 55 to 56 and arrow 59 to 60, plus an object_store 0.14 release with [#938](https://github.com/apache/arrow-rs-object-store/pull/938) | [#1366](https://github.com/reliaburger/reliaburger/issues/1366), [#2036](https://github.com/reliaburger/reliaburger/issues/2036) | RUSTSEC-2026-0542 |
| DataFusion 56 and arrow 60 alone | #1366 | Nothing: arrow 60.2.0 and DataFusion 56.0.0 still need chrono and chrono-tz, and object_store 0.14.2 still needs humantime |
| openraft 0.10, rmcp 3.12, prometheus-parse 0.3 | #2036 | Nothing yet; each is one fewer path to chrono |
| Arrow, DataFusion, object_store and oci-client off chrono | upstream | RUSTSEC-2026-0543, RUSTSEC-2026-0555 |

The tests in `tests/suite/dependency_audit.rs` fail as soon as an exception
outlives its crate in `Cargo.lock`, so whichever of these lands first must
delete its exception in the same change.

## The new deadline

The next review is due by **10 February 2027**. That's later than the four
weeks the last two reviews used: every remaining exception is an
unmaintained notice or a backend we don't compile, none has a fix that
`cargo update` can take, and the tests above catch an exception that
outlives its crate. A new advisory fails the audit on its own, whatever the
date. If the maintainer wants it sooner (after the object_store release, say),
change `AUDIT_REVIEW_DUE` in the `Makefile` and the `Next review:` line in
`.cargo/audit.toml`; the test fails if they disagree.

## Reproduce the review

```sh
make audit
mv .cargo/audit.toml /tmp/audit.toml && cargo audit; mv /tmp/audit.toml .cargo/audit.toml
cargo tree -i chrono -e normal,build --depth 1
cargo tree -i chrono-tz -e normal,build --depth 1
cargo tree -i humantime -e normal,build --depth 1
cargo update --dry-run --verbose
cargo nextest run --test suite dependency_audit
curl -s -A reliaburger-audit https://crates.io/api/v1/crates/object_store
curl -s -A reliaburger-audit https://crates.io/api/v1/crates/age/0.13.0/dependencies
```

With the exceptions moved aside, `cargo audit` should report exactly the six
findings in the first table.

## Update, 8 December 2026: age 0.13 removes two exceptions

The age bump this review left to
[#2568](https://github.com/reliaburger/reliaburger/issues/2568) is done on
branch `0-4-0/age-0-13`, for 0.4.0. It moves
[age](https://crates.io/crates/age/0.13.0) from 0.11.5 to 0.13.0, and
`.cargo/audit.toml` drops two exceptions:

| Advisory | Why it's gone |
| --- | --- |
| [RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620), curve25519-dalek 4.1.3 | age 0.13 takes x25519-dalek 3.0.0 and curve25519-dalek 5.1.0, the patched release. curve25519-dalek 4 and x25519-dalek 2 leave `Cargo.lock`. |
| [RUSTSEC-2026-0173](https://rustsec.org/advisories/RUSTSEC-2026-0173), proc-macro-error2 2.0.1 | age 0.13 takes i18n-embed-fl 0.10.1, which uses proc-macro-error3. proc-macro-error2 leaves `Cargo.lock`. |

[RUSTSEC-2026-0374](https://rustsec.org/advisories/RUSTSEC-2026-0374)
(basic-toml) stays, as this review predicted: i18n-config 0.4.8 still requires
it, through i18n-embed-fl 0.10.1 and i18n-embed-impl 0.8.4. The chrono,
chrono-tz and humantime exceptions are untouched. With the exceptions moved
aside, `cargo audit` against RustSec database commit
[`b5747e8b`](https://github.com/rustsec/advisory-db/commit/b5747e8b3a855e37e7667a550df07110e553de13)
(1,627 advisories) now reports exactly the four that remain, and `make audit`
passes. The lockfile holds 770 packages (747 before), SHA-256
`36017eb9c9a0a61075c6bbad74aa6bdbf3ef7d469bc0054476dc58169bcccd5a`.

`tests/suite/dependency_audit.rs` replaces
`only_x25519_locks_curve25519_dalek_4_and_audit_excuses_it_only_while_locked`
with `lock_file_has_no_curve25519_dalek_before_5_1_and_audit_needs_no_exception_for_it`,
and adds `lock_file_has_no_proc_macro_error2_and_audit_needs_no_exception_for_it`.
`lock_file_has_no_crypto_bigint_with_timing_leaks_and_audit_needs_no_exception_for_it`
still passes: age 0.13 brings P-256, P-384 and P-521 code back (through its
tag recipients and hpke), but on crypto-bigint 0.7.12.

What else moved in the lockfile:

- curve25519-dalek 5.1.0 and x25519-dalek 3.0.0 are each locked once. Only
  age, age-core, hpke and x-wing use them; nothing else in our graph does.
- Duplicate-version sets go from 52 to 50. age's move retires the second copy
  of base64 (0.21.7), chacha20 (0.9.1), rustc-hash (1.1.0) and self_cell
  (0.10.3). It adds one: nom 8.0.0 for age and age-core, next to the nom 7.1.3
  that x509-parser, der-parser, asn1-rs and cel use.
- New crates: hpke, ml-kem, x-wing, kem, module-lattice, sha3, turboshake and
  the RustCrypto elliptic-curve 0.14 family (p256, p384, p521, primefield,
  crypto-bigint 0.7.12, der 0.8, pkcs8 0.11, spki 0.8, sec1 0.8). They come
  with age 0.13's post-quantum and tag recipients, which aren't optional.

### The file format didn't change

age 0.13 writes the same age v1 format with the same X25519 and scrypt
stanzas. Before the bump, the 0.11.5 build sealed a set of fixtures, now in
`tests/fixtures/age/0.11/`: an `ENC[AGE:...]` value, a binary seal, the root
CA backup to a passphrase and to a recipient, and an operator key file in
`relish secret keygen`'s format. Tests open each one, alongside the age 0.10
fixtures that were already there. They passed on 0.11.5 before the bump and
on 0.13.0 after it.

The other direction can't be tested in one build, since Cargo would lock both
versions, so it was checked by hand with two throwaway programs, one on age
0.11.5 and one on 0.13.0. With a key from each version, each sealed to X25519
(armoured and binary) and to a passphrase, and the other opened it: all 20
combinations returned the plaintext. A unit test now checks that a new seal is
age v1 with one `X25519` stanza (ignoring age's random `-grease` stanzas),
which every age release since 0.10 reads. So no protocol or state bump is
needed, and existing clusters' secrets, root backups and export keys keep
working.

age 0.13 deprecates X25519 keys in favour of post-quantum ones (`age1pq1...`),
which older age releases can't open. We stay on X25519: switching would be a
format change, and the maintainer's call. `src/sesame/age_classic.rs` is the
only module that uses the deprecated API. Two smaller changes come with 0.13:
it refuses an upper-case `AGE1...` recipient (0.11 accepted one), and it
again refuses keys with non-zero Bech32 padding bits, which 0.11 also did.
