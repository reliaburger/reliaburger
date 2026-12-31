# Reliaburger — Project Guide

@AGENTS.md

## What This Is

Reliaburger is a batteries-included container orchestrator written in Rust. It is a single binary that replaces Kubernetes + its ecosystem of add-ons with something dramatically simpler.

This project produces two things simultaneously:

1. **A working implementation** — complete, testable, simple, bug-free.
2. **A book** — "Building Reliaburger" — that walks through how we built all of it, teaching Rust and distributed systems design at the same time.

IMPORTANT: Remember that we're also writing the book in docs/book/*.md, where we explain everything we're doing, why we're doing it like that, and what else we decided not to do. Incorporate that when planning any change. The target audience knows C, Python or Go, but not Rust: focus on how Rust differs, and explain any Rust syntax the first time it appears.

For book, manual or website prose, follow [docs/book/STYLE.md](docs/book/STYLE.md).

## Project Structure

- `docs/` — [roadmap.md](docs/roadmap.md) (releases, status, known gaps), [flakes.md](docs/flakes.md), [testing.md](docs/testing.md), [releasing.md](docs/releasing.md), [quickstart.md](docs/quickstart.md), [whitepaper.md](docs/whitepaper.md), [linux-servers.md](docs/linux-servers.md)
- `docs/design/` — one design doc per subsystem, plus [test-harness.md](docs/design/test-harness.md)
- `docs/book/` — the "Building Reliaburger" chapters
- `docs/manual/` — the user manual (compiled into `relish`)
- `docs/plans/` — dated plans for current work, indexed in [docs/plans/README.md](docs/plans/README.md); finished ones move to `docs/plans/archive/`, which holds the plans that led to 0.1.0 and the frozen pre-0.1.0 roadmap and checklist
- `docs/qualification/` — dated release-gate and audit records
- `docs/website/` — the project homepage and `install.sh`
- `docs/talks/` — conference talk material
- `docs/_quarto/` — PDF build configuration (Quarto profiles)
- `src/` — Rust source
- `ebpf/` — eBPF C programs (Onion service discovery, Smoker faults)
- `brioche/` — built web dashboard assets
- `benches/` — Criterion gossip benchmarks
- `tests/suite/` — the single portable integration binary; `tests/*.rs` — gated, heavy or process-isolated suites
- `examples/` — `phase-1/` and `phase-8/` workload configs, `kubernetes/` YAML
- `scripts/release/` — packaging, staging and `qualify-*.sh` release qualification
- `image/` — the appliance OS (mkosi), its netboot installer, its script tests (`image/tests/`) and `image/lab/` (the QEMU lab, the Mac as the Wyse lab's router and `fleet-measure.sh`)
- `.github/workflows/` — `ci.yml`, `security.yml`, `build.yml`, `stage.yml`, `promote.yml`, `soak.yml`, `v02-loops.yml`, `static.yml`, `appliance.yml`

## How We Work

### 1. Follow the Plan

Every roadmap phase is done; 0.1.0 was released on 29 September 2026, 0.1.1 on 30 September, 0.1.2 on 1 October, 0.1.3 and 0.1.4 on 3 October, 0.1.5 on 6 October, 0.1.6 on 7 October, 0.2.0 ("A million jobs") on 16 October, 0.2.1 (cluster safety) on 21 October, 0.2.2 (UX polish) on 25 October, 0.2.3 (two billion a day) on 28 October, 0.2.4 (extension points) on 30 October, 0.2.5 (bugs an outside evaluation found) on 3 November, 0.2.6 (setup over SSH) on 6 November, 0.2.7 ("Built for humans and their agents") on 7 November, 0.2.8 ("Agents you can trust, built faster") on 12 November and 0.3.0 ("Bare metal in an hour") on 20 November, 0.3.1 (gate follow-ups) on 21 November, 0.3.2 (Wyse lab fixes) on 23 November, 0.3.3 (loose ends before outside testers) on 27 November, 0.3.4 ("the November audit") on 30 November, 0.3.5 ("Proof") on 4 December, 0.3.6 (reliability and the everyday tools) on 12 December, 0.4.0 ("The front door") on 18 December, 0.4.1 ("Planned maintenance") on 25 December and 0.4.2 ("When a node dies") on 31 December 2026. Status lives in [docs/roadmap.md](docs/roadmap.md) plus the GitHub milestones and issues it links: read its release list and "Known gaps" before starting. Releases after 0.1.0 follow its [release order](docs/roadmap.md#releases-after-010): one headline feature per minor release. 0.4.3 ("Verdicts in a second", [milestone](https://github.com/reliaburger/reliaburger/milestone/41)) is next, in the [order after 0.4.2](docs/plans/2026-12-29-plan-after-0.4.2.md), with the rest of the docs-only "Positioning" milestone ([milestone](https://github.com/reliaburger/reliaburger/milestone/38)) beside it. Releases go out as soon as they're ready and verified, with no target dates (maintainer decision, 6 November 2026), except 1.0.0: the candidate is due on 12 February 2027 and 1.0.0 at the end of February ([criteria](docs/1.0.md), [launch plan](docs/plans/2026-12-31-plan-1.0-launch.md); maintainer decision, 31 December 2026). 0.4.4 to 0.4.7 go in before it only if they're ready by 5 February. New work goes through a dated plan in `docs/plans/`; the plans that led to 0.1.0 are history in `docs/plans/archive/`. Releases follow [docs/releasing.md](docs/releasing.md).

### 2. Tests First

Every change starts by writing failing tests. Then we implement until the tests pass. This is non-negotiable.

- **Unit tests**: written first for each module, testing isolated logic with mocked dependencies.
- **Integration tests**: written first for each subsystem, testing real behaviour against a running node or cluster.

### 3. Learn Rust Along the Way

This project is a vehicle for learning Rust:

- Explain Rust concepts when they first appear (ownership, borrowing, lifetimes, traits, async, unsafe, FFI).
- Prefer idiomatic Rust over clever tricks. Simple and clear beats short and obscure.
- Use the standard library and well-established crates (tokio, serde, clap, axum, ratatui). Don't reinvent what exists.
- When a design decision is driven by Rust's type system or ownership model, explain why.

### 4. Write the Book as We Go

Each roadmap phase produced one chapter. A chapter combines:

- **Design narrative**: why this component exists, what problem it solves, how it fits into the whole. Draw from the whitepaper and design docs.
- **Rust walkthrough**: the actual implementation, explained step by step. Code listings with commentary.
- **Test explanations**: why each test exists, what it validates, how to read test output.
- **Lessons learned**: what was tricky, what we'd do differently, what Rust concept clicked.

Fixes and hardening update the existing chapter for that subsystem; they don't get a new chapter. Chapter mapping (`docs/book/`):

| Phase | File | Title |
|-------|------|-------|
| — | `00-preface.md` | "Preface" |
| 1 | `01-hello-container.md` | "Hello, Container" |
| 2 | `02-finding-friends.md` | "Finding Friends" |
| 2 | `02a-code-walkthrough.md` | "Code Walkthrough: Phase 2" |
| 3 | `03-talking-to-each-other.md` | "Talking to Each Other" |
| 4 | `04-trust-no-one.md` | "Trust No One (Until They Prove It)" |
| 5 | `05-where-the-images-live.md` | "Where the Images Live" |
| 6 | `06-watching-everything.md` | "Watching Everything" |
| 7 | `07-ship-it.md` | "Ship It" |
| 8 | `08-breaking-things-on-purpose.md` | "Breaking Things on Purpose" |
| 9 | `09-the-full-package.md` | "The Full Package" |
| 10 | `10-locking-it-down.md` | "Locking It Down" |
| 11 | `11-eyes-everywhere.md` | "Eyes Everywhere" |
| 12 | `12-squeezing-every-drop.md` | "Squeezing Every Drop" |
| 13 | `13-a-room-with-a-view.md` | "A Room with a View" |
| 14 | `14-changing-the-tyres.md` | "Changing the Tyres at Full Speed" |
| 15 | `15-ready-for-production.md` | "Ready for Production" |
| 0.3.0 | `15a-becoming-the-os.md` | "Becoming the Operating System" |
| 0.2.0 | `17-a-million-jobs.md` | "A Million Jobs" |
| 0.2.4 | `18-bending-without-forking.md` | "Bending Without Forking" |
| 0.2.7 | `19-built-for-agents.md` | "Built for Humans and Their Agents" |
| 0.4.1 | `20-moving-day.md` | "Moving Day" |
| 0.4.2 | `21-when-a-node-dies.md` | "When a Node Dies" |
| 0.4.2 | `21-when-a-node-dies.md` | "When a Node Dies" |
| — | `16-appendix-rust.md` | "Appendix: Rust for C, Python, and Go Programmers" |

### 5. Keep the Line Busy

The work runs as a factory line (maintainer, 6 November 2026). The Mac Studio is there only for this project: keep it at full load with builds, tests, soaks and parallel agents. The laptop session stays busy too, with what its smaller hardware can do. Whenever a piece of work finishes, start the next one that's ready; never sit idle. Independent issues run as parallel agents, each in its own worktree with its own `CARGO_TARGET_DIR`. The one exception is a release gate's soaks, which need a quiet Studio ([docs/releasing.md](docs/releasing.md)); fill that time with reviews, docs, planning and the laptop's work.

The Studio's load average from 6 November to 30 December 2026 had a median of 5 on its 18 cores. It was in the 18–36 target 3% of the time: the train waited on GitHub CI while the Studio sat idle. These are the defaults (maintainer, 30 December 2026):

- **Don't wait on CI to learn what local runs can tell you.** When a PR is pushed, run its gated suites on the Studio at once, in parallel with CI: `make test-cluster`, and `make test-linux` (plus `test-rootless-runc` for runtime code) in Lima VMs. A failure found locally is fixed before CI reports it, and CI confirms rather than discovers.
- **Work ahead of the train.** While one release's PRs wait on CI or the merge queue, run agents on the next release's ready issues, on branches that wait for its train. Keep agents running while the load is under about 18, within the limits under [Running Agents in Parallel](#running-agents-in-parallel).
- **Fill idle hours with long runs,** outside a gate's quiet window: fuzzing, mutation testing, the agent benchmark, longer soaks of the train tip and the power-cut endurance runs. Each one stops when a gate starts.
- **Read utilisation from data.** `rb-wt/tools/util-sampler.sh` (a launchd job on the Studio) writes load, memory and process counts each minute to `rb-wt/util/YYYY-MM.csv`. A utilisation check reads the last hours from there, not one `uptime`.

## Quality Standards

- **Working**: Every feature must actually work, not just compile. If it's in the code, it's tested.
- **Testable**: Every behavior has a test. If you can't test it, redesign it until you can.
- **Simple**: The simplest implementation that passes the tests. No premature abstraction, no "just in case" code.
- **Bug-free**: Fix bugs before adding features. A smaller correct system beats a larger broken one.

## Conventions

- **Rust edition**: 2024
- **Async runtime**: tokio
- **Error handling**: thiserror for library errors, anyhow for binary/CLI
- **Serialization**: serde + toml for config, serde + serde_json for APIs
- **CLI parsing**: clap (derive API)
- **Web framework**: axum
- **TUI framework**: ratatui + crossterm
- **Testing**: [cargo-nextest](https://nexte.st) (`make test`) plus `make test-doc` for doctests; proptest for property-based, insta for snapshots
- **MSRV**: `rust-version` in `Cargo.toml`; release builds pin the compiler (see "Compiler baseline" in [docs/releasing.md](docs/releasing.md))
- **Toolchain**: CI pins the compiler in the workflows (`toolchain: 1.98.0` in 22 jobs, 1.97.0 for the minimum-Rust job; see "Compiler baseline" in [docs/releasing.md](docs/releasing.md)). Lint with that version (`cargo +1.98.0 clippy --all-targets -- -D warnings`), or lints diverge
- **Formatting**: rustfmt defaults, enforced in CI
- **Linting**: clippy with default lints, warnings are errors
- **Logging**: diagnostics go to stderr, with no `tracing` or `log` crate. Bun's code prints with `crate::diag!` (and `crate::diag_stdout!` for stdout), which a writer thread writes once `bun` calls `diag::start()`, so a slow stderr can't stall a runtime worker (#2592); `relish`'s own code uses `eprintln!` and `println!`. The blocking-call rule flags `eprintln!`, `eprint!`, `println!` and `print!` in Bun's async code.

## Testing

See [docs/testing.md](docs/testing.md) and [docs/design/test-harness.md](docs/design/test-harness.md).

- Tests run under nextest. The portable suite is the unit tests plus the single `tests/suite/` binary: add a portable integration test there as a module. A new `tests/*.rs` binary is only for gated, heavy or process-isolated tests.
- `make ci` runs `fmt-check`, `lint`, `test`, `test-doc`, `test-ci-scripts` and `check-ignored`, portable only. Also run the gated target matching what you touched: `make test-cluster`, `test-linux`, `test-rootless-runc`, `test-upgrade` (or `test-upgrade-node` / `test-upgrade-cluster`), `test-slow`, `test-standard-clients`, `test-apple`, `bench` / `bench-large`.
- Every `#[ignore]` reason names its owner: `run with make <gate>`, a `scripts/` path, `subprocess fixture` or `#<issue>` ([who runs an ignored test](docs/testing.md#who-runs-an-ignored-test)).
- Retries are 0 (`.config/nextest.toml`). A failure that passes on re-run goes in the [known flakes register](docs/flakes.md) the same day, with an issue if it isn't fixed that day.
- The `full-ci` PR label runs the heavy suites on a stacked PR.
- The coverage floor `COVERAGE_MIN_LINES` in the `Makefile` is never lowered.

## Releases & Compatibility

- Releases follow [docs/releasing.md](docs/releasing.md): `build.yml` → `stage.yml` → qualification with `scripts/release/qualify-*.sh` (including the V02 soak, `qualify-sustained.sh --tier fast|final`), recorded in `docs/qualification/` → `promote.yml`.
- Only the maintainer tags and promotes. Agents never do.
- No backwards compatibility before 1.0.0 (maintainer decision, 28 September 2026). Every release below 1.0.0 is a development release: no migrations, no mixed-version or rolling compatibility across a format change, no feature gates, no additive-field rules.
- Any incompatible wire or durable-state change bumps `protocol` or `state` in `CURRENT` in `src/compatibility.rs`. Nodes then refuse old peers and old state; start a fresh cluster ([cluster compatibility](docs/releasing.md#compatibility-before-100)).

## Commit Hygiene

- Run `make ci` plus the matching gated target before committing.
- `cargo fmt` and `cargo clippy` with `-D warnings` must be clean.
- Never amend a commit (`git commit --amend`); always make a new one.
- Update the book chapter in the same change, not at the end.
- Update `README.md` and `docs/README.md` when features, commands or status change. Never quote test counts.

## Running Agents in Parallel

Lessons from running many agents on one machine (6–7 November 2026, #1724):

- Keep the load average under about twice the core count. Above that, builds and timing-sensitive tests slow down for every agent at once.
- Give each agent its own `CARGO_TARGET_DIR` (for example `../rb-wt/target-<issue>`), and delete it once its PR merges. Each one grows to about 30 GB. Never share one across worktrees: cargo decides what to rebuild from file mtimes, so a checkout whose files are older than the last build isn't recompiled, and its green run tests another branch's binaries (#1745). If you must share one to save disk, run `git ls-files -z | xargs -0 touch` before each build.
- Give each agent its own log directory, so parallel runs don't overwrite each other's logs.
- Check free disk (`df -h`) before a heavy build. A full disk fails builds with odd errors that look like code bugs.
- When many PRs touch the same shared files (`ci.yml`, the `Makefile`, the evidence manifest), merge them in one integration pass, not one at a time.
- When the macOS queue is starved, fold the PRs into one integration PR, so the macOS job runs once.
- Build with `CARGO_INCREMENTAL=0` and one target directory per agent at a time: a macOS and a Linux target directory for one agent reached 135 GB (25 November 2026). Stop building when free disk falls under 80 GiB.
- Mark a worktree in use with an `.IN-USE` note saying who runs what in it, and check that note and `lsof` before removing a worktree: a clean-up once killed a running power-cut run (20 November 2026).
- Give each agent its own scratch directory for drafts. A shared one put the wrong PR body, and the wrong `Fixes` lines, on a PR (#2207).
- Load generators: at most six CPU spinners, started for one measurement, stopped right after and killed by a `trap` when the script exits. Spinners that outlive their agent fake load for days; look for orphaned ones (parent PID 1) when an agent finishes, and kill them by PID.
- The shared `reliaburger-test` Lima VM: one user at a time (take the lock file), at most 4 build jobs inside it, and never change its sysctls, huge pages, AppArmor or packages.
- After editing `docs/features.toml` or a website page, run `make agent-docs` to regenerate the Markdown copies. It's a cargo test, so not during a gate's soaks. A features row may not link an issue its own PR closes.

## Example Naming Convention

Example configs in `examples/phase-N/` use a runtime prefix so it's immediately clear what runtime they target:

- **`proc-*`** — ProcessGrill (`--runtime process`; runs local processes, no container runtime needed). Host `exec` or `script` workloads with no `image`: ProcessGrill refuses an image app (#914). Use `exec = "target/debug/testapp"` (arguments in `command`) or an absolute host binary, and start Bun with `--config examples/node/process-runtime.toml` (or a node config whose `[process_workloads] allowed_binaries` names the binary, with `mount_isolation = false`).
- **`container-*`** — Real OCI images pulled from Docker Hub. Runs on runc (`--runtime runc`, Linux), or on macOS in the managed Linux VM that `relish setup --quickstart` provisions. Bun refuses `--runtime apple`: direct Apple Container is disabled.
- **`apple-*`** — Apple Container-specific features (macOS only). There are none today: the Apple adapter is deferred development code, which only `make test-apple` exercises.
- **`runc-*`** — Tests runc-specific features (Linux only).

When adding a new example, pick the prefix that matches its runtime requirement.

## Rust Best Practices

### Naming

- **Types**: `PascalCase`. Spell out the full word. `HealthChecker`, not `HC`. `ResourceSummary`, not `ResSumm`.
- **Functions**: `snake_case`, verb-first. `check_namespace_quota`, `select_best_peer`, `fetch_layer`.
- **Constants**: `SCREAMING_SNAKE_CASE`. `MAX_PIGGYBACK_UPDATES`, `DEFAULT_TIMEOUT`.
- **Modules**: one word where possible (`gossip`, `scheduler`). Two words with underscore if needed (`service_map`).
- **Abbreviations**: avoid in public APIs. `instance_id`, not `inst_id`. `address`, not `addr` (exception: `SocketAddr` is std). Local variables in small scopes can abbreviate (`tx`, `rx`, `cfg`).
- **Spelling**: British English in doc comments and prose. American English in serde derives (`Serialize`, `Deserialize`) because that's what the crate exports.

### Types and Data Modelling

**Newtypes for identity.** Wrap bare `String` or `u64` identifiers so the compiler prevents mix-ups:

```rust
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct NodeId(pub String);
```

**Standard derive set.** Start with `Debug, Clone`. Add others only when needed:

- `Hash, Eq, PartialEq` — for map keys and set members.
- `Serialize, Deserialize` — for anything that crosses a wire or gets stored.
- `Copy` — for small value types: fieldless enums, numeric wrappers.
- `Default` — only when the struct has genuinely sensible defaults.

Don't derive speculatively. If nothing hashes it, don't derive `Hash`.

**State machines as enums.** Model lifecycle states as exhaustive enums. Use `match` to force every state to be handled. No sentinel values, no stringly-typed states.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerState {
    Pending,
    Preparing,
    Running,
    Unhealthy,
    Stopped,
    Failed,
}
```

**`Option<T>`, not sentinels.** Every optional field is `Option<T>`. No `-1` meaning "not set", no empty strings meaning "absent".

**Collections:**

- `HashMap` — unordered lookups (the common case).
- `BTreeMap` — ordered data, deterministic serialisation (labels, tags).
- `Vec` — ordered sequences.

**`PathBuf` for filesystem paths.** Never `String`. `&Path` is the borrow.

**`#[repr(C)]` for FFI.** Structs shared with the kernel (eBPF maps, C libraries) must use `#[repr(C)]` with explicit `_pad` fields for alignment.

### Error Handling

**`thiserror` for library errors.** Each subsystem defines its own error enum. Variants carry enough context to diagnose the problem:

```rust
#[derive(Debug, thiserror::Error)]
pub enum QuotaError {
    #[error("namespace {namespace:?} exceeds max apps: {current}/{limit}")]
    MaxAppsExceeded { namespace: String, current: u32, limit: u32 },
}
```

**`anyhow` for binaries.** `main()` and CLI handlers use `anyhow::Result`. Add context with `.context()`:

```rust
let config = NodeConfig::from_file(&path)
    .with_context(|| format!("failed to load config from {}", path.display()))?;
```

**Use `?` everywhere.** Don't manually match on `Result` unless you need a specific variant.

**No `.unwrap()` in library code.** In tests, `.unwrap()` is fine. In production code, use `?`. The only exception is provably infallible cases (e.g., a compile-time regex), with a comment explaining why.

**Error messages are lowercase, no trailing full stop.** The caller adds context about *where*; the error describes *what*.

### Async Patterns

**Single tokio runtime.** One `#[tokio::main]`. Never create additional runtimes.

**Subsystems as spawned tasks.** Each subsystem is a `tokio::spawn`ed long-lived task. They communicate via channels, not shared mutexes.

**Channel selection:**

- `tokio::sync::mpsc` — multiple producers, single consumer. The default for command queues.
- `tokio::sync::watch` — single producer, multiple consumers, latest-value only. For config or routing table updates.
- `tokio::sync::oneshot` — single request-response.
- `tokio::sync::broadcast` — rarely needed. Prefer `watch` unless every subscriber must see every event.

**Never hold two `watch` borrows at once.** A `watch::Ref` holds its channel's read lock, and a reader waits behind a queued writer, so two tasks taking two borrows in opposite orders deadlock their worker threads (#1273, #1433). Copy what you need out of one borrow, in one statement, before taking the next. `cluster::directory::resolve_leader` and `leader_api_address` do this for the Raft metrics and the gossip directory; use them.

**Never block the runtime.** No `std::thread::sleep`, no blocking I/O, no heavy CPU work on async tasks. Use `tokio::task::spawn_blocking` when you must:

```rust
let hash = tokio::task::spawn_blocking(move || {
    compute_sha256(&data)
}).await?;
```

**Explicit timeouts.** Wrap fallible async operations in `tokio::time::timeout`. Don't rely on TCP timeouts.

**Graceful shutdown.** Use `tokio_util::sync::CancellationToken` (or a shutdown channel). Every long-lived task must check for cancellation and clean up.

### Ownership and Borrowing

**Borrow by default.** Function parameters take `&str` not `String`, `&Path` not `PathBuf`, `&[T]` not `Vec<T>` — unless the function needs to own the data.

**Clone across channel boundaries.** Channels take ownership. Clone before sending. This is expected, not a code smell.

**`Arc` for shared read access.** When multiple tasks need the same data, wrap it in `Arc<T>`.

**Tokio sync for shared mutable state.** Use `Arc<tokio::sync::RwLock<T>>` for read-heavy shared data. Use `Arc<tokio::sync::Mutex<T>>` for infrequent mutations. Prefer the tokio sync stack.

**`std::sync::Mutex` only in synchronous callbacks.** Never hold one across `.await`. It's allowed only in a synchronous callback with a short critical section and a comment saying why (as `src/wrapper/tls.rs` does).

### Testing

**Structure.** Unit tests go in `#[cfg(test)] mod tests` at the bottom of each source file. Integration tests go in `tests/` at the crate root.

**Name tests as behaviour sentences:**

```rust
#[test]
fn unhealthy_after_three_consecutive_failures() { ... }

#[test]
fn quota_rejects_when_cpu_limit_exceeded() { ... }
```

**What to test:**

- State machine transitions: every valid transition, every invalid one.
- Parsing: valid input, each category of invalid input, edge cases (empty, maximal).
- Business logic: happy path, each failure mode, boundary conditions.
- Don't test private helpers directly. Test them through the public API.

**Snapshot tests** (`insta`) for structured output — CLI rendering, serialised config, TUI frames.

**Property-based tests** (`proptest`) for algorithms with large input spaces — schedulers, allocators, port assignment.

**Async tests** use `#[tokio::test]`, not `#[test]` with a manual runtime. Don't combine `tokio::spawn` with `start_paused`; drive the future manually instead.

### Comments and Documentation

**`///` on every public item.** Explain *what* it represents, not *how* it works. For functions, say what the caller should expect.

**`//` for *why*, not *what*.** If the code needs a comment explaining what it does, rewrite the code to be clearer.

```rust
// Skip .0 network and .255 broadcast addresses in the VIP range
let vip = (hash % 254) + 1;
```

**No obvious comments.** `// increment the counter` above `counter += 1` is noise.

**`// SAFETY:`** on every `unsafe` block, explaining why the invariants hold.

**`// TODO(#<issue>):`** for deferred work, naming the GitHub issue that will address it.

### What NOT to Do

- **No `unsafe` without a `// SAFETY:` comment.** If you can't explain why it's safe, don't use `unsafe`.
- **No premature abstraction.** Don't write a trait until you have two implementations. Write the concrete version first.
- **No `Box<dyn Error>`.** Use `thiserror` enums or `anyhow::Error`.
- **No stringly-typed APIs.** Don't pass state names, action types, or config keys as `&str`. Use enums or newtypes.
- **No deep nesting.** More than three levels of indentation? Use early returns, `?`, guard clauses, or extract a function.
- **No god structs.** If a struct has more than ~10 fields, check whether it mixes separate concerns.
- **No panicking in production code.** No `unwrap()`, `expect()`, `panic!()`, or `todo!()` outside of tests.

### Tracking Progress

- Status lives in [docs/roadmap.md](docs/roadmap.md) and in GitHub milestones and issues. Work items are issues; close one only when its fix compiles, passes tests and is merged.
- The roadmap stays high-level: a line or two per release with its milestone and key issues, never item-by-item detail. Don't grow a new checklist file.
- Use `// TODO(#<issue>):` for deferred work.
