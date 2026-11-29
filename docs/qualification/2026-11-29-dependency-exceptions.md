# Dependency exception review, 29 November 2026

On 29 November RustSec published
[RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620)
against curve25519-dalek: "Scalar Multiplication Arithmetic Bug in AVX-512
Backend" ([advisory-db source](https://github.com/rustsec/advisory-db/blob/main/crates/curve25519-dalek/RUSTSEC-2026-0620.md),
[upstream write-up](https://github.com/dalek-cryptography/curve25519-dalek/issues/934)).
Our `make audit` denies warnings, so the audit failed on the 0.3.4 train
(`release-1-3-4`, frozen candidate `8e592387c`), which locks
curve25519-dalek 4.1.3.

This review adds one exception. It removes none. The five kept on
[17 November](2026-11-17-dependency-exceptions.md) are unchanged, and so is
the review deadline, **10 December 2026**, which `make audit` already
enforces.

## Added: curve25519-dalek 4.1.3

| Advisory and locked package | Where it comes from | Verdict |
| --- | --- | --- |
| [RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620), [curve25519-dalek 4.1.3](https://crates.io/crates/curve25519-dalek/4.1.3) | Only [x25519-dalek 2.0.1](https://crates.io/crates/x25519-dalek/2.0.1), which [age 0.11.5](https://crates.io/crates/age/0.11.5) requires (`x25519-dalek ^2`) for its X25519 recipients. `cargo tree -i curve25519-dalek -e normal,build` shows that one path. No ed25519-dalek is locked. | Not affected: the AVX-512 backend isn't compiled. Kept until 10 December 2026 (#2568). |

### The vulnerable backend isn't in our build

The advisory says that in 4.0.0 to 4.1.3 the AVX-512 backend is used only
when "the crate must be compiled with nightly and the CPU it's being run on
must have `avx512ifma` and `avx512vl`". The 4.1.3 source agrees. Its
`build.rs` sets `cfg(nightly)` only for a nightly compiler:

```rust
if rustc_version::version_meta()
    .expect("failed to detect rustc version")
    .channel
    == rustc_version::Channel::Nightly
{
    println!("cargo:rustc-cfg=nightly");
}
```

and every AVX-512 path in `src/backend/mod.rs` sits behind it:

```rust
fn get_selected_backend() -> BackendKind {
    #[cfg(all(curve25519_dalek_backend = "simd", nightly))]
    {
        cpufeatures::new!(cpuid_avx512, "avx512ifma", "avx512vl");
        ...
            return BackendKind::Avx512;
    }
    #[cfg(curve25519_dalek_backend = "simd")]
    {
        cpufeatures::new!(cpuid_avx2, "avx2");
        ...
```

The IFMA module itself is `#[cfg(nightly)] pub mod ifma;` in
`src/backend/vector/mod.rs`. So:

- On x86_64 (Linux and macOS), `build.rs` picks the `simd` backend, but
  without `cfg(nightly)` the runtime choice is only AVX2 or serial. The
  advisory lists `simd` (AVX2) and `serial` as unaffected.
- On aarch64 (Linux and macOS), `build.rs` picks `serial`; the advisory's
  `[affected] arch` is `x86_64` only.
- Release binaries build with Rust 1.98.0 stable (`build.yml`); CI and
  local builds use stable. Nothing sets `curve25519_dalek_backend`,
  `target-cpu` or AVX-512 target features (`.cargo/config.toml`, the
  `Makefile`, the workflows). The one nightly build is fuzzing
  (`fuzz.yml`, `nightly-2026-10-28`): `fuzz/Cargo.lock` locks
  curve25519-dalek 4.1.3 through Reliaburger and age, so on an x86_64 runner
  with AVX-512 IFMA the fuzz binaries could select the backend. They never
  ship, and they don't feed attacker-chosen points to Edwards or Ristretto
  arithmetic.

Even if the backend were compiled, the advisory says "x-only multiplication
used in `x25519-dalek` is unaffected", and age's X25519 recipients are the
only users. Release signatures and node identities don't use
curve25519-dalek at all.

### No upgrade removes it yet

[curve25519-dalek 5.1.0](https://crates.io/crates/curve25519-dalek/5.1.0),
published the same day, is the fix. It needs
[x25519-dalek 3.0.0](https://crates.io/crates/x25519-dalek/3.0.0), but both
[age 0.11.5](https://crates.io/crates/age/0.11.5) and
[age 0.12.1](https://crates.io/crates/age/0.12.1), the newest, require
`x25519-dalek ^2` (and so `curve25519-dalek ^4`).
`cargo update -p curve25519-dalek --precise 5.1.0` fails for that reason.
Moving would mean forking age, which isn't a change for a frozen candidate.

### The new test

`only_x25519_locks_curve25519_dalek_4_and_audit_excuses_it_only_while_locked`
in `tests/suite/dependency_audit.rs` fails if a crate other than
x25519-dalek depends on curve25519-dalek, so new code can't use the
Edwards or Ristretto arithmetic under cover of the exception. It fails if
`.cargo/config.toml` sets `curve25519_dalek_backend`, `target-cpu` or
`avx512`, or if a `rust-toolchain` file picks nightly. And it fails if
`.cargo/audit.toml` still ignores the advisory once no curve25519-dalek
before 5.1.0 is locked.

## What happens next

#2568 removes the exception by upgrading, when age takes x25519-dalek 3.
Each review checks for that release.

`make audit` passes with the six exceptions against RustSec database commit
`05e4504a7e156a2c313ce29dd5b4c15cd76ce1dc`. On the `release-1-3-4` train
that's 747 locked packages, with lockfile SHA-256
`fa0cc7e795f9a3f50d1125669beba8d1cd954c59599823017f917e55489b17d5`. This
review doesn't change the lockfile.

## Reproduce the review

```sh
make audit
mv .cargo/audit.toml /tmp/audit.toml && cargo audit; mv /tmp/audit.toml .cargo/audit.toml
cargo tree -i curve25519-dalek -e features
cargo update -p curve25519-dalek --precise 5.1.0 --dry-run
cargo nextest run --test suite dependency_audit
```
