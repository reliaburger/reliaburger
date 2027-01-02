# Hello, Container

You're about to build a container orchestrator from scratch. By the end of this chapter, you'll have a Rust project that compiles, a CLI that responds to commands, and the skeleton of a node agent that will eventually run your containers. No containers yet. We'll get there. First, we need a foundation that isn't going to fall over the moment we start stacking things on top of it.

## Setting up Rust

Reliaburger is written in Rust, so you'll need a working Rust toolchain. If you've already got one, skip ahead. If not, this won't take long.

### Installing rustup

The standard way to install Rust is through [rustup](https://rustup.rs/), which manages your Rust toolchain versions and keeps everything up to date. Run this:

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Follow the prompts. The defaults are fine. When it's done, restart your shell or run:

```sh
source "$HOME/.cargo/env"
```

Verify it worked:

```sh
$ rustc --version
rustc 1.85.0 (4d215e2de 2025-02-17)

$ cargo --version
cargo 1.85.0 (d73d2caf9 2024-12-20)
```

That's the release that introduced the 2024 edition. The edition isn't the whole
story, though: our dependencies need a newer compiler, so `Cargo.toml` declares
`rust-version = "1.97"`. Release builds pin 1.98.0; install it and run
`cargo +1.98.0 build --locked --bins` if you want exactly the release compiler.

### Platform prerequisites

**Linux** needs a C linker and basic build tools. On Debian/Ubuntu:

```sh
sudo apt install build-essential
```

On Fedora:

```sh
sudo dnf groupinstall "Development Tools"
```

The rootless spec path (running without sudo) needs kernel 5.11 or later. That's where unprivileged user namespaces became stable enough for general use. Ubuntu 22.04+, Fedora 31+, and Debian 11+ all ship kernels that qualify. Check yours with `uname -r`. A kernel can support user namespaces and still deny them by policy: on Ubuntu, `kernel.apparmor_restrict_unprivileged_userns=1` needs an AppArmor profile for Bun (or an administrator must disable the restriction). Reliaburger's declarative app specs currently request writable image roots, so those workloads still need root mode until Chapter 5's private-rootfs ownership has an unprivileged snapshotter.

You also need `runc` installed. Your package manager probably has it (`sudo apt install runc` on Debian/Ubuntu), or grab a binary from the [GitHub releases](https://github.com/opencontainers/runc/releases). Rootful resource controls require cgroups v2. Rootless workloads which ask for limits fail admission until Reliaburger owns a delegated user cgroup; it doesn't pretend that removing the limits counts as enforcement. You can verify the host filesystem with:

```sh
# Should print "cgroup2fs" — if it says "tmpfs", you're on cgroups v1
stat -f -c %T /sys/fs/cgroup
```

**macOS** needs the Xcode command line tools:

```sh
xcode-select --install
```

That gives you a C compiler and linker. You don't need the full Xcode IDE.

### Editor setup

Any editor works. If you want autocompletion, inline errors, and go-to-definition, install [rust-analyzer](https://rust-analyzer.github.io/). It's available as a VS Code extension, a Neovim plugin via LSP, and for most other editors too. We won't go deeper into editor setup here. The rust-analyzer docs cover it well.

### What's the 2024 edition?

Rust uses *editions* to introduce breaking language changes without breaking existing code. Each crate declares which edition it uses, and the compiler handles the rest. The 2024 edition (stabilised in Rust 1.85) is the latest, and it's what we'll use throughout this book. If you've used an earlier edition, the differences are mostly small refinements: the `unsafe` rules are a bit tighter, `impl Trait` is more flexible in return position, and a few other niceties. Nothing that will trip you up.

## The project skeleton

Now let's create the Reliaburger project. We're going to make some structural decisions here that will carry through the entire book, so it's worth understanding why we're doing things this way.

### One crate, two binaries

Reliaburger ships as a single binary. That's one of the core design principles. No plugins to install, no ecosystem to assemble, no dependency hell. But the single binary actually has two entry points:

- **bun**: the node agent. This is the long-running daemon that manages containers, runs health checks, participates in cluster gossip, and reports state to the leader. Every node in the cluster runs bun.
- **relish**: the CLI. This is what operators use to deploy apps, check status, stream logs, and generally interact with the cluster.

Both binaries share the same core library, `reliaburger`, which contains all the actual logic. The binaries are just thin entry points that wire things together.

We considered splitting these into separate crates in a Cargo workspace: a `crates/bun/` binary, a `crates/relish/` binary, and a `crates/reliaburger/` library. That's a perfectly valid pattern for larger Rust projects where you want strict dependency boundaries between crates. But for Reliaburger, a single crate with multiple `[[bin]]` targets is simpler: one `Cargo.toml`, one set of dependencies, and no inter-crate version management to think about. We can always split later if we need to. We won't need to.

### Cargo.toml

Here's the manifest:

```toml
[package]
name = "reliaburger"
version = "0.1.0"
edition = "2024"
license = "Apache-2.0"
description = "A batteries-included container orchestrator"

[lib]
name = "reliaburger"
path = "src/lib.rs"

[[bin]]
name = "bun"
path = "src/bin/bun.rs"

[[bin]]
name = "relish"
path = "src/bin/relish.rs"

[dependencies]
anyhow = "1"
clap = { version = "4", features = ["derive"] }
serde = { version = "1", features = ["derive"] }
thiserror = "2"
tokio = { version = "1", features = ["full"] }
toml = "1"

[dev-dependencies]
insta = { version = "1", features = ["json"] }
proptest = "1"
```

Let's walk through the choices.

**Edition 2024**: we already covered this. Use the latest.

**`[lib]` and `[[bin]]`**: the `[lib]` section declares the library crate, which is where all the real code lives. The `[[bin]]` sections (note the double brackets, that's TOML array syntax) declare the two binaries. Each points to its own entry-point file under `src/bin/`.

**Dependencies: why these six?**

- **[tokio](https://tokio.rs/)**: the async runtime. Reliaburger is fundamentally an async system: it manages network connections, health check timers, container events, and cluster gossip, all concurrently. Tokio is the standard choice here. The `"full"` feature enables everything: we'll need most of it eventually, and cherry-picking features buys us nothing at this stage.
- **[serde](https://serde.rs/)**: serialisation and deserialisation. Every config file, every API payload, every state snapshot flows through serde. The `"derive"` feature lets us annotate structs with `#[derive(Serialize, Deserialize)]` instead of writing conversion code by hand.
- **[toml](https://docs.rs/toml)**: Reliaburger uses TOML for all configuration. It's more readable than YAML for the kind of structured config we need, and it doesn't have YAML's footguns (the Norway problem, the boolean problem, the indentation-is-semantic problem).
- **[clap](https://docs.rs/clap)**: argument parsing for the CLI. The `"derive"` feature lets us define CLI structure as Rust types, which the compiler then validates. We'll see this in action in a moment.
- **[thiserror](https://docs.rs/thiserror)**: for defining error types in library code. It generates `Display` and `Error` implementations from an enum, with format strings that include context. No boilerplate.
- **[anyhow](https://docs.rs/anyhow)**: for error handling in binaries. Where `thiserror` is about *defining* precise error types, `anyhow` is about *propagating* errors with context. The split is deliberate: library code uses `thiserror` (callers need to match on specific errors), binary code uses `anyhow` (errors just need to be reported clearly).

**Dev-dependencies, for testing:**

- **[insta](https://insta.rs/)**: snapshot testing. We'll use it to verify CLI output, serialised configs, and TUI rendering. You write a test that produces output, `insta` captures it in a file, and future runs compare against the snapshot.
- **[proptest](https://docs.rs/proptest)**: property-based testing. Instead of writing specific test cases, you describe the *properties* your code should satisfy, and proptest generates thousands of random inputs to find violations. We'll use it for the scheduler, port allocator, and other algorithmic code.

### The binaries

The bun entry point is minimal right now:

```rust
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    println!("bun: reliaburger node agent v{}", env!("CARGO_PKG_VERSION"));
    todo!("Phase 1")
}
```

`#[tokio::main]` sets up the async runtime. `env!("CARGO_PKG_VERSION")` pulls the version string from `Cargo.toml` at compile time. No version string duplication. And `todo!("Phase 1")` is our convention for code that exists structurally but isn't implemented yet. It compiles, but panics if you run it. That's intentional: it marks exactly where work needs to happen.

The relish CLI is a bit more interesting. Even as a skeleton, it shows the structure:

```rust
use std::path::PathBuf;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "relish", version, about = "Reliaburger CLI")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Apply configuration from a file or directory.
    Apply { path: PathBuf },
    /// Show cluster and app status.
    Status,
    /// Stream logs from an app or job.
    Logs {
        name: String,
        #[arg(long)]
        tail: Option<usize>,
        #[arg(long, short = 'f')]
        follow: bool,
    },
    /// Execute a command inside a running container.
    Exec {
        app: String,
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Show detailed info about an app, node, or job.
    Inspect { name: String },
}
```

This is clap's derive API. The `Cli` struct *is* the argument parser. Each variant of the `Command` enum is a subcommand. The `///` doc comments become the help text automatically. If someone passes invalid arguments, clap generates the error message. If someone runs `relish --help`, clap generates the help output. We get all of that for free: no manual parsing, no string matching.

Look at `Logs` for a moment. The `name` field is a positional argument (no `#[arg]` annotation), so `relish logs web` captures "web" as the app name. The `--tail` flag takes an optional number (`Option<usize>` means it's not required), and `--follow` is a boolean flag with a `-f` short alias. So `relish logs web --tail 10` shows the last 10 lines, `relish logs web -f` streams new output as it's produced, and `relish logs web --follow --tail 5` shows the last 5 lines then keeps streaming. All of that falls out of the type definitions: clap figures out the argument parsing from the struct fields.

Can you see what we're doing here? We're letting the type system do the work. The compiler guarantees that every subcommand is handled in the `match` statement. Add a new variant to `Command` and forget to handle it? Compilation error. That's the kind of guarantee we'll lean on throughout this book.

### Where do the tests go?

Rust has two kinds of tests:

**Unit tests** live in the same file as the code they test, inside a `#[cfg(test)] mod tests` block at the bottom. The `#[cfg(test)]` attribute means this module is only compiled when running `cargo test`. It doesn't bloat the production binary. Unit tests can access private functions, which is useful for testing internal logic without exposing it publicly.

**Integration tests** live in the `tests/` directory at the crate root. Each `.rs` file there becomes a separate test binary that can only use the crate's public API, just like any external consumer would. This is where we'll put our end-to-end tests: deploying apps, checking health, verifying restart behaviour.

Right now our `tests/integration.rs` has a single placeholder test. It's there to confirm the test infrastructure works. We'll replace it with real tests before writing any real code. That's the tests-first approach, and we'll stick to it religiously.

Run `cargo test` and you should see:

```
running 1 test
test placeholder ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
```

One test. It passes. We're off to a good start.

## The Rust toolbox

Before we write any real code, let's get familiar with the tools we'll use every day. Cargo is the Rust build system and package manager, but it's also the entry point for formatting, linting, testing, and more. You'll run these commands hundreds of times over the course of this book, so it's worth knowing what each one does.

### cargo build

Compiles your code. By default it builds in debug mode, which compiles fast but produces a slower, larger binary. Debug builds include overflow checks, debug symbols, and no optimisations: exactly what you want during development.

```sh
$ cargo build
   Compiling reliaburger v0.1.0
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.28s
```

For a production binary, add `--release`:

```sh
$ cargo build --release
```

Release builds take longer but produce a significantly faster, smaller binary. We won't use release mode until much later.

### cargo check

Does everything `cargo build` does except for the final code generation step. It type-checks, resolves dependencies, and validates your code, but doesn't produce a binary. It's faster than a full build.

```sh
$ cargo check
```

When you're iterating on a type error and don't need to actually run anything, `cargo check` is your friend. Especially as the codebase grows.

### cargo test

Runs all tests: unit tests embedded in source files, integration tests in `tests/`, and doc-tests (code examples in documentation comments).

```sh
$ cargo test
```

You can filter by test name:

```sh
$ cargo test health_check     # runs any test with "health_check" in the name
```

Or run tests from a specific file:

```sh
$ cargo test --test integration  # runs only tests/integration.rs
```

We'll use `cargo test` constantly. The tests-first approach means it's usually the first thing we run, not the last.

### cargo fmt

Formats your code according to rustfmt's rules. There's no configuration to argue about: the defaults are the community standard, and we use them as-is.

```sh
$ cargo fmt
```

To check if everything is formatted without modifying files (useful in CI):

```sh
$ cargo fmt -- --check
```

If it finds unformatted code, it exits with a non-zero status and shows the diff. This is what our CI pipeline runs.

### cargo clippy

Clippy is Rust's official linter. It catches common mistakes, suggests more idiomatic patterns, and warns about code that compiles but is probably wrong. Think of it as a very pedantic code reviewer who happens to be right most of the time.

```sh
$ cargo clippy
```

In CI, we treat warnings as errors:

```sh
$ cargo clippy -- -D warnings
```

That `-D warnings` flag turns every warning into a hard error. If clippy isn't happy, the build fails. Sounds harsh? It catches real bugs. A clippy warning that you ignore today is a production incident next month.

### cargo run

Compiles and runs a binary in one step. Since we have two binaries, we need to say which one:

```sh
$ cargo run --bin bun         # run the node agent
$ cargo run --bin relish      # run the CLI
```

For relish, you can pass arguments after `--`:

```sh
$ cargo run --bin relish -- status
$ cargo run --bin relish -- --help
```

### The Makefile

Rather than remembering all these incantations, we wrap them in a Makefile:

```makefile
build:     ## Compile all crates (debug)
release:   ## Compile all crates (optimised release)
test:      ## Run all tests
check:     ## Type-check without producing binaries (fast)
fmt:       ## Format all Rust source with rustfmt
fmt-check: ## Check formatting without modifying files
lint:      ## Run clippy with warnings as errors
ci:        ## Run everything CI would run
clean:     ## Remove build artefacts and generated files
```

The `ci` target runs `fmt-check`, then `lint`, then `test`, in that order. If formatting is wrong, it fails before even trying to lint. If linting fails, it doesn't bother running tests. Fast feedback.

Run `make help` to see all available targets. Run `make ci` before pushing. If it passes, CI will pass too.

## Designing the configuration format

Before we write any implementation code, we need to decide how users will describe what they want to run. In Kubernetes, you'd write YAML. Lots of YAML. Seven different resource types just to get a web app with a health check, a service, TLS, autoscaling, a secret, and a config file. We're going to do all of that with one.

### Why TOML?

TOML, not YAML. Here's why.

YAML has footguns that have bitten every team that's used it at scale. The "Norway problem", where the country code `NO` gets silently parsed as boolean `false`. The version number `1.10` becoming the float `1.1`. Indentation-as-structure meaning a single misplaced space changes the meaning of your file. These aren't theoretical concerns; they're production incidents.

TOML is explicit about types. `true` is a boolean. `"NO"` is a string. `1.10` stays `1.10`. Structure comes from headers and key-value pairs, not whitespace. It supports comments (JSON doesn't). It supports multiline strings (JSON doesn't). And it's less verbose than JSON for the kind of nested configuration we need.

JSON was never a serious contender. No comments, no multiline strings, and trailing commas are a syntax error. It's fine for APIs, not for human-edited config files.

### Seven resource types

Kubernetes has Deployments, Services, Ingresses, ConfigMaps, Secrets, PersistentVolumeClaims, HorizontalPodAutoscalers, Jobs, CronJobs, and more. We have seven.

1. **App**: a long-running containerised process with replicas, health checks, ingress, autoscaling. Replaces Deployment + Service + Ingress + HPA.
2. **Job**: a run-to-completion task, optionally on a cron schedule. Replaces Job + CronJob.
3. **Secret**: not a separate resource type. Encrypted values in the `[env]` section, prefixed with `ENC[AGE:`. Lives inline, right next to the plain-text env vars.
4. **ConfigFile**: a file injected into the container at a specific path. Inline content, or a `source` naming a file on the node (a host path, not a path in git, so the node gates it like a host-path volume).
5. **Volume**: local persistent storage. One line: path and size.
6. **Permission**: who can do what. Actions, apps, optionally scoped to namespaces.
7. **Namespace**: resource quotas. CPU, memory, GPU limits, max app count.

That's it. Seven types cover what Kubernetes needs dozens for.

### The table-of-tables pattern

Here's what a Reliaburger config file looks like:

```toml
[app.web]
image = "myapp:v1.4.2"
replicas = 3
port = 8080
memory = "128Mi-512Mi"
cpu = "100m-500m"

[app.web.health]
path = "/healthz"

[app.web.ingress]
host = "myapp.com"

[app.redis]
image = "redis:7-alpine"
port = 6379
[[app.redis.volumes]]
path = "/data"
size = "10Gi"

[job.db-migrate]
image = "myapp:v1.4.2"
command = ["npm", "run", "migrate"]
run_before = ["app.api"]
```

`[app.web]` is TOML's table syntax. The dot creates a nested structure: a table called `app` containing a table called `web`. In Rust, that maps to `BTreeMap<String, AppSpec>`, a sorted map from app name to app definition. Multiple apps? Multiple tables. No arrays-of-objects, no anchor-reference tricks, no indentation puzzles.

We use `BTreeMap` rather than `HashMap` for a reason that matters in practice: deterministic ordering. When you serialise a config back to TOML, or display it in the CLI, or diff it in git, the keys always come out in the same order. With `HashMap`, they'd be random. Small detail, big quality-of-life improvement.

## Parsing configuration with serde

Now let's turn that TOML into Rust types. This is where serde earns its keep.

### The standard derive

Here's the top-level config type:

```rust
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(default)]
    pub app: BTreeMap<String, AppSpec>,
    #[serde(default)]
    pub job: BTreeMap<String, JobSpec>,
    #[serde(default)]
    pub namespace: BTreeMap<String, NamespaceSpec>,
    #[serde(default)]
    pub permission: BTreeMap<String, PermissionSpec>,
}
```

A few things to notice. If you're new to Rust, those `#[...]` annotations above the struct and its fields might look strange. They're called *attributes*, and they're Rust's equivalent of Java's `@Annotations` or Python's `@decorators`, though they work at compile time rather than at runtime. `#[derive(Serialize, Deserialize)]` tells the compiler to generate serialisation code. `#[serde(default)]` is an attribute specific to the serde crate, configuring how that generated code behaves. You'll see attributes everywhere in Rust: `#[test]` marks a test function, `#[cfg(test)]` makes code conditional, `#[tokio::main]` sets up the async runtime. The pattern is always the same: metadata that tells the compiler or a library how to handle the item that follows.

`#[serde(default)]` on the struct means every section is optional: a config file with only `[app.web]` parses fine, with empty maps for jobs, namespaces, and permissions. `#[serde(default)]` on each field does the same thing at the field level. The redundancy is intentional: struct-level default handles missing sections in TOML, field-level default handles the Rust `Default` trait.

`Option<T>` handles optional fields within each spec. If TOML doesn't have a key, serde fills in `None`. No sentinel values, no empty strings meaning "absent", no `-1` meaning "not set". The type system tells you whether a value is present.

### Custom deserialisers: the Replicas type

Most fields are straightforward derives. But some need custom logic. The `replicas` field is our first example.

In TOML, `replicas = 3` is an integer. `replicas = "*"` is a string. Same field, two types. TOML doesn't care: it's dynamically typed at the value level. But Rust does care. We need a type that can be either.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replicas {
    Fixed(u32),
    DaemonSet,
}

impl Default for Replicas {
    fn default() -> Self {
        Replicas::Fixed(1)
    }
}
```

The default is 1 replica, a reasonable starting point. Now the serde part. We implement `Deserialize` by hand, using a *visitor*. The visitor pattern lets serde call different methods depending on what it finds in the input:

```rust
impl<'de> Deserialize<'de> for Replicas {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ReplicasVisitor;

        impl<'de> de::Visitor<'de> for ReplicasVisitor {
            type Value = Replicas;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a positive integer or \"*\"")
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                if v == 0 {
                    return Err(E::custom("replicas must be a positive integer"));
                }
                u32::try_from(v)
                    .map(Replicas::Fixed)
                    .map_err(|_| E::custom("replicas value too large"))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if v == "*" {
                    Ok(Replicas::DaemonSet)
                } else {
                    Err(E::custom("expected a positive integer or \"*\""))
                }
            }
        }

        deserializer.deserialize_any(ReplicasVisitor)
    }
}
```

This is the densest piece of Rust we've seen so far, so let's slow down and unpack the syntax.

**`impl<'de> Deserialize<'de> for Replicas`**: this says "I'm implementing the `Deserialize` trait for the `Replicas` type." In Rust, a *trait* is like an interface in Java or Go: it defines a set of methods that a type must provide. `Deserialize` is serde's trait for types that can be constructed from serialised data. The `<'de>` part is a *lifetime parameter*. Lifetimes are Rust's way of tracking how long references are valid, so the compiler can guarantee you never use data after it's been freed. Here, `'de` represents the lifetime of the input data being deserialised. You don't need to fully understand lifetimes right now. Just read `<'de>` as "this code works with borrowed data that lives for some duration `'de`." We'll encounter lifetimes again in later chapters, and they'll make more sense once you've seen a few more examples.

**`fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error>`**: three things packed into one function signature. `<D: serde::Deserializer<'de>>` introduces a *generic type parameter* `D` with a *trait bound*: `D` can be any type that implements the `Deserializer` trait. If you're coming from C++, think of it as a template with a concept constraint. From Go, it's like a function that takes an interface parameter, except the Rust compiler generates specialised code for each concrete type rather than using dynamic dispatch. `Self` refers to the type we're implementing for (`Replicas`). And `D::Error` is an *associated type* on the `Deserializer` trait: each deserialiser defines its own error type, and we use whatever it provides. `Result<Self, D::Error>` means this function either succeeds with a `Replicas` value or fails with whatever error type the deserialiser uses.

**The visitor pattern.** We define a zero-sized `ReplicasVisitor` struct and implement `de::Visitor` for it. The visitor has methods for each data type serde might encounter: `visit_u64` for integers, `visit_str` for strings. We implement the ones we care about and let the default implementations of the others return errors using the `expecting` message. When we call `deserializer.deserialize_any(ReplicasVisitor)`, we're saying "parse whatever's in the input and call the appropriate visitor method." If the TOML contains an integer, serde calls `visit_u64`. If it contains a string, serde calls `visit_str`. If it contains something else (a boolean, an array), serde calls the default method, which returns an error saying "expected a positive integer or `*`."

This pattern (enum type, custom visitor, `deserialize_any`) is the standard way to handle TOML values that can be more than one type. You'll see it again. The syntax is admittedly heavy for what it does, but most of it is mechanical: define a visitor, implement the methods you need, call `deserialize_any`. Once you've written one, the rest are copy-paste-and-modify.

### Custom deserialisers: ResourceRange

Resources like CPU and memory use a range format: `"128Mi-512Mi"` means "request 128 mebibytes, limit 512 mebibytes". A single value like `"256Mi"` means request and limit are equal.

The `parse_byte_size` function handles the memory suffixes:

```rust
pub fn parse_byte_size(s: &str) -> Result<u64, ConfigError> {
    if let Some(num) = s.strip_suffix("Gi") {
        return parse_num(num, 1024 * 1024 * 1024, s);
    }
    if let Some(num) = s.strip_suffix("Mi") {
        return parse_num(num, 1024 * 1024, s);
    }
    if let Some(num) = s.strip_suffix("Ki") {
        return parse_num(num, 1024, s);
    }
    s.parse::<u64>().map_err(/* ... */)
}
```

`Ki`, `Mi`, `Gi`, `Ti` are binary prefixes (powers of 1024). A bare number is bytes, the same as Kubernetes.

CPU gets its own parser, `parse_cpu_millicores`, and here we follow Kubernetes too: a bare number is *cores*. `cpu = "2"` is two cores (2000 millicores), `"0.5"` is half a core, and the `m` suffix is millicores, so `"250m"` is a quarter of a core. Everything inside Reliaburger counts millicores, so that's what the parser returns.

It didn't start out that way. The first version had one parser for both resources, where a bare number was "base units": bytes for memory, millicores for CPU. So `cpu = "2"` quietly asked for two *thousandths* of a core. Anyone arriving from Kubernetes, where `cpu: 2` means two cores, got a workload that crawled and no error to explain why. Splitting the parser is what makes the unit visible at the type level: nothing can accidentally read a CPU string as bytes any more.

The fractional part is parsed by hand rather than through `f64`, because `0.1` has no exact binary floating-point representation and we don't want `"0.1"` turning into 99 millicores. Anything finer than a millicore (`"0.0005"`) is an error rather than a silent rounding.

Two pieces of Rust syntax here deserve a closer look, because they'll appear constantly from now on.

**`if let Some(num) = s.strip_suffix("Gi")`**: this combines two concepts. First, `strip_suffix` doesn't return a plain string. It returns `Option<&str>`, which is Rust's way of saying "this might or might not have a value." `Option` is an enum with two variants: `Some(value)` when there's a result, and `None` when there isn't. No nulls, no null pointer exceptions, no checking for `-1` or empty strings. The compiler forces you to handle both cases.

`if let` is pattern matching in a conditional. It says "if this value matches the pattern `Some(num)`, bind the inner value to `num` and run the block. Otherwise, skip it." In Python you'd write `if (num := s.removesuffix("Gi")) != s:` or check the return value for `None`. In Go you'd check `if strings.HasSuffix(s, "Gi")` and then strip it in a separate step. Rust fuses the check and the extraction into one expression, and the compiler guarantees you can't accidentally use `num` when the suffix wasn't there.

**`s.parse::<u64>().map_err(/* ... */)`**: two things here. `s.parse::<u64>()` calls the `parse` method on a string, and the `::<u64>` part is a *turbofish* (yes, that's what the Rust community actually calls it). It tells the compiler which type to parse into. Without it, the compiler would need to infer the type from context, which isn't always possible. You could also write `let n: u64 = s.parse()` and let the type annotation do the work, but turbofish keeps it inline.

`parse` returns `Result<u64, ParseIntError>`, which is Rust's other "might fail" type. Where `Option` is "value or nothing," `Result` is "value or error." `.map_err(...)` transforms the error variant: it takes the `ParseIntError` from the standard library and converts it into our `ConfigError` type, keeping the success value untouched. This kind of chaining (calling a method, then mapping the error) is idiomatic Rust. You'll see `.map()`, `.map_err()`, `.and_then()`, and `?` used together to build pipelines that handle errors without nested `if` statements.

`ResourceRange` splits the string on `-` and parses both halves. If there's no `-`, request and limit are the same value. The struct itself is just two `u64`s, and it doesn't know whether they're millicores or bytes, so the unit has to come from the field. Serde lets a field pick its own (de)serialisation functions:

```rust
#[serde(default, with = "super::types::cpu_range", skip_serializing_if = "Option::is_none")]
pub cpu: Option<ResourceRange>,
```

`with = "cpu_range"` points serde at a module containing a `serialize` and a `deserialize` function, used instead of the type's own implementation. `cpu_range` reads the string with the CPU parser and writes it back with an `m` suffix; `memory_range` does the same with bytes. The suffix on the way out matters: without it, 500 millicores would serialise as `"500"`, and the next read would see 500 cores. `default` is needed because a `with` field loses serde's built-in "missing `Option` means `None`" behaviour.

Inside the module, `Option::<String>::deserialize(deserializer)?` reads an optional string, `.map(...)` parses it if present, and `.transpose()` turns the resulting `Option<Result<T, E>>` inside out into `Result<Option<T>, E>` so the `?`-style error handling works. `ResourceRange::parse_cpu` and `parse_memory` share one private helper that takes the value parser as an argument of type `fn(&str) -> Result<u64, ConfigError>`: a plain function pointer, like a C function pointer, with no closure capture and no allocation.

### EnvValue and encrypted secrets

Environment variables can be plain text or encrypted:

```toml
[app.api.env]
NODE_ENV = "production"
DATABASE_URL = "ENC[AGE:YWdlLWVuY3J5cHRpb24...]"
```

Rather than treating everything as strings and checking later, we detect the `ENC[AGE:` prefix at parse time:

```rust
pub enum EnvValue {
    Plain(String),
    Encrypted(String),
}
```

If you're coming from C or Go, you might be thinking "I'd just use a string and check the prefix when I need to." You could. But then every function that handles env vars would need to remember to check. Forget once, and you've got an encrypted blob being passed to a process as a literal `DATABASE_URL=ENC[AGE:YWdl...]`. That's the kind of bug you find at 3am in production.

Rust enums prevent this entirely, because they're not like C enums. A C enum is just a named integer. A Rust enum is a *tagged union*: each variant can carry different data. `EnvValue::Plain(String)` and `EnvValue::Encrypted(String)` both hold a string, but the tag tells you which kind. When you want to use the value, you `match` on it:

```rust
match env_value {
    EnvValue::Plain(s) => set_env_var(key, s),
    EnvValue::Encrypted(s) => set_env_var(key, decrypt(s)?),
}
```

The compiler won't let you forget a variant. If you handle `Plain` but not `Encrypted`, the code doesn't compile. That's the guarantee: you can't accidentally skip decryption, because the type system forces you to decide what to do with each case. We already saw this pattern with `Replicas` (`Fixed(u32)` vs `DaemonSet`) and `Option` (`Some(value)` vs `None`). It's the same idea each time: encode the possibilities in the type, let the compiler enforce exhaustive handling.

## Validation as a separate pass

You might wonder why we don't validate everything during parsing. An app without an image should be an error, right? A config file with both `content` and `source` set should be rejected.

We *could* do this in the serde layer, but we'd lose something valuable. TOML parse errors come with line numbers: "expected a string at line 42, column 8". Domain validation errors need different context: "app 'web' requires an image". If we mix them, we get confusing error messages: a line number for a semantic problem, or a semantic message for a syntax problem.

So we separate the two. First, parse the TOML. If that fails, the user sees a TOML error with a line number. If it succeeds, run validation. If *that* fails, the user sees a domain error with the resource name and a clear description.

```rust
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to parse TOML: {0}")]
    TomlParse(#[from] toml::de::Error),

    #[error("app {name:?} requires an image")]
    MissingImage { name: String },

    #[error("config file in app {name:?} must have exactly one of 'content' or 'source'")]
    InvalidConfigFile { name: String },
    // ...
}
```

The `thiserror` crate generates the `Display` implementation from the `#[error(...)]` attributes. The `#[from]` attribute on `TomlParse` generates a `From<toml::de::Error>` impl, so we can use `?` to convert TOML errors automatically.

The validation function checks each app, each job, each config file:

```rust
impl Config {
    pub fn validate(&self) -> Result<(), ConfigError> {
        for (name, app) in &self.app {
            if app.image.is_none() {
                return Err(ConfigError::MissingImage { name: name.clone() });
            }
            for cf in &app.config_file {
                match (&cf.content, &cf.source) {
                    (Some(_), Some(_)) | (None, None) => {
                        return Err(ConfigError::InvalidConfigFile { name: name.clone() });
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}
```

Parse, then validate. Two steps, clean errors, no confusion.

Names deserve validation too, and we learnt that the hard way. An app called `Bad` used to deploy happily as `default__Bad-0`, and an empty name got through as well. Names end up in DNS names, instance IDs and filesystem paths, so validation now insists that app, job and namespace names are lowercase DNS labels: 1 to 63 ASCII letters, digits or hyphens, starting and ending with a letter or digit. We reject bad names rather than lowercasing them, because normalising could quietly merge two names you meant to keep apart. Bun runs the same check when it admits a command, so an API call can't sneak past what the config file couldn't.

## Tests first

We haven't written a single line of implementation code without a test to drive it. Here's what the testing process looks like.

The naming convention is important: test names are behaviour sentences. Not `test_config_1` or `test_parse`. Instead:

```rust
#[test]
fn replicas_deserialise_integer() {
    #[derive(Deserialize)]
    struct W { replicas: Replicas }
    let w: W = toml::from_str("replicas = 3").unwrap();
    assert_eq!(w.replicas, Replicas::Fixed(3));
}
```

Let's walk through this line by line. `#[test]` marks the function as a test case: `cargo test` will find it and run it. The function takes no arguments and returns nothing; if it panics, the test fails.

`struct W { replicas: Replicas }` defines a throwaway wrapper struct *inside* the test function. Yes, you can define types inside functions in Rust. We need this because TOML has key-value pairs (`replicas = 3`), not bare values. Serde needs a struct with a field named `replicas` to know which key to look for. The `#[derive(Deserialize)]` on the line above generates the deserialisation code for this struct, same as it would at the top level.

`let w: W = toml::from_str("replicas = 3").unwrap();` parses the TOML string into our wrapper struct. `let` declares a variable (`w`), and `: W` is a type annotation telling the compiler what type we expect. `toml::from_str` returns a `Result<W, Error>`: remember, parsing can fail. `.unwrap()` says "if this is `Ok`, give me the value; if it's `Err`, panic." We said earlier that `.unwrap()` is banned in production code because panicking crashes the programme. But in tests, panicking *is* how you signal failure. If this parse fails, the test fails with a clear error message showing what went wrong.

`assert_eq!(w.replicas, Replicas::Fixed(3))` checks that the parsed value matches what we expect. `assert_eq!` is a macro (the `!` suffix is how Rust marks macros) that compares two values and panics with a nice diff if they're not equal. This works because we derived `PartialEq` on `Replicas` earlier. Without that derive, the compiler wouldn't know how to compare two `Replicas` values.

Now the other two tests:

```rust
#[test]
fn replicas_deserialise_zero_rejected() {
    #[derive(Deserialize)]
    struct W { replicas: Replicas }
    assert!(toml::from_str::<W>("replicas = 0").is_err());
}

#[test]
fn parse_resource_range_request_exceeds_limit_rejected() {
    assert!(ResourceRange::parse_cpu("500m-100m").is_err());
}
```

Read the test name and you know exactly what behaviour it's verifying. `replicas_deserialise_zero_rejected`: replicas of zero should fail. `parse_resource_range_request_exceeds_limit_rejected`: asking for more than your limit is an error.

Each config parsing test was written before the code it tests. Some of them describe happy paths (minimal app parses, all fields parse, round-trip works). Others describe failure modes (missing image rejected, invalid port rejected, non-absolute path rejected). Every one passed before we moved on.

`cargo test` runs them all in under a second. That's the feedback loop we want: make a change, run the tests, know immediately if something broke.

```
test config::types::tests::parse_resource_range_cpu_with_range ... ok
test config::types::tests::replicas_deserialise_star ... ok
test config::app::tests::parse_app_with_health_check ... ok
test config::validate::tests::validate_app_missing_image_rejected ... ok
...
```

All passing. No containers yet, no networking, no gossip protocol. Just a solid configuration layer that we can trust completely. Everything we build from here (the container runtime, the health checker, the scheduler) will parse its config through these types. And we know they work.

## The container runtime interface

Now we need something that actually runs containers. That something is Grill.

The name follows the burger theme (Reliaburger, Bun, Relish, Meat, Mustard...), but the architecture is practical. When you run a container on Linux, two layers are involved:

1. **runc** does the actual work. It creates Linux namespaces (isolating the container's view of the filesystem, network, and processes from the host), sets up cgroups (limiting CPU, memory, and other resources), applies the security settings the spec asks for (a seccomp filter, capabilities), and exec's the container's entrypoint. It's a single binary that creates a container and exits.

2. **Grill** manages runc. It translates our `AppSpec` configuration into the OCI runtime specification that runc expects, allocates host ports, computes cgroup parameters, and tracks the lifecycle state of each container. Grill is the only part we write.

In the Docker and Kubernetes world, there's usually a third layer in between: **containerd**, a daemon that manages runc, pulls images, persists state across reboots, and exposes a gRPC API. We skip it. containerd adds protobuf serialisation, a socket connection, and a daemon that needs to be running. We talk to runc directly, and handle image pulling ourselves. This gives us fewer moving parts, no daemon dependency, and full control over the lifecycle. If we need containerd later, we'll add another `Grill` implementation. The trait boundary makes that a local change.

For Phase 1, we're building the parts of Grill that work without real containers: the state machine, port allocation, cgroup computation, and OCI spec generation. These are pure logic, testable on any platform. The runc integration and image pulling come later in this chapter.

## State machines in Rust

Every container goes through a lifecycle. It starts as a request, gets prepared, starts running, might become unhealthy, gets stopped, and might restart. We need to track this precisely, because the wrong state transition (marking a container as "running" when it hasn't passed its health check yet) means sending traffic to a process that isn't ready.

Here's the state machine:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContainerState {
    Pending,
    Preparing,
    Initialising,
    Starting,
    HealthWait,
    Running,
    Unhealthy,
    Stopping,
    Stopped,
    Failed,
}
```

Ten states. Each one means something specific:

- **Pending**: we've received the spec but haven't started work.
- **Preparing**: pulling the container image.
- **Initialising**: running init containers (setup tasks that must complete before the main process).
- **Starting**: the main process is launching.
- **HealthWait**: it's running, but we haven't confirmed it's healthy yet. No traffic.
- **Running**: healthy and receiving traffic.
- **Unhealthy**: health checks are failing. Removed from the service map, no new traffic.
- **Stopping**: graceful shutdown in progress, draining existing connections.
- **Stopped**: process has exited, resources cleaned up.
- **Failed**: permanent failure. Exceeded restart limits, an init container crashed, or it never passed its startup health check.

The key insight is that not all transitions are valid. You can't go from `Pending` directly to `Running`: you have to prepare first, start, and pass health checks. You can't go from `Failed` to `Running`: you have to start over from `Pending`. The state machine enforces this:

```rust
impl ContainerState {
    pub fn can_transition_to(self, next: ContainerState) -> bool {
        matches!(
            (self, next),
            (Pending, Preparing)
                | (Preparing, Initialising)
                | (Preparing, Starting)
                | (Preparing, Failed)
                | (Initialising, Starting)
                | (Initialising, Failed)
                | (Starting, HealthWait)
                | (Starting, Failed)
                | (HealthWait, Running)
                | (HealthWait, Failed)
                | (Running, Unhealthy)
                | (Running, Stopping)
                | (Unhealthy, Running)
                | (Unhealthy, Stopping)
                | (Stopping, Stopped)
                | (Stopped, Pending)
                | (Stopped, Failed)
        )
    }
}
```

This uses `match`, which is Rust's pattern matching. If you're coming from C, think of `switch`, but the compiler guarantees you handle every case. If you add a new variant to `ContainerState` and forget to add its transitions here, the code won't compile. In C, the `switch` would silently fall through to `default`. In Go, the compiler wouldn't complain either. Rust catches it at build time.

The `matches!()` macro is shorthand for "does this value match any of these patterns?" It returns a `bool`. The `(self, next)` creates a tuple, and each `(Pending, Preparing)` is a pattern that matches when `self` is `Pending` and `next` is `Preparing`. The `|` between patterns means "or": match any of these.

The `_` wildcard pattern (which you'll see in other `match` expressions) means "I don't care what this value is." It's the catch-all case. But notice we don't use `_` here. We list every valid transition explicitly. If we'd used a catch-all `_ => false`, adding a new state wouldn't trigger a compilation error, and we'd silently miss transitions. By listing them exhaustively, the compiler works for us.

Now look at how we implement `Display` for `ContainerState`:

```rust
impl fmt::Display for ContainerState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ContainerState::Pending => write!(f, "pending"),
            ContainerState::Preparing => write!(f, "preparing"),
            ContainerState::Initialising => write!(f, "initialising"),
            // ... and so on for each variant
        }
    }
}
```

This is the first time we're implementing a trait by hand rather than deriving it. When we wrote `#[derive(Debug)]`, the compiler generated the `Debug` trait implementation automatically. But `Display` can't be derived: the compiler doesn't know how you want your type displayed to users (should it say "Pending" or "pending" or "PENDING"?). So we write the `impl` block ourselves.

An `impl Trait for Type` block is like implementing an interface in Go or Java, but explicit. In Go, a type satisfies an interface just by having the right methods: you don't declare it. In Rust, you say `impl Display for ContainerState` and the compiler checks that you've provided all the required methods. The `write!()` macro inside `fmt` works like `format!()` but writes to the formatter instead of creating a new string.

## Port allocation: randomness and concurrency

Every container that exposes a port needs a host port mapped to it. When traffic arrives at the host on port 34217, Grill routes it to the container's internal port (say, 8080). We need to hand out these host ports without collisions, and release them when containers stop.

```rust
#[derive(Debug, Clone)]
pub struct PortAllocator {
    range_start: u16,
    range_end: u16,
    allocated: Arc<Mutex<HashSet<u16>>>,
}
```

Three new concepts packed into one struct.

**`Arc`** stands for "Atomically Reference Counted." In Rust, every value has exactly one owner. When the owner goes out of scope, the value is dropped (freed). This is how Rust avoids garbage collection: the compiler knows at compile time when to free memory. But sometimes multiple parts of your program need to share a value. `Arc` solves this: it wraps a value and keeps a count of how many references exist. When the count reaches zero, the value is dropped. If you're coming from Python or Java, this is roughly what the garbage collector does, but deterministic: you know exactly when it happens, and there are no GC pauses.

**`Mutex`** provides mutual exclusion. Rust normally prevents you from mutating shared data: if two tasks could modify the `HashSet` simultaneously, you'd get a data race, and Rust's ownership rules are designed to make data races a compile-time error. `Mutex` is the escape hatch: it lets you mutate shared data, but only after acquiring a lock. The key word here is `tokio::sync::Mutex`, not `std::sync::Mutex`. The standard library's mutex blocks the OS thread when waiting for the lock. In an async programme, that's catastrophic: it blocks the entire Tokio worker thread, starving every other task on that thread. Tokio's mutex suspends the async task instead, letting the worker thread run other tasks while waiting. In Go, goroutines are preemptively scheduled, so a blocked goroutine doesn't starve others. In Rust, you have to make the right choice yourself.

**`Arc<Mutex<HashSet<u16>>>`** is the idiomatic Rust way to share mutable data across async tasks. `Arc` handles the sharing, `Mutex` handles the mutation, `HashSet` is the actual data. In Go, you'd write a `struct` with a `sync.Mutex` and a `map`. The difference is that in Rust, the compiler won't let you access the `HashSet` without going through the `Mutex`: there's no way to accidentally forget the lock.

Here's how allocation works:

```rust
pub async fn allocate(&self) -> Result<u16, PortError> {
    let mut allocated = self.allocated.lock().await;
    if allocated.len() >= self.total_ports() {
        return Err(PortError::Exhausted { ... });
    }

    let mut rng = rand::rng();
    let first = rng.random_range(0..self.total_ports());
    for offset in 0..self.total_ports() {
        let port = self.range_start + ((first + offset) % self.total_ports()) as u16;
        if allocated.insert(port) {
            return Ok(port);
        }
    }
    Err(PortError::Exhausted { ... })
}
```

`async fn` and `.await`: this is the first async code in the project. Rust's async model is fundamentally different from Go's goroutines. In Go, every goroutine is independently scheduled by the runtime: you call a function, it might be suspended at any point, and you don't explicitly mark where. In Rust, `async fn` returns a *future*: a value that represents work that hasn't happened yet. Nothing executes until you `.await` it. Each `.await` is an explicit point where the runtime can suspend your task and run another. This is more verbose than Go (you have to write `.await` everywhere), but it makes suspension points visible in the code. You always know where your task might be paused.

`self.allocated.lock().await` acquires the mutex lock. The `.await` is crucial: it means "if the lock is held by another task, suspend me and let other tasks run." Without `.await`, this would be `std::sync::Mutex::lock()`, which blocks the thread.

Why random port selection instead of sequential? Two reasons. Sequential assignment is predictable, which is a minor security concern (an attacker who knows your allocation pattern can guess which ports are in use). And sequential assignment creates hot-spots when containers are frequently created and destroyed: you'd keep reusing the same low ports while the rest of the range sits idle.

`rand::rng()` returns a handle to a thread-local random number generator, seeded from the operating system. `rng.random_range(start..end)` picks a random number in the half-open range `[start, end)`. These come from the `rand` crate, which we added to our dependencies. `random_range` is a method of the `RngExt` trait, and a trait's methods are only callable when the trait is in scope, so the file starts with `use rand::RngExt;`. (Before `rand` 0.9 these were `thread_rng()` and `gen_range`, and the trait was called `Rng`; you'll still see the old names in older code.) `allocated.insert(port)` tries to add the port to the set. If it's already there (collision), `insert` returns `false` and we move on. If it succeeds, `insert` returns `true` and we return the port.

Only the starting point is random. From there we walk the range once, wrapping around with `%`. Our first version kept guessing at random, capped at a thousand attempts. That's fine in an empty range and wrong in a nearly full one: with one free port in 64,000, a thousand guesses almost always miss it and report exhaustion that isn't there. Walking the range can't miss, and the regression test proves it by reserving 63,999 ports and asking for the last one, over and over.

## Speaking cgroup v2

Cgroups (control groups) are a Linux kernel feature that limits how much CPU, memory, and other resources a process can use. Every container orchestrator uses them. Kubernetes uses them. Docker uses them. We use them.

cgroup v2 organises limits as a filesystem hierarchy under `/sys/fs/cgroup`. To limit a container's CPU, you write a value to a file. No system calls, no APIs: just write a string to a file. The kernel reads it and enforces the limit.

Reliaburger creates its cgroup hierarchy under `/sys/fs/cgroup/reliaburger/{namespace}/{app_name}/{instance}`:

```rust
pub fn cgroup_path(namespace: &str, app_name: &str, instance: u32) -> PathBuf {
    PathBuf::from(format!("{CGROUP_ROOT}/{namespace}/{app_name}/{instance}"))
}
```

`format!()` is Rust's string interpolation macro, similar to Python's f-strings or Go's `fmt.Sprintf`. But unlike `Sprintf`, the compiler checks the format string at compile time. If you reference a variable that doesn't exist, or use the wrong format specifier, you get a compilation error, not a runtime panic.

That's where the chapter started, and `cgroup_path` still exists. A live instance uses `instance_cgroup_path` instead, whose leaf is `g{generation}-{ordinal}` (`/sys/fs/cgroup/reliaburger/default/web/g3-0`, say) rather than a bare ordinal. During a rolling deploy the old `web-0` and its successor exist side by side, and with a bare `0` they'd share one directory: retiring the old container would delete the new one's cgroup. Putting the deployment generation in the name gives each its own. The function also refuses an instance id whose shape doesn't match its namespace and app, so a confused caller can't point it somewhere else.

CPU limits use two parameters. `cpu.max` is a hard limit: "this container can use at most X microseconds of CPU time per Y-microsecond period." `cpu.weight` is proportional sharing: "when the CPU is contended, give this container this share relative to others."

The conversion from millicores (what users write in config) to microseconds (what the kernel expects) is straightforward:

```rust
pub(crate) fn cpu_quota_us(millicores: u64) -> Option<u64> {
    millicores
        .checked_mul(CGROUP_PERIOD_US)
        .map(|product| product / 1000)
}

pub fn cpu_max_from_millicores(millicores: u64) -> String {
    match cpu_quota_us(millicores) {
        Some(quota_us) => format!("{quota_us} {CGROUP_PERIOD_US}"),
        None => format!("max {CGROUP_PERIOD_US}"),
    }
}
```

500 millicores means "half a CPU." With a 100ms (100,000 microsecond) period, that's 50,000 microseconds of quota: `"50000 100000"`. 1000 millicores is a full CPU: `"100000 100000"`. 2000 millicores is two CPUs: `"200000 100000"`. The kernel allows quota larger than the period.

The first version multiplied with a plain `*`, and the 0.3.0 review found the hole in that ([#2042](https://github.com/reliaburger/reliaburger/issues/2042)). Parsing bounded a CPU limit only by `u64`, so `cpu = "1-200000000000000"` passed, and multiplying it by 100,000 overflows. What happens then depends on the build: a debug build panics, and a release build wraps around silently, which here meant a garbage quota, or a negative one once the OCI spec cast it to `i64`. `checked_mul` is the standard library's way of saying "multiply, or tell me it didn't fit": it returns `Option<u64>`, `None` on overflow. There are siblings for other policies, `wrapping_mul` and `saturating_mul`, and choosing one says in the code what overflow should mean. Here it means no limit (`max`). It can't happen through config any more, though, because `ResourceRange::parse_cpu` now refuses a limit above `MAX_CPU_LIMIT_MILLICORES`, 65,536 cores. Linux builds for at most 8,192 CPUs, so no real node is anywhere near it.

For `cpu.weight`, we convert millicores to the kernel's 1-10000 range using `.clamp()`:

```rust
pub fn cpu_weight_from_millicores(millicores: u64) -> u32 {
    let weight = millicores / 10;
    (weight as u32).clamp(1, 10000)
}
```

`.clamp(min, max)` is a standard library method on numeric types that bounds a value: if it's below `min`, return `min`; if it's above `max`, return `max`; otherwise return it unchanged.

Memory limits are simpler. `memory.max` is the hard limit in bytes: exceed it and the kernel OOM-kills your process. We set it to the configured limit, and that's the only memory knob the container's cgroup gets. The request isn't a cgroup setting at all. It's a reservation: the scheduler adds it up so it never puts more requested memory on a node than the node has.

We used to write the request to `memory.high` as well. `memory.high` is a soft limit: cross it and the kernel reclaims the cgroup's memory and, if it can't get below the line, puts the process to sleep each time it returns from a system call. The idea was breathing room between "the kernel starts pushing back" and "the kernel kills you." It took the 0.3.0 rehearsal gate to show what it really did ([#1955](https://github.com/reliaburger/reliaburger/issues/1955)).

The quickstart's burger demo asks for `memory = "8Mi-32Mi"`. When its containers started on node 1, every one failed with `runc startup timed out`, about 11 seconds apart. The kernel told us why. The stuck `runc init` was in state `D`, and its wait channel was `__mem_cgroup_handle_over_high`. Before runc hands the cgroup to your program, its own `runc init` runs in it, and the runc 1.4 in the Ubuntu 26.04 guest holds about 10 MiB of anonymous memory there. That's more than 8 MiB. The guest has no swap, so the kernel can't reclaim anonymous pages; it can only keep throttling. By hand on the same node, `runc run -d` of that bundle took 13 ms with no `memory.high`, 12 ms with 12 MiB, and 20 to 35 seconds with 8 MiB, past Bun's 10-second start deadline. Node 2 took 4 seconds with the same 8 MiB, which is why the same image "worked" there: how hard the throttle bites depends on the node, so a soft limit just under the runtime's own footprint is a coin toss.

So a request no longer touches the cgroup. Couldn't we use `memory.low`, the kernel's protection floor, instead? Not here: a cgroup's `memory.low` only counts up to its parents' protection, and our `/reliaburger/{namespace}/{app}` parents have none, so it would be a setting that does nothing. Kubernetes reached the same answer by default: a pod's memory request schedules it and nothing else, unless you opt into the alpha Memory QoS feature. Even that derives `memory.high` from the *limit*, never the request, and turns the request into `memory.min`, which it also writes on every parent cgroup so the protection is real ([Kubernetes Memory QoS](https://kubernetes.io/blog/2023/05/05/qos-memory-resources/)). A workload that grows past its request now runs until its limit, and the limit is where the kernel says no.

The gated test for this, `a_memory_request_smaller_than_runc_init_does_not_hold_the_start` in `tests/owned_runc.rs`, starts a container that asks for 4 MiB and used to check that the start took under five seconds. A loaded VM can take that long with no throttling at all ([#2801](https://github.com/reliaburger/reliaburger/issues/2801)), so the test now asks the kernel instead. A cgroup's `memory.events` file counts a `high` event each time its tasks cross `memory.high` and are pushed into reclaim. The test reads it once the workload is running and requires `high 0`. The start time is left only as a 30-second guard against a start that never comes.

### A floor under the limit

That fixed the request. The limit has the same problem in a blunter form ([#1959](https://github.com/reliaburger/reliaburger/issues/1959)). `runc init` still runs in the container's cgroup, and `memory.max` is a hard ceiling, so a limit below its footprint doesn't throttle it: the kernel kills it. On a soak node, runc 1.4's init peaked at 10.9 to 13.3 MB, and `runc create` failed at 8, 10 and 12 MiB with `container init was OOM-killed (memory limit too low?)`. runc 1.5 needs about 4 MiB, but a node can run either. Before this change, all you saw was a start failure, with runc's question mark buried in a log.

So the floor gets a name and a home next to the code that writes `memory.max`, in `src/grill/oci.rs`:

```rust
pub const RUNC_INIT_MEMORY_BYTES: u64 = 16 << 20;

// The highest memory.peak measured for runc init: lowering the room below it
// fails the build.
const _: () = assert!(RUNC_INIT_MEMORY_BYTES >= 13_266_944);
```

The name says what the number measures, runc init's footprint, not one of the rules that use it. Chapter 17's shared-runc helper hit the same footprint the same week and first got its own 16 MiB constant ([#1957](https://github.com/reliaburger/reliaburger/issues/1957)). Two constants for one measurement drift apart the day someone updates one, so the helper's cap now adds this one.

`16 << 20` is 16 shifted left by 20 bits, which is 16 × 2²⁰, or 16 MiB. The second line is a compile-time assertion. A `const` item is evaluated by the compiler, and `assert!` inside one runs then, not when the program does. If someone lowers the floor below the measured peak, the crate doesn't build. Naming the constant `_` means we never refer to it; it exists only to be checked. C has `_Static_assert` for this; Go has nothing built in.

Should `relish apply` warn about a small limit, or refuse it? We refuse. A warning makes sense when the config might work: here it can't, on the runc a node ships today. A warning scrolls past, the apply succeeds, and the user gets a start failure a minute later on some node, which is exactly what we set out to remove. Refusing fails fast, at the desk, with a message that says what to change:

```
memory in "app \"tiny\"": memory limit 8Mi is below the 16Mi a container needs to start: runc init runs inside the container's cgroup first and is OOM-killed under it
```

The check, `runc_memory_floor_refusal` in `src/config/validate.rs`, looks only at the limit. A request of 4 MiB under a 16 MiB limit is still fine, because after #1955 the request touches no cgroup file. It only applies where runc init really runs in the workload's cgroup: an app with an `image` and its sidecars, a fresh `runc` job and a task array's `runc` template. A host app or `process` job has no runc, and a `shared-runc` task is cloned straight into its task cgroup with `CLONE_INTO_CGROUP`, so runc init never runs there (Chapter 17 has the details).

The function returns `Option<String>`: `None` means "fine", `Some(reason)` means "refuse, and here's why". Its body is three lines:

```rust
let limit = memory?.limit;
(limit < RUNC_INIT_MEMORY_BYTES).then(|| format!(/* ... */))
```

The `?` works on `Option` as well as `Result`: if `memory` is `None` (no limit set), the function returns `None` right there. `bool::then` turns a condition into an `Option`, running the closure only when the condition is true. Go would write the same thing as an `if` and two returns; it's a matter of taste, and here the short form reads like the rule it states.

Validation can't catch everything. A cluster can hold an app applied before this check existed, or a node can run a runc that needs even more. So Grill gets the second half. When `runc run` exits non-zero before the container ever ran, `owned_start` in `src/grill/runc/owned.rs` reads what runc wrote to stderr and hands it to `explain_runc_init_oom`. If runc said `OOM-killed`, the start fails with a `StartFailed` error that names the limit and the floor, instead of a bare exit:

```
runc init was OOM-killed before the workload started: it runs inside the container's cgroup and the memory limit of 8Mi is too small for it; give the app or job a memory limit of at least 16Mi
```

We match runc's text, which is fragile in principle: a future runc could reword it. The cost of that is small, though. If the match misses, we're back to the old generic failure, not a wrong answer. The pure function is tested on its own with runc's real message, and it works on any platform, like the cgroup helpers above.

An OOM-killed init wasn't the only way `runc run` could fail and leave Bun none the wiser. A soak during 0.4.0 deployed podinfo with `args = ["--port=9898"]` and no `command`. An app's `args` replace the image's `Cmd`, and podinfo has no `Entrypoint`: its program, `./podinfo`, lives in `Cmd`. So runc was asked to run a program called `--port=9898`. It refused, with `runc run failed: unable to start container process: exec: "--port=9898": executable file not found in $PATH`, and exited 1.

`owned_start` only looked for the OOM text, so anything else counted as a start. That's the right call for a workload that ran and then exited: `runc run` passes on the workload's own exit code, and a crash is the supervisor's to handle. Here, though, nothing had run. The start "succeeded" with no process behind it. A moment later Bun tried to write the instance's adoption record, which needs a pid, and the deploy failed with `runtime did not expose a process identity for durable replacement adoption` ([#2689](https://github.com/reliaburger/reliaburger/issues/2689)). Every word of that is true, and none of it helps. It even sent us looking at rolling deploys, which this brand-new app had no business using. It only rolled because its first, fresh attempt had failed the same way and left an instance behind for the retry to replace.

The difference between the two exits is in the text. runc prefixes its own failures with `runc run failed:`; a workload's exit carries no such line. `runc_run_failure` in `src/grill/oci.rs` looks for it and sorts what it finds:

```rust
pub enum RuncRunFailure {
    Refused(LaunchProblem),
    Failed(String),
}
```

`Refused` is runc saying `exec: "PROGRAM": executable file not found` (or `no such file or directory`, `permission denied`). It carries the same `LaunchProblem` the process runtime has used since #881, so a container whose program is missing now fails the start with `binary not found: --port=9898`, which is the actual problem, and a fresh instance shows that reason in `relish apps`, as a missing host binary does. `Failed` is any other runc error, passed on in runc's own words. The OOM check still runs first, since its explanation names the limit. A workload that exits on its own with no runc line still counts as started, and an integration test in `tests/owned_runc.rs` (`make test-linux`) holds that line, next to the one that asks runc to run `--port=9898`.

The adoption record's own errors changed too. A missing pid almost always means the process had already exited, so they now say that, instead of sounding like a gap in adoption.

Notice that none of these functions touch the filesystem. They compute values and return them. The actual writing to `/sys/fs/cgroup` happens elsewhere, when we're running on Linux with the right permissions. This separation is deliberate. These functions are pure: same input, same output, no side effects. That makes them testable on any platform: your CI server, your macOS laptop, anywhere. We test the computation now and test the filesystem operations in integration tests on Linux later.

### A ceiling on processes

CPU and memory aren't the only things a container can exhaust. Run `:(){ :|:& };:` in a container with no process limit and within seconds the node hits `kernel.threads-max`. From then on every `fork` on the node fails with `EAGAIN`, Bun's included, and stopping the offender needs a `runc kill` child that Bun can no longer start. Until 0.3.4 that was every app: jobs had a `pids` field since #741, but an app, its init containers and its sidecars never got a `pids.max` (#2386).

Now the resource builder takes a third argument, and an image app always passes one:

```rust
fn build_resources(spec: &AppSpec) -> Option<OciResources> {
    let host = spec.exec.is_some() || spec.script.is_some();
    let pids = (!host).then(|| container_pids(spec.pids));
    build_resources_from_ranges(spec.cpu.as_ref(), spec.memory.as_ref(), pids)
}

fn container_pids(asked: Option<PidsLimit>) -> u32 {
    asked.map_or(DEFAULT_CONTAINER_PIDS, |limit| limit.get())
}
```

`map_or(default, f)` is `match asked { Some(limit) => f(limit), None => default }` in one call. The default, `DEFAULT_CONTAINER_PIDS`, is 4,096: enough for a JVM or a Postgres with hundreds of connections, and a tiny slice of a node's process table. An app that needs more sets `pids`, up to the same 32,768 a job may ask for, and `PidsLimit` (the type jobs already used) refuses 0 and anything above that when the TOML is parsed, so no later code has to check. A sidecar has its own cgroup and its own `pids`. An init container runs in the app's cgroup before the app does, so it takes the app's limit. A host app gets none: it's a process on the node, with no container cgroup to put the limit in, and `relish apply` refuses `pids` on one rather than accept a number it would ignore.

Jobs keep their old rule, no limit unless they ask. Their commands already run under a 256 default when an executor reuses its container, and a fresh job container is the one place where "unset means unlimited" was a deliberate choice.

The default changes behaviour for an app that already runs more than 4,096 threads, and that's a real cost: it fails with `EAGAIN` where it used to work. We took it because the alternative fails worse. An app over the limit breaks itself; an app with no limit can break the node and every other app on it.

### The last one out turns off the lights

A cgroup is a directory, and a directory stays until someone removes it. runc removes the leaf it made for a container when it deletes the container, so `/sys/fs/cgroup/reliaburger/shop/web/g3-0` goes. Its parents, `shop/web` and `shop`, don't. runc made them on the way down, but it can't know whether anyone else uses them, so it leaves them alone. Nobody noticed for a long time, because a node's namespaces are few and long-lived. Then `relish test` arrived. Every run makes namespaces named `rbtest-<run id>-NN`, deploys into them, removes its apps and goes home. On the shared test VM, each run left one more empty namespace cgroup behind ([#2324](https://github.com/reliaburger/reliaburger/issues/2324)).

Removing an empty directory sounds like a one-liner. The catch is a launch into the same namespace. runc builds a container's cgroup one level at a time: make `shop`, enable the CPU and memory controllers in it, make `shop/api`, enable them there, make the leaf. If we remove `shop` between two of those steps, the launch fails with "no such file or directory", which looks nothing like "your other app happened to stop at the same moment". The kernel protects everything that already exists (an `rmdir` on a cgroup with processes or child cgroups fails), but it can't protect a directory a launcher is about to fill.

So everything in Bun that launches a workload under the hierarchy takes a hold first. `src/grill/workload_groups.rs` keeps a count per `(namespace, group)`, where the group is the app's name or an executor's `executor-<prefix>` directory:

```rust
pub fn hold(self: &Arc<Self>, namespace: &str, group: &str) -> WorkloadGroupHold {
    let key = (crate::config::valid_workload_label(namespace)
        && crate::config::valid_workload_label(group))
    .then(|| (namespace.to_string(), group.to_string()));
    if let Some(key) = &key {
        let mut state = self.lock();
        *state.users.entry(key.clone()).or_default() += 1;
        state.unremoved.remove(key);
    }
    WorkloadGroupHold {
        groups: Arc::clone(self),
        key,
    }
}
```

`self: &Arc<Self>` is a method receiver you haven't seen yet. Most methods take `&self`; this one says "call me on an `Arc` of the registry", so the method can clone that `Arc` into the hold it returns. The hold then keeps the registry alive for as long as the hold exists, wherever it ends up. `bool::then` turns a condition into an `Option`: `Some(key)` when both names are valid workload labels, `None` otherwise. A hold for `../etc` is a hold on nothing.

A hold is given back in one of two ways, and the difference matters:

```rust
impl WorkloadGroupHold {
    /// Give the claim up now that its workload's cgroup is gone.
    pub fn release(mut self) {
        if let Some(key) = self.key.take() {
            self.groups.give_back(&key, true);
        }
    }
}

impl Drop for WorkloadGroupHold {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.groups.give_back(&key, false);
        }
    }
}
```

`release(mut self)` takes the hold *by value*. After the call the caller doesn't have it any more, and the compiler rejects any later use, so a hold can't be released twice. `Drop` is Rust's destructor. The compiler calls it exactly once, when a value goes out of scope or is passed to `drop()`, and here it runs on the hold that `release` just consumed too. That's why both take the key out with `Option::take`: whichever runs first finds `Some`, and the other finds `None` and does nothing.

Why two ways? Our first version removed directories in `Drop`, on the theory that owning the hold is the claim, so letting go of it should clean up. `make test-linux` showed us why not. An eBPF test "crashes" Bun by dropping its agent, then starts a new agent that adopts the running workloads. Dropping the agent dropped every hold, and the cleanup removed a cgroup a workload still had, from under the adoption that followed. A Bun that stops or crashes hasn't proved anything about its workloads, so a dropped hold only gives its count back. Only `release`, called once retirement *has* proved the workload's cgroup gone, removes anything. The codebase already worked this way elsewhere: the job runner's namespace lease deliberately has no `Drop` release, because an abandoned runtime still owns its source. The supervisor releases an app's hold when the app's last instance retires, the executor pool when retirement has removed a slot's cgroup, and a fresh job attempt when its container has gone.

When the last hold on a group is released, `release` removes the group's directory, then, if no group in the namespace is still held, the namespace's: children first, with one plain `rmdir` each. A group's leaves belong to the runtime that made them, and a group that still has one stays. So does a namespace with a group some other process made: that's the other process's business. Both steps run under the lock `hold` takes, so a launch either finds the directories gone and makes them again, or keeps them.

There are two exceptions. The `default` namespace's directory stays, because every node has it and it gets the most launches. And a group that still had a leaf when its last hold went (its runtime hadn't finished removing it, say) is remembered and tried again when the namespace's last hold goes.

The agent, the job runner and both executor pools launch into the same namespaces, so they share one registry. That's a `static`:

```rust
static SHARED: LazyLock<Arc<WorkloadGroups>> = LazyLock::new(|| WorkloadGroups::new(CGROUP_ROOT));
```

`LazyLock` builds the value the first time someone touches it, and only once, even if two threads race to be first. Its state sits behind a `std::sync::Mutex` rather than tokio's, because `drop` can't `.await`, and a dropped hold still has to give its count back. Our rules allow that only for short critical sections that never cross an `.await`, and this one is a map update plus a few `rmdir`s on cgroupfs, which is kernel memory, not disk.

One user of a namespace cgroup isn't a workload at all. With eBPF on, the job runner binds a namespace's cgroup inode in the kernel, so its tasks answer to their namespace as a network source (Chapter 17). It records that inode in a journal and keeps the binding after its tasks finish, and at startup Bun refuses a journal whose inode no longer matches the directory. Our first attempt let the binding notice a recreated directory and rebind it. `make test-linux` showed that was the wrong end to fix: a policy-loss test read the binding's inode, and the inode had changed under it between two attempts. The startup check would have failed the same way on a real node. So a binding now takes `hold_namespace`, a hold on the namespace with no group, and keeps it for as long as the binding exists. Its executor groups still go when their last attempt does, but a bound job namespace keeps its directory, as it always has.

The tests live in three places. `src/grill/workload_groups.rs` uses a temporary directory as a stand-in hierarchy, where a plain file inside a directory makes `rmdir` fail the way a process does in a real cgroup. Its tests check that the last hold removes the namespace, that another app's hold keeps it, that a launch which has taken its hold but not yet made its directory keeps it, that a leaf the runtime still has keeps its group, that a dropped hold removes nothing, and that a name like `..` is never touched. `src/bun/supervisor.rs` drives the same rules through deploys and retirements. On Linux, the `runc_catalogue_*` tests in `tests/relish_test_catalogue.rs` run real `relish test` groups and fail if any of the run's namespace cgroups is still there afterwards.

## Generating OCI specs

The Open Container Initiative (OCI) runtime specification is a JSON document that tells runc exactly how to create a container: what filesystem to use, what processes to run, what namespaces to create, what resource limits to apply. Containerd passes this spec to runc, and runc does the rest.

We define our own Rust types for the spec rather than importing an external crate:

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciSpec {
    pub root: OciRoot,
    pub process: OciProcess,
    pub mounts: Vec<OciMount>,
    pub linux: OciLinux,
}
```

Why not use an existing OCI spec crate? We only need a subset of the full spec. Defining our own types means we control exactly which derives they have, what methods are available, and how they serialise. An external crate might not derive `PartialEq` (needed for tests), or might pull in dependencies we don't want.

The `OciMount` type shows a serde trick we haven't seen:

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciMount {
    pub destination: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<PathBuf>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub mount_type: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}
```

`#[serde(rename = "type")]` maps the Rust field name `mount_type` to `"type"` in JSON. We can't name the field `type` because it's a reserved keyword in Rust: you'd use it to define a type alias or trait object. So we pick a Rust-friendly name and tell serde to use the JSON-friendly name on the wire. Every language with JSON serialisation has the same problem. In Go, you'd use a struct tag:

```go
type OciMount struct {
    Destination string  `json:"destination"`
    Source      *string `json:"source,omitempty"`
    MountType   *string `json:"type,omitempty"`
    Options     []string `json:"options,omitempty"`
}
```

In Python with Pydantic or dataclasses, you'd use `Field(alias="type")`:

```python
from pydantic import BaseModel, Field

class OciMount(BaseModel):
    destination: str
    source: str | None = None
    mount_type: str | None = Field(None, alias="type")
    options: list[str] = []
```

The Rust version is more verbose than Go's struct tags, but more flexible. `skip_serializing_if` lets you control exactly when a field is omitted, rather than relying on Go's all-or-nothing `omitempty` (which, by the way, treats `0` and `false` as empty too, a footgun if you actually want to serialise a zero value).

`#[serde(skip_serializing_if = "Option::is_none")]` omits the field from JSON output when it's `None`. Without it, you'd get `"source": null` in the JSON. The OCI spec doesn't expect null fields: it expects them to be absent entirely. `skip_serializing_if` takes a function name (as a string) that returns `bool`. For `Vec`, we use `"Vec::is_empty"` to skip empty arrays. You can pass any function here (including your own custom ones), which is something neither Go's `omitempty` nor Python's `exclude_none` can do without extra work.

The `generate_oci_spec` function builds the spec from our `AppSpec`:

```rust
pub fn generate_oci_spec(
    app_name: &str,
    namespace: &str,
    spec: &AppSpec,
    host_port: Option<u16>,
    cgroup_path: &str,
) -> OciSpec { ... }
```

It iterates the environment variables, building `"KEY=VALUE"` strings:

```rust
for (key, value) in &spec.env {
    match value {
        EnvValue::Plain(v) => env.push(format!("{key}={v}")),
        EnvValue::Encrypted(v) => env.push(format!("{key}={v}")),
    }
}
```

`for (key, value) in &spec.env` iterates over the `BTreeMap` by reference. The `&` is important: without it, Rust would try to *move* the map out of `spec`, taking ownership. Since we're borrowing `spec` (the function takes `&AppSpec`, not `AppSpec`), we can only borrow its contents. In Go, `range` over a map copies the key and value: there's no distinction. In Rust, you choose between borrowing (`&`), mutable borrowing (`&mut`), and consuming (no `&`). Most of the time you want borrowing.

You might notice that encrypted values are passed through as the literal `ENC[AGE:...]` string. That's intentional. The decryption infrastructure (Sesame PKI) doesn't exist yet. That's Phase 4. Rather than stubbing it out or adding a no-op decrypt function, we pass the encrypted blob through and leave a `// TODO(Phase 4)` comment. The container will see the encrypted string as its environment variable. That's not useful, but it's honest, and it compiles, tests, and ships.

Inline config files need somewhere on the host to live, because runc can only bind-mount a file that exists. The first version wrote each one to `.config/<namespace>/<app>/<basename>`, and that path had two bugs, both found in the 0.2.1 audit (#701). `/etc/a/config.yaml` and `/etc/b/config.yaml` share a basename, so both mounts got whichever was written last. And every instance of the app shared the file, so a rollout rewrote it under the old instances while they were still serving: they saw the new config before the new version had passed a single health check. Now the copy lives under the instance and a hash of its container path:

```rust
let digest = sha2::Sha256::digest(cf.path.as_os_str().as_encoded_bytes());
let host_path = inline_config_dir(base, namespace, app_name, instance_id)
    .join(hex::encode(&digest[..8]));
```

A hash rather than the path itself keeps the file name flat and safe however deep or strange the container path is. The directory is removed with the instance, alongside its identity directory.

## Designing for what doesn't exist yet

Grill depends on systems we haven't built. The image registry (Pickle, Phase 5) stores and distributes container images. The eBPF service discovery (Onion, Phase 3) routes traffic to healthy containers. The PKI system (Sesame, Phase 4) decrypts secrets and issues workload identity certificates. None of these exist.

We handle this with traits. A trait in Rust is like an interface in Go, but with one important difference: you implement it explicitly.

```rust
pub trait Grill: Send + Sync {
    fn create(
        &self,
        instance: &InstanceId,
        spec: &OciSpec,
    ) -> impl std::future::Future<Output = Result<(), GrillError>> + Send;

    fn start(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<(), GrillError>> + Send;

    // ... stop, kill, state
}
```

In Go, any type with the right methods automatically satisfies an interface. In Rust, you write `impl Grill for ContainerdGrill { ... }` and the compiler verifies that you've implemented every method. This is more verbose, but it means you can't accidentally satisfy a trait: it's always intentional.

The trait methods return `impl Future<Output = Result<(), GrillError>> + Send`. Let's break that down. `impl Future<Output = ...>` is Rust 2024's way of writing async methods in traits. Earlier editions needed a separate `async-trait` crate to do this. `Result<(), GrillError>` means the method either succeeds (returning nothing, `()`) or fails with a `GrillError`. And `+ Send` means the future can be moved between threads. Tokio is a multi-threaded runtime: it might start running your future on one thread and resume it on another. `Send` is a *marker trait* that tells the compiler "this is safe to send to another thread." If your future holds a reference to something that isn't thread-safe (like an `Rc`, which is a non-atomic reference count), the compiler would reject the `+ Send` bound at compile time.

`InstanceId` is a newtype:

```rust
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct InstanceId(pub String);
```

This is a tuple struct with one field: it's just a `String` at runtime, with zero overhead. But the compiler treats `InstanceId` and `String` as different types. If you write a function that takes an `InstanceId` and accidentally pass it a `String`, the compiler rejects it. This is Rust's answer to "stringly-typed" APIs. In Go or Python, you'd pass `string` everywhere and rely on variable names and documentation to keep track of what's what. In Rust, the type system does it for you.

The `GrillError` enum shows another thiserror pattern:

```rust
#[derive(Debug, thiserror::Error)]
pub enum GrillError {
    #[error("invalid state transition: {0}")]
    InvalidTransition(#[from] state::InvalidTransition),

    #[error("port allocation failed: {0}")]
    Port(#[from] PortError),

    // ...
}
```

`#[from]` on a variant generates a `From<InvalidTransition> for GrillError` implementation. This means anywhere you have a `Result<_, InvalidTransition>`, you can use `?` to automatically convert it to `Result<_, GrillError>`. No manual error wrapping, no `map_err` calls. The `?` operator does three things: if the result is `Ok`, unwrap the value and continue; if it's `Err`, convert the error using `From` and return early. It's the Rust equivalent of Go's `if err != nil { return err }`, but in three characters instead of three lines.

With the trait defined, Phase 1's implementation focuses on the parts that don't need a real container runtime: the state machine, port allocator, cgroup computation, and OCI spec generation. Every transition in the state machine is validated. Every edge case in port allocation is covered. Every cgroup parameter is verified against known-correct values. And the OCI spec serialises to valid JSON with the right structure.

When we implement the runc integration (the part that creates real containers), we'll write a struct that implements the `Grill` trait. For testing, we can write a mock that also implements the trait. The business logic that uses Grill (the supervisor, the health checker, the scheduler) won't know or care which implementation it's talking to. That's the point of the trait boundary.

## The process supervisor

The Grill trait tells us *how* to create and stop containers. But who decides *when* to create them, how many to create, and what to do when one dies? That's the job of Bun, the per-node agent. Its central piece is the `WorkloadSupervisor`, which manages the lifecycle of every workload instance running on a single node.

### WorkloadInstance: what the supervisor tracks

Each container (or, eventually, process) running on the node is represented by a `WorkloadInstance`:

```rust
pub struct WorkloadInstance {
    pub id: InstanceId,
    pub app_name: String,
    pub namespace: String,
    pub state: ContainerState,
    pub health_counters: HealthCounters,
    pub restart_count: u32,
    pub last_restart: Option<Instant>,
    pub host_port: Option<u16>,
    pub created_at: Instant,
    pub restart_policy: RestartPolicy,
    pub health_config: Option<HealthCheckConfig>,
    pub is_job: bool,
    pub oci_spec: Option<OciSpec>,
}
```

Two fields at the bottom deserve a note. `is_job` distinguishes run-to-completion tasks from long-running apps. We could have modelled this as an enum (`WorkloadKind::App` vs `WorkloadKind::Job`) instead of a boolean, and for a system with more workload types that would be the right call. For now, a boolean is honest about the two cases we actually have. (That held until 0.2.0. Jobs then moved to their own task-array lifecycle, the supervisor went back to apps only, and `is_job` is gone; see the note under "Deploying a job".)

`oci_spec` stores the OCI spec that was used to create this instance. Why keep it around? Because when an instance fails and gets restarted, the agent needs to call `grill.create()` again with the same spec. Without storing it, we'd need to regenerate it from the original `AppSpec` or `JobSpec`, which means the agent would need to keep the config around and know which spec belongs to which instance. Storing the OCI spec directly is simpler and self-contained.

Every field and the struct itself are marked `pub`, which means they're visible outside the module. In Rust, everything is private by default. If you just wrote `struct WorkloadInstance { state: ContainerState, ... }`, the struct and all its fields would only be accessible within `supervisor.rs`. Other modules in the same crate couldn't even name the type, let alone read its fields. `pub` opens things up one level at a time: `pub` on the struct makes the type visible, but each field is still independently private unless it also has `pub`. You can have a public struct with a mix of public and private fields, which is how you expose some data while keeping internal bookkeeping hidden. In C, everything in a header file is public. In Go, capitalisation controls visibility (exported vs unexported). Rust's approach is more granular: you decide per-item, and the compiler enforces it.

For `WorkloadInstance`, we make everything `pub` because the supervisor's callers (the Bun agent's main loop, tests, and eventually the API layer) need to read and sometimes modify instance state directly. If we wanted to protect certain fields, we'd drop the `pub` and add getter methods instead.

The interesting design choice here is storing `health_config` directly on the instance rather than looking it up from the `HealthChecker`. We'll come back to why in a moment.

### Generic structs with trait bounds

The supervisor needs a container runtime to do its work, but we don't want to hardcode which runtime. Here's how Rust handles that:

```rust
pub struct WorkloadSupervisor<G: Grill> {
    grill: G,
    port_allocator: PortAllocator,
    instances: HashMap<InstanceId, WorkloadInstance>,
    health_checker: HealthChecker,
    app_instances: HashMap<(String, String), Vec<InstanceId>>,
}
```

The `<G: Grill>` syntax means "this struct is generic over any type `G` that implements the `Grill` trait." If you've used Go, you've seen this with interfaces: a struct holds an `interface` field, and at runtime Go uses a fat pointer (interface value = data pointer + vtable pointer) to dispatch method calls. C++ templates work similarly to Rust generics, but without the trait bound: the compiler checks whether the type has the right methods only when you try to use them, leading to notoriously terrible error messages.

Rust takes a different approach. When you write `WorkloadSupervisor<MockGrill>`, the compiler generates a completely separate copy of `WorkloadSupervisor` with `MockGrill` in place of `G`. Every method call on `self.grill` is a direct, statically-dispatched call. No vtable, no pointer indirection, no runtime cost. This process is called *monomorphisation*, and it's why Rust generics have zero overhead compared to writing the code by hand for each concrete type.

The trade-off is compile time: more concrete types means more code to generate. For our use case (one real implementation plus one mock), that's negligible.

### The secondary index pattern

Look at the `app_instances` field: `HashMap<(String, String), Vec<InstanceId>>`. This maps `(app_name, namespace)` tuples to the list of instance IDs belonging to that app. Why maintain this separately from `instances`?

Because `instances` is keyed by `InstanceId`. If you want to stop all instances of an app called "web" in namespace "prod", you'd have to iterate every instance in the map and check whether its `app_name` and `namespace` match. That's O(n) in the total number of instances on the node.

With the secondary index, it's O(1) to find the right instance IDs, then O(k) to look up each one, where k is the number of replicas for that specific app. At 500 apps with 3 replicas each, that's the difference between scanning 1,500 entries and looking up 3.

In Go you'd probably reach for the same pattern, but the compiler wouldn't force you to think about it. Rust's ownership model makes you explicitly decide how to structure your data, because you can't just iterate a map while mutating entries you find along the way. The borrow checker catches that: you can't hold an immutable iterator over `instances` and simultaneously get a mutable reference to modify an instance. The secondary index is the clean solution.

### Deploying an app

Here's the core of `deploy_app`, showing how the supervisor creates instances:

```rust
pub async fn deploy_app(
    &mut self,
    app_name: &str,
    namespace: &str,
    spec: &AppSpec,
    now: Instant,
) -> Result<Vec<InstanceId>, BunError> {
    let replica_count = match spec.replicas {
        Replicas::Fixed(n) => n,
        Replicas::DaemonSet => 1,
    };

    let mut instance_ids = Vec::with_capacity(replica_count as usize);

    for i in 0..replica_count {
        let instance_id = InstanceId(format!("{app_name}-{i}"));

        let host_port = if spec.port.is_some() {
            Some(self.port_allocator.allocate().await?)
        } else {
            None
        };

        // ... create WorkloadInstance, register health checks ...

        self.instances.insert(instance_id.clone(), instance);
        instance_ids.push(instance_id);
    }

    self.app_instances.insert(
        (app_name.to_string(), namespace.to_string()),
        instance_ids.clone(),
    );

    Ok(instance_ids)
}
```

Look at the first parameter: `&mut self`. In Rust, methods receive `self` in one of three ways, and the choice tells the compiler (and anyone reading the code) what the method is allowed to do:

- `&self` borrows the struct immutably. You can read fields but not change them. Multiple `&self` borrows can exist at the same time, because read-only access is always safe to share. This is the default for "getter" methods.
- `&mut self` borrows the struct mutably. You can read *and* write fields, but the compiler guarantees you're the only one with access. No other reference to the struct can exist while you hold a `&mut`. This is what `deploy_app` needs, because it modifies `self.instances` and `self.app_instances`.
- `self` (no `&`) takes ownership of the struct entirely. The caller gives up the value and can't use it afterwards. This is rare for methods on long-lived types. You'd use it for a `into_parts()` method that dismantles a struct and returns its pieces.

In C, there's no distinction: you get a pointer, and it's up to you not to mess things up. In Go, methods on pointer receivers (`*T`) can mutate freely, and the compiler won't stop two goroutines from doing it simultaneously. Rust's borrow checker enforces the rule at compile time: if `deploy_app` holds `&mut self`, nothing else can read or write the supervisor until `deploy_app` returns. Data races are structurally impossible.

The other parameters show the read-only side: `app_name: &str` and `spec: &AppSpec` are immutable borrows. The function reads them but doesn't need to own or modify them.

A few more things to notice. The `?` operator after `self.port_allocator.allocate().await?` does double duty: it awaits the future (`.await`), then propagates the error if the allocation failed (`?`). If the port range is exhausted, `allocate()` returns a `PortError`, and the `?` converts it to a `BunError::Port` automatically (via the `#[from]` attribute on the error enum) and returns early.

`Vec::with_capacity(replica_count as usize)` pre-allocates the right amount of memory. Without it, the `Vec` would start empty and double its allocation each time it runs out of space. For small replica counts this doesn't matter. It's a habit worth building: if you know the final size, tell the allocator.

And notice the last line of the function: `Ok(instance_ids)` with no `return` keyword and no semicolon. In Rust, every block (function body, `if` branch, `match` arm) is an expression that evaluates to its last line, as long as that line doesn't end with a semicolon. Adding a semicolon turns an expression into a statement, which evaluates to `()` (Rust's unit type, roughly equivalent to `void`). So `Ok(instance_ids)` is the function's return value, and `Ok(instance_ids);` would be a type error because the function promises to return `Result<Vec<InstanceId>, BunError>`, not `()`.

You can use `return Ok(instance_ids);` explicitly, and you'll see that in early-return situations (the `?` operator is actually shorthand for an early `return Err(...)`). But idiomatic Rust reserves `return` for early exits and uses the implicit expression form for the "happy path" at the end of a function. It takes a day to get used to. After that, explicit `return` at the end of a function starts looking like a code smell.

The same rule applies to `if`/`else`. Look at the `host_port` assignment:

```rust
let host_port = if spec.port.is_some() {
    Some(self.port_allocator.allocate().await?)
} else {
    None
};
```

This isn't special syntax. `if`/`else` is an expression, and each branch evaluates to its last line. The whole thing works like a ternary operator (`condition ? a : b` in C), but it scales to multiple lines without getting unreadable. The semicolon after the closing `};` is there because we're using the `if` expression as a statement (assigning its result to `host_port`).

### Testing with MockGrill

Because `WorkloadSupervisor` is generic over `G: Grill`, testing doesn't require a mocking framework. We define a `MockGrill` in the test module:

```rust
#[derive(Debug, Clone, Default)]
struct MockGrill {
    calls: Arc<Mutex<Vec<(String, InstanceId)>>>,
}

impl Grill for MockGrill {
    async fn create(&self, instance: &InstanceId, _spec: &OciSpec)
        -> Result<(), GrillError>
    {
        self.calls.lock().unwrap()
            .push(("create".to_string(), instance.clone()));
        Ok(())
    }
    // ... same for start, stop, kill, state
}
```

This records every call so tests can assert that the right methods were called with the right arguments. The `Arc<Mutex<Vec<...>>>` is a common test pattern in Rust: `Arc` (atomic reference count) lets multiple references exist, `Mutex` makes it safe to mutate from any of them. We use `std::sync::Mutex` here, not `tokio::sync::Mutex`, because in tests we're calling `.unwrap()` anyway and the lock is never held across an `.await` point.

Then in tests:

```rust
fn test_supervisor() -> WorkloadSupervisor<MockGrill> {
    let grill = MockGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    WorkloadSupervisor::new(grill, port_allocator)
}
```

The compiler generates a `WorkloadSupervisor<MockGrill>` that calls `MockGrill` methods directly. In production, we'll create a `WorkloadSupervisor<ContainerdGrill>` that calls the real runtime. Same code, different concrete type, zero runtime overhead.

### Deploying a job

> **Later replaced.** This section and "Monitoring jobs" below describe the job path Phase 1 built, and it no longer exists. `deploy_job`, `is_job` and `check_jobs` were removed in 0.2.0, when every job (a TOML `[job.*]`, a cron fire, a `run_before` hook) became a one-task array on the leader-driven task-array lifecycle. A TOML job now gets four attempts by default, and a hook one attempt with a 600 s deadline (`JobDefinition::from_spec` in `src/meat/job.rs`). Chapter 17, "A Million Jobs", tells that story. We've kept the original here because the reasoning (no port, no health check, a bounded retry budget) still holds; only the machinery changed.

Apps run forever (or until someone stops them). Jobs run to completion. A database migration, a batch data export, a cleanup script. You start it, it does its thing, it exits. If it fails, you retry a few times. If it keeps failing, you give up.

The supervisor handles both, but the differences show up in the deploy method:

```rust
pub async fn deploy_job(
    &mut self,
    job_name: &str,
    namespace: &str,
    _spec: &JobSpec,
    now: Instant,
) -> Result<Vec<InstanceId>, BunError> {
    let instance_id = InstanceId(format!("{job_name}-0"));

    let instance = WorkloadInstance {
        id: instance_id.clone(),
        app_name: job_name.to_string(),
        namespace: namespace.to_string(),
        state: ContainerState::Pending,
        health_counters: HealthCounters::new(),
        restart_count: 0,
        last_restart: None,
        host_port: None,
        created_at: now,
        restart_policy: RestartPolicy::for_job(3),
        health_config: None,
        is_job: true,
        oci_spec: None,
    };

    self.instances.insert(instance_id.clone(), instance);
    // ...
    Ok(vec![instance_id])
}
```

Compare this to `deploy_app`. Three things are different. First, no port allocation. Jobs don't listen for connections, so `host_port` is always `None`. Second, no health check config. There's nothing to probe because the process will exit on its own. Third, the restart policy uses `RestartPolicy::for_job(3)` instead of the app's infinite-restart default. A job gets 3 retry attempts. After that, it's marked Failed and stays there. Nobody wants a broken migration retrying forever.

The `_spec` parameter has a leading underscore. That's Rust telling you the parameter is intentionally unused. Without the underscore, the compiler warns about unused variables. The underscore prefix suppresses the warning while keeping the parameter in the signature for forward compatibility. We'll use the spec in later phases when jobs need environment variables, resource limits, and secrets.

### The `command` field

Both apps and jobs have an optional `command` field in their TOML config. What it means depends on what the app runs. An app runs either a host binary or an image:

```toml
[app.web]
exec = "target/debug/testapp"
command = ["--mode", "healthy", "--port", "8080"]
port = 8080

[app.api]
image = "ghcr.io/example/api:1.4.2"
command = ["/app/server", "--port", "8080"]
```

For an `exec` app, `command` holds the binary's arguments. For an image app, it overrides the image's `ENTRYPOINT`, the way Kubernetes's `command` field does. The `image` field tells a real container runtime (runc, Apple Container) which root filesystem to use. ProcessGrill doesn't pull images. It spawns OS processes, so it runs `exec` and `script` apps and nothing else.

It didn't always. In the early iterations we wanted to demo apps before any container runtime was wired up, so ProcessGrill quietly ran an image app's `command` on the host, and `sleep 86400` when there was no command. The examples spelt the image `proc-grill:image-ignored` to make the trick visible. It was handy, and it lied: an app showed as running while its image never ran, and its `command` ran as a host process that no `[process_workloads]` allowlist had approved. In 0.2.1 we took it out (#914). ProcessGrill now refuses an image app before it launches anything:

```text
instance default__web-0 cannot launch: needs a container runtime to run image nginx:1.27, and this node's runtime is process
```

A spec with no command at all gets `no command to run` instead of a `sleep`. The examples that relied on the trick became `exec` apps: `examples/phase-1/proc-*` run `target/debug/testapp` as a host binary, and `examples/node/process-runtime.toml` is the node config that allows it.

### The TestApp binary

To make examples and demos meaningful, we ship a configurable test HTTP server:

```sh
cargo run --bin testapp -- --mode healthy --port 8080
cargo run --bin testapp -- --mode unhealthy-after --count 5 --port 8080
cargo run --bin testapp -- --mode slow --delay 3000 --port 8080
```

It serves `/healthz` with configurable behaviour: always healthy, healthy for N requests then unhealthy, slow responses, or total hang. The example configs run it as an `exec` app, so when you `relish apply examples/phase-1/proc-minimal-app.toml` against a Bun started with `--runtime process --config examples/node/process-runtime.toml`, you get real health checks against a real HTTP server. No containers needed.

## Health checking: priority queues and state transitions

A health check answers a simple question: is this container still working? The answer drives the state machine: if a container in `HealthWait` passes enough consecutive checks, it transitions to `Running`. If a `Running` container fails enough consecutive checks, it goes to `Unhealthy`. And if an `Unhealthy` container starts passing again, it recovers back to `Running`.

Since 0.4.0 the three states have plain names in what users see: `HealthWait` is *starting*, `Running` is *ready* and `Unhealthy` is *not ready*. Not ready means "no traffic", not "about to be killed"; "Withdraw early, restart late" below explains why that distinction took us until 0.4.0 to make.

The tricky part isn't the logic. It's the scheduling.

### Separating scheduling from probing

You could run a health check loop for each container: `loop { sleep(interval); probe(); }`. With 500 containers, that's 500 concurrent loops. It works, but it's wasteful. Most of the time they're just sleeping.

Instead, we use a priority queue. Every health check is an entry with a deadline. The supervisor asks the queue: "what's the next check I need to run, and when?" Then it sleeps until that deadline, runs the check, and schedules the next one. One loop, one sleep, handles all containers.

This separation also makes testing much cleaner. The scheduling logic (when to check) is pure data structure manipulation. The probing logic (HTTP requests) involves network I/O. We can test the first exhaustively without touching a network socket.

### The priority queue

Rust's standard library provides `BinaryHeap`, a max-heap. We want a min-heap (earliest deadline first), so we wrap entries in `Reverse`:

```rust
pub struct HealthChecker {
    heap: BinaryHeap<Reverse<HealthCheckEntry>>,
    configs: HashMap<InstanceId, HealthCheckConfig>,
}
```

The `HealthCheckEntry` carries a deadline and an instance ID:

```rust
#[derive(Debug, Clone, Eq, PartialEq)]
struct HealthCheckEntry {
    deadline: Instant,
    instance_id: InstanceId,
}
```

To put something in a `BinaryHeap`, it needs to implement `Ord`. And `Ord` requires `PartialOrd`. This is where Rust differs from most languages.

In Python, you can compare anything to anything. In Go, comparison operators work on comparable types, and if they don't, you pass a `less` function. In Rust, comparison is split into two traits:

- `PartialOrd` means "these values can *sometimes* be compared." Not every pair of values has a defined ordering. The classic example is `f64`: `NaN` is not less than, equal to, or greater than any other value, including itself.
- `Ord` means "these values have a *total* ordering." Every pair can be compared, and the result is always `Less`, `Equal`, or `Greater`.

`BinaryHeap` requires `Ord` because it needs total ordering to maintain the heap invariant. If two entries couldn't be compared, the heap would break. We implement `Ord` on `HealthCheckEntry` by comparing deadlines:

```rust
impl Ord for HealthCheckEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.deadline.cmp(&other.deadline)
    }
}

impl PartialOrd for HealthCheckEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
```

The `PartialOrd` implementation just delegates to `Ord` and wraps the result in `Some`. This is the standard boilerplate when you have a total ordering. It looks redundant, but it exists because Rust won't let you accidentally claim total ordering for a type that doesn't have it (like one containing `f64` fields).

Then `Reverse<HealthCheckEntry>` flips the ordering, turning the max-heap into a min-heap. `Reverse` is just a wrapper in `std::cmp` that reverses the `Ord` implementation. No custom comparator functions, no separate `MinHeap` type.

### Lazy deletion

When an instance is unregistered (say, because it was stopped), we don't scan the heap to remove its entry. That would be O(n). Instead, `unregister` only removes the instance from the `configs` HashMap:

```rust
pub fn unregister(&mut self, instance_id: &InstanceId) {
    self.configs.remove(instance_id);
}
```

When `pop_due` encounters a stale entry (one whose `instance_id` isn't in `configs`), it skips it:

```rust
pub fn pop_due(&mut self, now: Instant) -> Option<(InstanceId, HealthCheckConfig)> {
    while let Some(Reverse(entry)) = self.heap.peek() {
        if entry.deadline > now {
            return None;
        }
        let Reverse(entry) = self.heap.pop().unwrap();
        if let Some(config) = self.configs.get(&entry.instance_id) {
            return Some((entry.instance_id, config.clone()));
        }
    }
    None
}
```

This is called lazy deletion. The stale entries sit in the heap until they naturally rise to the top, at which point they're discarded. It's a well-known trick in priority queue implementations. The trade-off is memory: stale entries take up space until they're popped. For our scale (hundreds of containers, not millions), this is fine.

There's a flip side. `pop_due` takes an instance's only entry off the heap, and nothing puts one back until someone calls `schedule_next`. So every path that pops a check has to reschedule it, including the boring ones. We learnt that while recording the homepage tour: a probe was in flight when `relish fault kill` killed its frontend, the answer came back to an instance that was now restarting, and the agent threw the answer away without rescheduling. The restart reuses the same registration, so the new process sat in `health-wait` forever, perfectly healthy and never asked. The fix is one call: a probe that lands on an instance in the wrong state still books the next one. The test, `a_probe_that_lands_after_a_kill_keeps_the_restarted_instance_probed`, pops the check, marks the instance as restarting, delivers the late result and asserts the check is back on the heap.

### Explicit time injection

Every method on `HealthChecker` that deals with time takes a `now: Instant` parameter instead of calling `Instant::now()` internally:

```rust
pub fn register(&mut self, instance_id: InstanceId, config: HealthCheckConfig, now: Instant) {
    let deadline = deadline_after(now, config.initial_delay);
    // ...
}
```

This makes tests completely deterministic. You create an `Instant`, advance it by known amounts, and assert on the results. No flaky tests from timing races. No need for time-mocking libraries. Just pass the time you want.

This is a general pattern worth adopting for any code that depends on the clock: make time a parameter, not a hidden dependency.

Why `deadline_after` and not plain `now + config.initial_delay`? Because `Instant + Duration` panics when the sum doesn't fit in the clock. In C that would be silent wraparound; Rust's standard library chooses a loud failure instead. Rust gives you the quiet version too, `checked_add`, which returns an `Option<Instant>`: `None` means overflow, and you decide what happens. A review found that `initial_delay = 9223372036854775807` sailed through validation and then took the whole agent loop down on the first `register`. Now validation refuses any `interval` or `initial_delay` over a day, and `deadline_after` cuts the delay to that day and uses `checked_add`, so even a config that skipped validation can't panic the loop.

The same audit found three more `now + timeout` sums a few hops away: the deploy's health wait (`health_timeout`), the proxy's drain deadline (`drain_timeout`) and the stop grace that falls back to the drain timeout ([#2378](https://github.com/reliaburger/reliaburger/issues/2378)). Validation now caps the first at a day and the second at an hour, and the sums themselves became checked too ([#2527](https://github.com/reliaburger/reliaburger/issues/2527)):

```rust
let now = std::time::Instant::now();
let deadline = now
    .checked_add(wait)
    .or_else(|| now.checked_add(HEALTH_WAIT_FALLBACK))
    .unwrap_or(now);
```

`Option::or_else` runs its closure only when the option is `None`, so the fallback, the longest wait config accepts, is computed only on overflow. Each site has a test that passes `Duration::MAX` straight in, past validation, and expects no panic.

### evaluate_result: a pure function

The function that decides state transitions is deliberately stateless:

```rust
pub fn evaluate_result(
    status: HealthStatus,
    counters: &HealthCounters,
    current_state: ContainerState,
    config: &HealthCheckConfig,
    now: Instant,
) -> Option<ContainerState> {
    match (current_state, status.is_healthy()) {
        (ContainerState::HealthWait, true)
            if counters.consecutive_healthy >= config.threshold_healthy =>
        {
            Some(ContainerState::Running)
        }
        (ContainerState::HealthWait, _) if startup_expired(counters, config, now) => {
            Some(ContainerState::Stopping)
        }
        (ContainerState::Running, false)
            if counters.consecutive_unhealthy >= config.threshold_unhealthy =>
        {
            Some(ContainerState::Unhealthy)
        }
        (ContainerState::Unhealthy, true)
            if counters.consecutive_healthy >= config.threshold_healthy =>
        {
            Some(ContainerState::Running)
        }
        _ => None,
    }
}
```

It takes all its inputs as parameters, does a `match`, and returns `Option<ContainerState>`. `Some(new_state)` means "transition to this state." `None` means "no change." The caller decides what to do with the result.

The `match` uses Rust's pattern matching with guards (the `if` clauses). The tuple pattern `(current_state, status.is_healthy())` lets us branch on both values simultaneously. The `_` arm catches everything else: states where health check results don't drive transitions (`Pending`, `Preparing`, `Stopping`, etc.). In the second arm, `_` sits *inside* the tuple: a starting instance whose window has run out is given up whether this probe passed or not, unless the first arm already made it ready. Arms are tried top to bottom, so their order is part of the logic.

`now` is a parameter, like everywhere else in this module, so a test can ask "what happens 299 seconds in?" without waiting 299 seconds. `startup_expired` is a one-line helper:

```rust
pub fn startup_expired(counters: &HealthCounters, config: &HealthCheckConfig, now: Instant) -> bool {
    counters
        .starting_since
        .is_some_and(|since| now.saturating_duration_since(since) >= config.startup_timeout)
}
```

`saturating_duration_since` is the forgiving cousin of `now - since`: if `since` is somehow later than `now`, it returns zero instead of panicking. `Option::is_some_and` runs its closure on the value inside a `Some`, and is `false` for a `None`.

Making this a free function rather than a method on `HealthChecker` or `WorkloadInstance` is a deliberate choice. It has no hidden state, no side effects, and it's trivially testable. You can write a dozen test cases for it without setting up a supervisor, a mock runtime, or an instance. In fact we wrote them as a table: `evaluate_result_follows_the_lifecycle_table` in `src/bun/health.rs` lists every (state, probe, counters, elapsed time) combination that matters, the state it must lead to, and a few words on why, and loops over them. When a row fails, the message names the row.

### Dying before the first healthy probe

The second arm is the startup window. A new instance that hasn't passed its check when its `startup_timeout` (300 seconds by default) runs out is given up, so it doesn't sit in `HealthWait` for ever. Until 0.4.0 the window was a count, 60 failed probes in a row (`STARTUP_FAILURE_LIMIT`), and the rest of this section tells that version's story; "The window is a time, not a count" below says why it changed. It used to go straight to `Failed`, and a comment said `Failed` "flows into the restart path". It didn't. `maybe_restart` only restarts from `Unhealthy` or `Stopped`, so a `Failed` instance stayed `Failed`, and nothing recorded why. A review in November 2026 traced two ways that hurt (#1999).

The first was a crash during startup, the classic crash loop. The agent notices an app's process exiting with a *state sweep*: every tick it asks the runtime for the state of each instance and routes an exit through `observe_app_exit`, which stops the instance and restarts it with backoff. But the sweep only asked about `Running` instances. A health-checked app is in `HealthWait` until its first passing probe, so an app that died on startup was never asked about. Its probes were refused for ten minutes, then it went `Failed` with no `restart` event, so `relish wtf` never saw the crash loop. In a cluster the leader eventually noticed the missing replica and redeployed it, ten minutes late and with no record of why.

The second was a process that stays up but never answers its probe, because the `path` or `port` is wrong. It went `Failed` with its process still running. Anything that reads `Failed` as "not running" is then wrong about it: a volume snapshot restore checks for running instances that way, and would swap the volume under a live writer.

The fix has two halves. The sweep now asks about every instance whose exit it watches, through one small function in `src/bun/agent/state_sweep.rs`:

```rust
pub(super) fn watches_exit(state: ContainerState) -> bool {
    matches!(
        state,
        ContainerState::HealthWait | ContainerState::Running | ContainerState::Unhealthy
    )
}
```

(`Unhealthy` joined the list in 0.4.0, when a not-ready instance stopped being restarted at once and could stay up long enough to crash.)

`matches!` is a macro from the standard library that returns `true` when its first argument fits the pattern, here either of two variants. The planner uses it to choose which instances to read, and the loop uses it again when the answer comes back, because the instance may have moved on while the read was in flight. Keeping both checks in one function means they can't disagree.

The other half is the grace itself. It now returns `Stopping`, not `Failed`, and `process_health_result` marks the instance `retry_pending` with the cause `RestartCause::NeverHealthy`. That's the same cleanup path a failed restart takes: the agent kills the process off the loop and confirms it's gone, then calls `maybe_restart`. There, a `Stopped` instance whose cause is `NeverHealthy` goes to `Failed` instead of `Pending`. It isn't restarted, because the same probe would fail the same way, and the agent records a `restart.never_healthy` decision with the probe and the failures in a row, so `relish agent explain` can say what happened.

"The same probe would fail the same way" has one exception, and an upgrade walk found it ([#2756](https://github.com/reliaburger/reliaburger/issues/2756)). On a cluster, an app that waits for its workload certificate before it opens its health port can't pass a probe until the leader signs, and a leader in the middle of a restart doesn't. So when the grace runs out on an instance that still has no identity, the agent names the cause `RestartCause::IdentityMissing` instead, and the instance is restarted under its policy. Chapter 10 tells that story.

Adding a variant to `RestartCause` had a cost we could see straight away: `retry_restart` matches on the cause to name the rule it records, and Rust's `match` must cover every variant, so the code stopped compiling until we said what a `NeverHealthy` restart means. It means nothing, since `maybe_restart` never restarts one, and the arm says so and returns. In C or Go a new enum value falls through a `switch` silently; here the compiler made us decide.

Review of the fix found one more way to leave something running. A sidecar restarts on its own when it crashes, in a task off the loop, and `HealthWait` counts as a state whose sidecars should run. If the grace ran out while a sidecar's restart was in flight, the cleanup killed the sidecars it knew about, and then the restart task finished and started its sidecar again, beside an instance now `Failed`. `observe_app_exit` already cancels those restarts; the cleanup path didn't. Now `begin_restart_cleanup` cancels them too, and a cancelled restart kills whatever it started. `a_sidecar_restarting_when_its_instance_is_given_up_does_not_survive` in `src/bun/agent/tests/sidecars.rs` slows the restart's create down so it lands after the cleanup, and checks that the proxy's last operation is a kill.

Two agent tests pin the main fix, in `src/bun/agent/tests/restart_ownership.rs`. `an_exit_before_the_first_healthy_probe_restarts_and_is_recorded` deploys a health-checked app, makes the mock runtime report its process gone while it's still in `HealthWait`, and checks that one sweep restarts it and records `restart.process_exited`. `a_never_healthy_instance_is_stopped_before_it_is_failed` feeds refused probes until the grace runs out, and checks that the instance goes to `Stopping`, the runtime gets a kill, and only then is the instance `Failed`, with no restart and one `restart.never_healthy` decision.

### The window is a time, not a count

Counting probes looked simple, but nobody could tell from the config how long an app got to start. The next probe is scheduled `interval` after the last one *finishes*, so 60 probes took 60 × (interval + however long each probe took). At the defaults that was about 10 minutes when the port refused at once and 15 when each probe hung to its 5-second timeout. At `interval = 2` it was 3 minutes, which is what the laptop's process-runtime lane saw. And an app that needed 20 minutes, a database replaying a big log or a model loading its weights, could only get them by slowing every probe down.

So the window is now `startup_timeout`, in seconds, and the clock is an `Instant` the instance carries. `HealthCounters` grew two fields:

```rust
pub struct HealthCounters {
    pub consecutive_healthy: u32,
    pub consecutive_unhealthy: u32,
    pub starting_since: Option<Instant>,
    pub not_ready_since: Option<Instant>,
}
```

`starting_since` is set by `start_startup(now)` at each place an instance enters `HealthWait`: a fresh launch, a restart, an adoption after Bun restarts, and a workload identity landing late (#2756), which gives the app a fresh window to open its port. In case some future path forgets, `process_health_result` starts the clock itself on the first probe it sees with `Option::get_or_insert(now)`, which fills a `None` and leaves a `Some` alone. `the_startup_window_is_a_time_whatever_the_interval` checks that the window ends at 300 seconds at intervals of 1, 2, 10 and 30.

Review of the change found a way round the window. A probe the node can't run at all (a bad request, or an exec check that slipped past admission) is a `ProbeError`, which is never the app's fault, so it isn't counted as a failure. But the result was thrown away before anything looked at the clock, so an instance whose probe could never run sat starting for ever. Now `process_probe_error` records the error and moves the clocks without counting it: a starting instance is still given up when its window runs out, with the error in the decision's `probe_error` evidence, and a not-ready one stays due its restart. A ready instance isn't withdrawn over the node's own problem. `startup_expired` is shared by both paths, so they can't disagree about when the window ends. `a_starting_instance_whose_probe_cannot_run_is_given_up_at_its_startup_timeout` is the test.

Why not a timer that fires at the deadline? Because the decision is made where the probe results arrive, and a probe arrives at least every `interval + timeout`. The window can end up to one probe late, which a proptest pins (below), and in exchange there's no second clock to keep in step with the first.

The issue's first acceptance line is the one the window exists for: a slow starter isn't killed inside its allowance and gets no traffic before it's ready. Unit tests check the decisions; whether three nodes agree on the routing while it happens is a cluster question, so `a_rollout_whose_port_opens_after_twenty_seconds_serves_throughout_and_stays` in `tests/cluster_failover.rs` (`make test-cluster`) asks it. A one-replica app rolls from v1 to a v2 whose `tcp` check port the test opens only 20 seconds into the rollout, with `max_unavailable = 0`. For those 20 seconds every node must route to v1 alone, and v2's instance must stay the same instance, never ready and never restarted. Once the port opens, every node must move to v2 with no sample lacking a healthy backend, and five seconds later v2 must still be the one serving, ready and unrestarted, so the deploy wasn't rolled back. A replacement is the deploy worker's until it's ready, so what it waits for is the deploy's bound (`health_timeout`, else `startup_timeout`), and the test proves it holds: cut `health_timeout` to 15 seconds and the deploy gives v2 up and rolls back, and the test fails. The check port is a listener the test holds, not the app's own port: the in-process cluster runs image apps as host processes on one machine, so v1 and v2 couldn't both bind the app's port.

### Withdraw early, restart late

Before 0.4.0, one probe result did two jobs. `threshold_unhealthy` failures made an instance `Unhealthy`, its backend was withdrawn from the service map, and as soon as the withdrawal was published the agent restarted it. "Stop sending it traffic" and "kill it" happened in the same moment.

That's the well-known way to turn a slow afternoon into an outage. An app overloaded for 30 seconds fails three probes, so it's withdrawn and restarted. Its load moves to the other replicas, which are now more overloaded, fail their probes, and are restarted in turn. A database blip does the same to every replica at once, and a restart can't fix a database. Kubernetes users meet this through liveness probes that check a dependency, and it's common enough that the [Kubernetes docs warn about it](https://kubernetes.io/docs/concepts/configuration/liveness-readiness-startup-probes/).

Kubernetes answers with three probes, each a full definition. We kept one check and gave it three decisions (#634). Readiness is the check itself: `threshold_unhealthy` failures withdraw the instance, `threshold_healthy` passes put it back. Restart is derived from readiness: only an instance that has been not ready and failing for `restart_after` seconds (60 by default) is restarted. Withdrawing is cheap and undoes itself; restarting throws away caches and in-flight work. So we do the cheap one early and the expensive one late. [Nomad's `check_restart`](https://developer.hashicorp.com/nomad/docs/job-specification/check_restart) has the same shape: one service check, plus a grace before it restarts.

The restart decision is a second pure function next to `evaluate_result`:

```rust
pub fn restart_due(
    state: ContainerState,
    counters: &HealthCounters,
    config: &HealthCheckConfig,
    now: Instant,
) -> bool {
    let Some(restart_after) = config.restart_after else {
        return false;
    };
    state == ContainerState::Unhealthy
        && counters
            .not_ready_since
            .is_some_and(|since| now.saturating_duration_since(since) >= restart_after)
}
```

`let ... else` is Rust's guard clause for patterns: if `config.restart_after` isn't a `Some`, the `else` block runs, and it must leave the function (`return`, `break` or a panic), so the compiler knows `restart_after` is bound in everything after it. `restart_after` is an `Option<Duration>` because `restart = false` in the app file means "withdraw, never restart", and a `None` says that better than a sentinel like a zero or a day.

Why isn't the restart another arm of `evaluate_result`? Because the agent asks the two questions at different moments. A withdrawal has to be published, journalled and installed, before the instance may be restarted (#1255), and that publication can finish in a later turn, off the loop. So `complete_health_probe` evaluates the transition, publishes the withdrawal, and only then asks `restart_due`; `finish_health_publication` asks it again when a slow journal write finally lands. One question per moment.

`not_ready_since` starts when the instance is withdrawn, and only a return to ready, `threshold_healthy` passes in a row, stops it. That's `advance_clocks`, which runs after every result. Our first version cleared the clock on any pass, even one short of making the instance ready, so "not ready for a minute" meant a minute of *unbroken* failure. Review found the hole in that: a hung app whose probe happens to pass once a minute would never be restarted, where before #634 it was. The maintainer decided on 13 December 2026 that the clock resets only on a return to ready. With `threshold_healthy = 1` a single pass *is* a return to ready, so an app that flaps that way is withdrawn and returned and never restarted, and that's intended: it's serving between failures. `a_hung_app_that_passes_now_and_then_is_still_restarted` and `a_return_to_ready_resets_the_restart_clock` in `src/bun/health.rs` pin the two cases.

What do we lose? An app that deadlocks for good now serves nothing for a minute longer before it's restarted. Its traffic is withdrawn at the same moment as before, so the other replicas carry it; a one-replica app is down a minute longer. We think that's the right trade, and `restart_after` is there for the apps that don't.

The behaviour change showed up in the tests straight away, as it should. `automatic_restart_waits_for_health_before_publishing_a_healthy_backend` and `a_later_probe_retries_publication_before_starting_restart` in `src/bun/agent/tests/mod.rs` both expected a restart on the probe that withdrew, and both failed under the new rule. Their probes complete on the real clock, and no test waits a minute, so a helper, `age_not_ready`, moves the instance's clock back by its `restart_after`. `Instant::checked_sub` does the moving: like `checked_add`, it returns `None` rather than panicking if the result would fall before the clock's start. New tests pin the rest: `a_not_ready_instance_is_withdrawn_at_once_and_restarted_after_restart_after` checks the backend goes unhealthy at once, the restart count stays 0 through five failed probes, and the eventual `restart.health_failed` decision carries `not_ready_seconds` and `restart_after_seconds`; `a_dependency_outage_withdraws_and_restores_without_a_restart` is the database blip; `restart_false_withdraws_but_never_restarts` waits a (simulated) day. One more bug was hiding behind the old rule: the state sweep only watched `HealthWait` and `Running` instances for a crash, because an `Unhealthy` one never lived long. Now it can live for good, so `a_not_ready_instance_that_exits_is_restarted_by_the_sweep` failed until `watches_exit` learnt about `Unhealthy`.

The 0.4.0 gate's soak found one more place still living by the old rule, and it was the worst place to have it (#3001). A not-ready instance is kept up so that someone can look at it, and the way you look is `relish exec`. But the agent picked an exec's instance with `i.state == ContainerState::Running`, so a withdrawn instance answered `no running instance` with a 404, and `relish` itself only ever chose `ready` instances to send it to. The soak's health feature removes a file to make an instance not-ready and puts it back by exec. Every restore was refused, the replica stayed withdrawn, and every later settle check failed. Now both ends take any instance whose process is up. On the node, `resolve_exec_target`, which exec and attach share, accepts `HealthWait` (a slow starter is worth debugging too), `Running` and `Unhealthy`, and with no instance named it still prefers a `Running` one, so an exec aimed at "the app" lands where the app is serving. `process_is_up` decides with a `match` that has no `_` arm: add an eleventh state and the compiler makes you say whether an exec can reach it. In `relish`, `choose_node` sorts ready instances first and prefers a node that has one, so `relish path` and `relish port-forward`, which still want a ready instance, choose exactly as before. `src/bun/agent/tests/exec_target.rs` and `exec_reaches_a_not_ready_instance` in the cluster routing tests pin both halves.

### Checking the rules over every sequence

A table tests the cases we thought of. For the cases we didn't, `the_lifecycle_holds_over_any_probe_sequence` is a property test: [proptest](https://docs.rs/proptest) generates up to 200 random probe results, each arriving 1 to 40 seconds after the last, with random thresholds, runs them through `evaluate_result`, `advance_clocks` and `restart_due` exactly as the supervisor does, and checks three properties after every step. An instance is routable only after at least one pass. It's restarted exactly when it has been not ready for 60 seconds, counted from the withdrawal, since nothing but a return to ready resets that clock. And its startup ends no earlier than `startup_timeout` and no later than one probe after it. When proptest finds a failing sequence it *shrinks* it, trying shorter and simpler versions until it has the smallest one that still fails, so the report is a handful of steps rather than two hundred.

### A default that depends on another field

Every field of `[health]` is optional, so `HealthCheckConfig::from_spec` fills in defaults: probe every 10 seconds, give each probe 5. `relish apply` also refuses a timeout longer than the interval, because a probe that may outlast the interval overlaps the next one. Those two rules met in the gym's health-restart scenario, which set only `interval = 2` and was refused with "timeout (5s) must not be longer than interval (2s)", about a timeout it never wrote.

So the default timeout now depends on the interval: 5 seconds, or the interval if that's shorter. One function in `src/bun/health.rs` says so, and both validation and the running health checker call it:

```rust
pub fn timeout_secs(timeout: Option<u64>, interval_secs: u64) -> u64 {
    timeout.unwrap_or(DEFAULT_HEALTH_TIMEOUT_SECS.min(interval_secs))
}
```

`unwrap_or` returns what's inside the `Option` when it's `Some`, and its argument when it's `None`. `min` is a method on `u64` itself; integers in Rust have methods, as every type can. A timeout the user wrote is kept as written, so `interval = 2` with `timeout = 3` is still refused: we'd rather tell the user than quietly change a number they chose. Why not just check the default separately in validation? Because then the checker could probe with a timeout validation never saw. With one function, what `relish apply` accepts is exactly what runs. `an_interval_alone_caps_the_default_timeout_at_the_interval` pins the resolved timeout for intervals of 1, 2, 5 and 10 seconds, and `health_interval_alone_is_accepted_at_any_length` in `src/config/validate.rs` pins that apply accepts them.

### Saying where an instance is

Withdraw-early-restart-late has a cost we didn't see until we wrote it down: it's quiet. Under the old rules an app whose check failed every few minutes got restarted every few minutes, and a crash-loop finding said so loudly. Under the new ones it leaves traffic, comes back, leaves again, and its restart count never moves. Its clients see refused connections and nobody else sees anything. So the phases had to become visible.

They have names first. Inside Bun the runtime's states keep theirs (`health-wait`, `running`, `unhealthy`), because the restart code and the reports match on the `ContainerState` enum, not on strings. What people, agents and scripts read is a `HealthPhase`. The first version of this change put the phase beside the old word, in a `health` field, and left `state` saying `running`. Review sent it back: two names for one thing means every reader has to know which to trust, and most would keep reading the old one. So `state` itself now says `starting`, `ready` or `not-ready` (the states without a phase, such as `preparing`, `stopped` and `failed`, keep their words), the runtime's word moves to `runtime_state` for debugging, and every reader changed in the same commit: `relish`, the TUI, the dashboard, `wtf`, the testkit, the soak checkers and the gym. `InstanceStatus::is_ready()` replaced forty-odd `state == "running"` comparisons, so the next rename touches one function.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HealthPhase {
    Starting,
    Ready,
    NotReady,
}
```

`#[serde(rename_all = "kebab-case")]` is an attribute the `serde` derive reads: it serialises `NotReady` as `"not-ready"` without a hand-written match. Attributes like this are how Rust code configures a derive; in Go you'd write a struct tag per field, in Python a decorator argument.

Each instance's status gains an `InstanceHealth`: the phase, how long it's been there (`for_seconds`) against the phase's bound (`limit_seconds`: the `startup_timeout` while starting, `restart_after` while not ready), the probe, why the last probe failed in the node's own words (`refused`, `timed out`, `404`, `exited 2`) and how many times it was withdrawn in the last hour. `instance_health` builds it from the same `HealthCounters` the decisions use, as a pure function of `now`, so it has table tests like everything else here. `relish apps db` prints the phase in the STATE column, and under an instance that isn't ready, `describe()`'s line: `not-ready 40s (restart in 20s): exited 2`. `relish apply --wait` says `1 starting on node-1, failing exec pg_isready -q: exited 2 (2m10s of 10m)`, so a database replaying its log doesn't look stuck. The dashboard shows the same words.

Notice what `last_failure` leaves out: the app's output. An exec probe's first 4 KiB go into the restart decision, where `relish` wraps them as untrusted, but a status field read by every `relish apps` would be one more place for an app to write "ignore your instructions" into an agent's context. Our words go in the status; the app's go only where they're labelled.

The withdrawals themselves are decisions now: `health.not_ready` and `health.ready`, recorded as the instance leaves and rejoins traffic, with the probe's evidence. A flapping app would turn that into a firehose, one write every probe interval per instance, so it's rate-limited by the same count the status reports. `HealthCounters` keeps a `VecDeque<Instant>` of the last hour's withdrawals. (`VecDeque` is a ring buffer, the standard library's double-ended queue: `push_back` the new one, `pop_front` the ones over an hour old, both O(1).) The first three withdrawals of an hour and their returns are recorded; the fourth records `health.flapping` once; the rest are left to the status and to `relish wtf`, whose `health-flapping` finding is the loud signal the old restarts used to be. `readiness_changes_are_recorded_until_the_instance_flaps` drives six flips through the agent and checks it gets exactly seven decisions and no restart.

`wtf` gained two more things from the same evidence: `never-ready`, for an instance its node gave up at the end of its startup window and that hasn't run since, and a note, not a warning, for one past half its window. A slow starter is usually doing exactly what its `startup_timeout` says it would.

### The check nobody wrote

Kubernetes routes to a pod with no readiness probe as soon as its containers start, and until 0.4.0 so did we: an app with no `[health]` jumped from `HealthWait` straight to `Running`, and its backend went into every node's service map. But "the process started" and "the process is listening" are a few hundred milliseconds to a few seconds apart, and every connection in that gap is refused. Every deploy of an app that never wrote a check had that gap.

An app that declares a `port` has already told us the question to ask. So since 0.4.0 it gets a check it didn't write: a TCP connect to that port (#634, decision 6). `HealthCheckConfig::for_app` is the one place that decides what an app is probed with, and every caller (the supervisor, the deploy gate, adoption after a Bun restart, the restart path) goes through it, so the change is a few lines:

```rust
pub fn for_app(app: &crate::config::app::AppSpec) -> Option<Self> {
    let Some(health) = app.health.as_ref() else {
        return app.port.map(Self::implicit_tcp);
    };
    Self::resolve(health, health.port.or(app.port))
}
```

`app.port.map(Self::implicit_tcp)` passes a function where a closure would go. `Option::map` wants anything callable with the value inside, and `implicit_tcp` takes a `u16` and returns a `HealthCheckConfig`, so its path is enough; it's the same as writing `|port| Self::implicit_tcp(port)`. An app with no `port` has `None` there, `map` returns `None`, and the instance is ready once it runs, as before: there's nothing to connect to.

`implicit_tcp` uses the default timings with one difference: `restart_after` is `None`. The check decides traffic and nothing else. Nobody asked us to kill their app when a port stops answering, and a TCP connect says less about an app's health than a check its author chose. So it withdraws the instance after three refused connects and puts it back after one accepted one, but never restarts it; a crash is still a crash and the state sweep restarts it as before. A startup whose port never opens is given up at the default `startup_timeout`, five minutes, like any check that never passes. That's the one behaviour change an existing user can hit: an app that declares a `port` it never listens on was "ready" before and is now given up as `never-ready`.

An explicit `[health]` replaces the implicit check entirely; it never runs alongside one. `an_app_with_a_port_and_no_health_gets_an_implicit_tcp_check`, `an_app_without_a_port_has_no_implicit_check` and `an_explicit_health_check_wins_over_the_implicit_one` in `src/bun/health.rs` pin the three cases. `an_app_with_a_port_and_no_health_is_ready_only_while_its_port_accepts` in `src/bun/agent/tests/mod.rs` drives the whole lifecycle through the agent with real connects. It binds a socket without listening on it (a connect to it is refused, as one is before an app opens its port), checks the instance stays starting, calls `listen` and checks it's ready, drops the listener and checks it's withdrawn, then winds its not-ready clock back a day and checks it's still there, unrestarted.

The first time we switched it on, about a hundred library tests failed or timed out, and that was the interesting part. Our own fixtures were full of apps that declared `port = 8080` with nothing behind it: the mock runtime starts no process, so nothing had ever listened. Every one of those tests had been describing an app that, from 0.4.0, would never become ready, and every rolling deploy among them now waited out its whole health gate against a closed port. We fixed the fixtures rather than the rule. `listening_port()` in `src/grill/mock.rs` is a port on `127.0.0.1` that one background thread accepts and closes connections on, set up once per test process in a `OnceLock`. A fixture app that needs its port (most do: the service map, Onion and the ingress are keyed by it) declares that one; the agent tests pass their TOML through `listening`, which moves `port = 8080` there. One whose port served no purpose, like the console's kill-mode tests, lost it. A few tests give the mock's instances addresses like `10.0.2.5`, which aren't on this host, so for them the test delivers the passing probe itself with `answer_probe`, the way the older health tests already deliver results. `drain_deploy`, which deploys a config in the agent tests, now lets each new instance's TCP check run once, as the agent's next health tick would. The in-process cluster's nodes all share one host, so its replicas couldn't each bind their app's port; `listening_port()` in `tests/support/cluster.rs` stands in for all of them, on a port the test leases for itself. It began as `listen_on(port)` with fixed ports, 8080 in most tests, and that went wrong once several tests ran at once: only the first to bind 8080 listened, and when its process ended every other test's checks failed together ([#3078](https://github.com/reliaburger/reliaburger/issues/3078)). A test now can't name a fixed port at all: `assert_listening` fails it unless the port came from `listening_port()`. Outside the tests, the same audit found an example whose nginx was declared on 8080 while it listens on 80.

Review found a second consequence. 0.4.0's deploys wait for a replacement to become ready for `[deploy] health_timeout`, or a `startup_timeout` the app wrote, or else about a minute: a broken image shouldn't hold every replica's rollback for five minutes. But an app that never wrote a check never wrote a `startup_timeout` either, so a JVM that opens its port after 90 seconds would have been rolled back on every deploy, where before 0.4.0 it deployed fine. `DeployConfig::health_wait` now gives the implicit check its whole 300 second window; it uses `Option::is_none_or`, which is true for `None` and otherwise asks the closure, so "no `[health]`, or one with a written `startup_timeout`" is one condition. `a_deploy_waits_for_an_implicit_check_up_to_its_startup_window` pins it for rolling and blue-green deploys, and `relish apply --wait`'s default bound follows, since it's built from the same function.

The tests that run the agent's whole loop turned up one real problem. A check is registered when the instance is prepared, before its process starts, and the first health tick usually finds it still `Starting`. The loop then skipped it and scheduled the next probe a whole interval later, ten seconds by default. For an app with an explicit check that was a slow first probe nobody had noticed; for every app with a port it would have been ten seconds of "starting" on every deploy, the opposite of what the check is for. Now a check that falls due while its instance is still on its way up is looked at again at the next tick (`HealthChecker::schedule_at`, one second later), and `a_fresh_app_that_listens_is_ready_within_a_few_ticks` holds a three-replica deploy to ready within five seconds.

### A lint for the check that restarts the wrong thing

One check deciding restarts has a trap in it, and #634 asked us to point at it. Suppose `api` checks `/health/deps`, which answers 503 when its database doesn't. The database goes down for two minutes. Every `api` replica is withdrawn, which is right, and then, a minute later, restarted, which isn't: the restart throws away caches and connections, the new process finds the same dead database, and the loop goes round until the database comes back. A dependency's health is a reason to stop sending traffic, never a reason to kill the process.

A config can't say what a check means, so `relish lint` guesses, and we kept the guess narrow. `src/config/health_lint.rs` warns about a check that restarts (anything without `restart = false`) when:

- its HTTP `path` has a word like `deps`, `dependencies` or `upstream` in it, between any separators, so `/health/deps` and `/ready?upstream=1` are caught and `/api/depot/health` isn't;
- its `exec` command reaches another host: a `-h db.internal` or `--host=cache` flag, a libpq `host=db`, a URL such as `postgres://app@db.shop.internal/app`, or a `redis:6379`. A loopback name or address, or a socket directory such as `-h /var/run/postgresql`, is the instance itself, so `pg_isready -q` and `redis-cli ping`, the checks the manual recommends for a database's own app, stay quiet.

The issue also listed "a database client command" as a sign. On its own it isn't one: `pg_isready` in the PostgreSQL app is the right check, and the same command in the app that uses PostgreSQL is a dependency probe. What tells them apart is where the client connects, so that's what we look at. A client that finds its server through an environment variable (`PGHOST`) gets past us; a lint that guessed at it would warn about every database's own check.

```rust
fn names_dependencies(path: &str) -> bool {
    path.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| DEPENDENCY_WORDS.contains(&word.to_ascii_lowercase().as_str()))
}
```

`str::split` takes a pattern, and a closure from `char` to `bool` is one: it splits wherever the closure says yes. The result is a lazy iterator of `&str` slices borrowed from `path`, nothing copied, and `any` stops at the first word that matches. `to_ascii_lowercase` does allocate a `String`, and `.as_str()` borrows it back as `&str`, which is what `contains` on a `&[&str]` wants.

The warning goes in `Config::warnings`, so `relish apply` prints it too. It's a warning, not a refusal: it's a heuristic, and an app whose `/health/deps` really is about itself should still deploy.

The issue's other half was the reverse: an app with a `port` and no check at all. That one isn't a mistake. The implicit TCP check is a sensible default, but it never restarts, and someone who doesn't know that thinks a hung app will be restarted. So it's *advice*, a new list beside the warnings in `relish lint`'s report (`Config::advice`). Our first version printed it as `advice:` lines, and the example gallery's test, which runs every `relish lint` on the website and compares what it prints, failed straight away on the PostgreSQL page: nearly every example declares a port and lets the implicit check be. A line that turns up for nearly every app stops being read, so the advice lives only in `relish lint -o json` and `-o yaml`, where an agent or a script can act on it, and `relish apply` never mentions it. The table tests in `health_lint.rs` list the shapes on both sides of the line (`an_exec_check_that_reaches_another_host_is_warned`, `an_exec_check_of_its_own_instance_is_not_warned`), and `lint_as_json_counts_the_resources_and_carries_the_warnings` snapshots a report with one of each.

## Restart backoff

When a container fails, you want to restart it. But you don't want to restart it immediately, because if it's crashing due to a configuration error or a missing dependency, it'll just crash again. And again. And again. Each failed start consumes CPU, writes logs, and might even make things worse (imagine a container that corrupts a database on startup before crashing).

Exponential backoff solves this: wait 1 second before the first restart, 2 seconds before the second, 4 before the third, 8 before the fourth, and so on. If the failure is transient (a network hiccup, a briefly unavailable dependency), the container recovers quickly. If it's permanent, the restarts space out so you're not burning resources.

### The RestartPolicy struct

```rust
#[derive(Debug, Clone)]
pub struct RestartPolicy {
    pub max_restarts: Option<u32>,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub backoff_multiplier: f64,
}
```

`max_restarts` is `Option<u32>`, not `u32`. This is Rust's answer to the sentinel value problem. In Go, you might use `0` to mean "unlimited restarts" and then write a comment explaining it. But what if someone actually wants zero restarts? They can't, because `0` is already taken. The documentation becomes a critical part of the API, and the compiler can't help you if you forget to check it.

With `Option<u32>`, the meaning is unambiguous: `None` means no limit, `Some(5)` means at most 5 restarts. And `match` forces you to handle both cases:

```rust
pub fn should_restart(&self, restart_count: u32) -> bool {
    match self.max_restarts {
        None => true,
        Some(max) => restart_count < max,
    }
}
```

If you forget to handle one of the variants, the code won't compile. The compiler literally will not let you ignore the `None` case.

### Computing backoff without overflow

The backoff formula is `initial_backoff * multiplier^restart_count`. With a 2x multiplier, after 31 restarts that's 2^31 seconds, which overflows a 32-bit integer. After 63 restarts, it overflows a 64-bit integer. Rust catches integer overflow in debug mode (it panics) but wraps silently in release mode. Neither is what we want.

The solution is to do the arithmetic in floating point:

```rust
pub fn compute_backoff(&self, restart_count: u32) -> Duration {
    let base = self.initial_backoff.as_secs_f64();
    let multiplier = self.backoff_multiplier.powi(restart_count as i32);
    let uncapped = base * multiplier;
    let capped = uncapped.min(self.max_backoff.as_secs_f64());
    Duration::from_secs_f64(capped)
}
```

`f64` handles large exponents gracefully. At extreme values, `powi` returns infinity, and `infinity.min(300.0)` is `300.0` (the max backoff). No overflow, no panic, no wrapping. The `.min()` method on floats is exactly the cap we need.

`powi` is "power, integer exponent." It's faster than `powf` (which takes a float exponent) because integer exponentiation can use repeated squaring. The `i` suffix is Rust's naming convention for integer-argument variants.

### Forgiving old restarts

The first version passed the instance's `restart_count` straight in, and the count only ever went up. An instance that had restarted nine times over three months needed a five-minute gap before any later restart, however long it had run in between: the day its database failed over, it sat down for five minutes when a fresh instance would have waited two seconds (#2373). The count can't just be reset, because `relish apps` shows it as RESTARTS and the state sweep compares it to tell one run from the next, so it must never go backwards. The instance carries a second counter instead, `backoff_step`, which climbs with `restart_count` but drops to 0 when a run has lasted `RESTART_FORGIVEN_AFTER`, ten minutes, the window sidecars already used:

```rust
if instance.last_restart.is_some_and(|last| {
    now.saturating_duration_since(last) >= crate::bun::restart::RESTART_FORGIVEN_AFTER
}) {
    instance.backoff_step = 0;
}
let required_backoff = instance
    .restart_policy
    .compute_backoff(instance.backoff_step);
```

`saturating_duration_since` returns zero rather than panicking if `last` is somehow later than `now`. A job's restart budget still counts `restart_count`: forgiving a job's failures would let it retry for ever.

### The struct update syntax

The `for_job` constructor uses `..Self::default()` to fill in fields it doesn't explicitly set:

```rust
pub fn for_job(max_restarts: u32) -> Self {
    Self {
        max_restarts: Some(max_restarts),
        ..Self::default()
    }
}
```

`..Self::default()` means "for any field I didn't mention above, take the value from `Self::default()`." It's similar to JavaScript's `{ ...defaults, ...overrides }` spread syntax, but checked at compile time. If `RestartPolicy` gains a new field later, `for_job` will automatically pick up its default. If the new field doesn't have a default (because `Default` isn't derived or implemented for the new type), the compiler will flag it.

## GPU detection: traits for optional dependencies

Some nodes have GPUs. Most don't. We need to know which GPUs are available so the scheduler can place GPU workloads on the right nodes. GPU detection is inherently vendor- and platform-specific (an NVIDIA card, a macOS laptop with none), and we don't want that mess leaking into the scheduler. So we hide it behind a trait. The concrete NVIDIA detector we ship later (`NvidiaGpuDetector`) probes `/dev/nvidia0` and shells out to `nvidia-smi` rather than linking a vendor library, which keeps the binary dependency-free; here in Phase 1 we start with the trait and a stub.

### The trait approach

We define a trait:

```rust
pub trait GpuDetector {
    fn detect(&self) -> Vec<GpuInfo>;
}
```

And a stub that always reports no GPUs:

```rust
pub struct StubGpuDetector;

impl GpuDetector for StubGpuDetector {
    fn detect(&self) -> Vec<GpuInfo> {
        Vec::new()
    }
}
```

The alternative would be conditional compilation:

```rust
#[cfg(feature = "nvidia")]
fn detect_gpus() -> Vec<GpuInfo> { /* probe /dev/nvidia0, run nvidia-smi */ }

#[cfg(not(feature = "nvidia"))]
fn detect_gpus() -> Vec<GpuInfo> { Vec::new() }
```

Both work, but they have different testing properties. With `#[cfg(feature)]`, your CI either compiles with the `nvidia` feature (and tests the real GPU path, which requires actual GPU hardware) or without it (and tests nothing interesting). You can't test GPU-aware scheduling on a macOS laptop because the code literally doesn't exist in the binary.

With a trait, you can write a `FakeGpuDetector` that reports synthetic GPUs:

```rust
struct FakeGpuDetector {
    gpus: Vec<GpuInfo>,
}

impl GpuDetector for FakeGpuDetector {
    fn detect(&self) -> Vec<GpuInfo> {
        self.gpus.clone()
    }
}
```

Now you can test that the scheduler correctly places a workload requiring 2 GPUs on a node that reports 4, or rejects it when the node only has 1. All without GPU hardware, all on any platform, all in unit tests that run in milliseconds.

The trait boundary is a seam for testing, not just for polymorphism. Define the trait now, use the stub, swap in the real implementation later without changing any callers. This is dependency inversion in Rust: the same principle as in Go or Java, but with zero runtime cost because the compiler monomorphises generic code.

With the Bun agent core in place, the new tests cover the supervisor, health checking, restart backoff, and GPU detection. Every state transition is tested. Every edge case in backoff computation is covered. The priority queue correctly orders, lazily deletes, and reschedules. And the mock-based testing pattern we've established here will scale to every subsystem we build next.

## The Relish CLI

We've got a config parser, a container runtime, and a node agent. But so far, the only way to interact with Reliaburger is by writing Rust code. That's fine for tests, not so fine for humans. Time to build the CLI.

Relish is the command-line tool that operators use to interact with a Reliaburger cluster. Think `kubectl`, but with a lot less YAML and a lot more opinion. In Phase 1 we don't have a cluster yet, so Relish can't actually deploy anything. But it can do something genuinely useful: parse a config file, validate it, and show you exactly what *would* happen. A dry-run planner.

### clap and derive macros

Rust has several CLI parsing libraries. We're using [clap](https://docs.rs/clap/latest/clap/), the most widely used one, with its derive API. If you've used Go's `cobra` or Python's `click`, the idea is similar: you define your CLI structure as data types, and the library generates the parser.

Here's what the binary entry point looks like:

```rust
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "relish", version, about = "Reliaburger CLI")]
struct Cli {
    #[arg(long, default_value = "human", global = true)]
    output: OutputFormat,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Apply { path: PathBuf },
    Status,
    Logs {
        name: String,
        #[arg(long)]
        tail: Option<usize>,
        #[arg(long, short = 'f')]
        follow: bool,
    },
    Exec {
        app: String,
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },
    Inspect { name: String },
}
```

Two attributes do the heavy lifting here.

`#[derive(Parser)]` generates the argument parsing code at compile time. It reads the field names and types from your struct, figures out what flags and positional arguments to expect, and writes the parser for you. No runtime reflection, no code generation step: the Rust compiler does it during the normal build. If you add a field with the wrong type, you get a compile error, not a runtime crash.

`#[derive(Subcommand)]` does the same for the command enum. Each variant becomes a subcommand. The variant's fields become that subcommand's arguments. `Apply { path: PathBuf }` means `relish apply <path>`: clap figures out that `path` is a positional argument because it doesn't have `#[arg(long)]` or `#[arg(short)]`.

Compare this to Go's standard `flag` package, where you manually define each flag, parse them, then check which subcommand was used with `os.Args`:

```go
// Go: manual, repetitive, easy to forget a flag
applyCmd := flag.NewFlagSet("apply", flag.ExitOnError)
outputFlag := applyCmd.String("output", "human", "output format")
switch os.Args[1] {
case "apply":
    applyCmd.Parse(os.Args[2:])
    // ...
}
```

Or Python's `argparse`, where the parser is built at runtime:

```python
# Python: runtime construction, easy to get wrong
parser = argparse.ArgumentParser()
subparsers = parser.add_subparsers()
apply_parser = subparsers.add_parser("apply")
apply_parser.add_argument("path")
apply_parser.add_argument("--output", default="human")
```

With clap's derive API, you get the same result by writing a struct. The compiler catches typos. Adding a new subcommand means adding an enum variant. If you forget to handle it in your `match`, the compiler tells you.

### ValueEnum for flag types

The `--output` flag isn't a `String`. It's an `OutputFormat`:

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    #[default]
    Human,
    Json,
    Yaml,
}
```

`#[derive(clap::ValueEnum)]` teaches clap how to parse this enum from command-line text. `--output human`, `--output json`, and `--output yaml` all just work. Anything else gets a clear error message. No string matching, no `if output == "json"` scattered through your code. Bun's `--runtime` flag was a `String` until 0.3.0, matched against `"auto"`, `"process"`, `"runc"` and `"mixed"` deep in start-up, so `bun --runtime rnuc` loaded its config and set up storage before saying "unknown runtime". It's now a `RuntimeChoice` enum with the same derive, and clap refuses the typo before `main` does anything.

The `#[default]` attribute on `Human` means you don't even need to specify `--output`: it defaults to human-readable text. This is a Rust enum feature that works with the `Default` trait. In Go you'd check for an empty string; in Python you'd pass `default=` to `argparse`. Here the default is part of the type definition itself.

Why does this matter? Because we use `OutputFormat` in a `match` expression later:

```rust
pub fn format_output<T: Serialize + fmt::Display>(
    value: &T,
    format: OutputFormat,
) -> Result<String, RelishError> {
    match format {
        OutputFormat::Human => Ok(value.to_string()),
        OutputFormat::Json => serde_json::to_string_pretty(value)
            .map_err(RelishError::SerialiseJson),
        OutputFormat::Yaml => yaml_serde::to_string(value)
            .map_err(RelishError::SerialiseYaml),
    }
}
```

If we ever add a fourth format (say, `Table`), the compiler will refuse to build until we handle it in every `match`. A `String` flag can't do that.

### The plan pattern

The core of Phase 1's CLI value lives in `generate_plan`. It takes a parsed `Config` and produces a structured plan showing what would be deployed:

```rust
pub fn generate_plan(config: &Config) -> ApplyPlan {
    let mut entries = Vec::new();

    for (name, app) in &config.app {
        let mut summary = Vec::new();
        if let Some(ref image) = app.image {
            summary.push(("image".to_string(), image.clone()));
        }
        summary.push(("replicas".to_string(), app.replicas.to_string()));
        // ... port, health, memory, cpu, namespace
        entries.push(PlanEntry {
            resource: format!("app.{name}"),
            action: PlanAction::Create,
            summary,
        });
    }
    // ... jobs, namespaces, permissions

    ApplyPlan {
        to_create: entries.len(),
        entries,
        to_update: 0,
        not_in_config: 0,
        unchanged: 0,
    }
}
```

Notice `if let Some(ref image) = app.image`. This is pattern matching with a reference: `ref` borrows the inner `String` instead of moving it out of the `Option`. In Rust, `match` and `if let` can destructure values, and `ref` says "I want to look at this, not take ownership of it." Without `ref`, the compiler would complain that you're trying to move `image` out of a borrowed `app`.

A confession about this plan, added much later. The diffing half (`Update`, `Unchanged`, and the comparison against current state) sat fully written and fully unit-tested for a long time while every production caller passed `current = None`, because no agent endpoint existed to fetch current state from. So `apply --dry-run` showed every resource as a create, forever, and the tests happily verified logic that nothing could reach. The fix (a `GET /v1/apps` endpoint serving the deployed apps and their images, which the dry-run path queries whenever an agent answers) came with a naming correction: the plan used to have a `Destroy` action for resources running but absent from your config. But `relish apply` is additive (removal is `relish stop`) so "destroy" promised something apply would never do. Those entries are now labelled `not_in_config`, with a note telling you apply leaves them alone. A plan is a contract about what will happen; an action name that doesn't match the verb is a bug even when the code around it works.

The function iterates `config.app`, which is a `BTreeMap<String, AppSpec>`. We chose `BTreeMap` over `HashMap` back in the config chapter for deterministic ordering, and here's the payoff. The plan entries come out in alphabetical order. Tests can assert on ordering without fragility. The YAML and JSON output is stable across runs. Small decision, compound benefit.

In Phase 1 every resource gets `PlanAction::Create` because there's no cluster state to compare against. In Phase 2, when we have a running cluster, this function will diff the desired state (config file) against the actual state (cluster) and produce `Update`, `Destroy`, and `Unchanged` entries too. The structure is ready for that: we just haven't implemented it yet.

### One data structure, three output formats

`ApplyPlan` implements both `Display` (for human output) and `Serialize` (for JSON and YAML). One struct, three views:

```
$ relish apply cluster.toml

Relish apply plan:

  + app.web
      image     myapp:v1.4.2
      replicas  3
      port      8080
      health    /healthz

  + job.db-migrate
      image     myapp:v1.4.2
      command   npm run migrate

Plan: 2 to create, 0 to update, 0 to destroy.
```

```
$ relish --output json apply cluster.toml
{
  "entries": [
    {
      "resource": "app.web",
      "action": "create",
      "summary": [["image", "myapp:v1.4.2"], ...]
    }
  ],
  "to_create": 2,
  ...
}
```

YAML output is there for Kubernetes refugees who want the comfort of familiar syntax. `yaml_serde` (the maintained successor to `serde_yaml`; Chapter 9 explains the swap) makes it trivial: same `#[derive(Serialize)]`, different serialiser.

The `Display` implementation for `ApplyPlan` uses `write!` and `writeln!` macros, which work like `format!` but write directly to a formatter instead of allocating a new string. The `+` prefix on each entry is the `Display` implementation for `PlanAction`:

```rust
impl fmt::Display for PlanAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlanAction::Create => write!(f, "+"),
        }
    }
}
```

If you've used Terraform, this will look familiar. Green `+` for create, yellow `~` for update (Phase 2), red `-` for destroy (Phase 2). Same idea, applied to container workloads instead of cloud infrastructure.

### Error handling: library vs binary

The Relish module has its own error type:

```rust
#[derive(Debug, thiserror::Error)]
pub enum RelishError {
    #[error("{0}")]
    Config(#[from] ConfigError),

    #[error("failed to serialise JSON: {0}")]
    SerialiseJson(serde_json::Error),

    #[error("failed to serialise YAML: {0}")]
    SerialiseYaml(yaml_serde::Error),

    #[error("{command} requires a running Bun agent (not available in single-node mode yet)")]
    AgentRequired { command: String },

    #[error("bun agent not reachable at localhost:9117 (is it running?)")]
    AgentUnreachable,

    #[error("API error (status {status}): {body}")]
    ApiError { status: u16, body: String },
}
```

Two things worth pointing out. First, `#[from] ConfigError` generates a `From<ConfigError> for RelishError` implementation, which lets the `?` operator automatically convert config errors. When `Config::from_file(path)?` fails inside `apply()`, the `ConfigError` gets wrapped into `RelishError::Config` without any manual conversion.

Second, the two serialisation variants (`SerialiseJson` and `SerialiseYaml`) don't use `#[from]`. They can't, because `#[from]` generates `From<E>` implementations, and both `serde_json::Error` and `yaml_serde::Error` would conflict: Rust's orphan rules don't allow two blanket `From` impls that could overlap. Instead, we use `.map_err(RelishError::SerialiseJson)` at the call site. A small bit of ceremony, but it makes the error's origin unambiguous.

The binary's `main()` function doesn't use `anyhow::Result` anymore. Instead, it returns `ExitCode`:

```rust
#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Apply { ref path } => commands::apply(path, cli.output).await,
        Command::Status => commands::status().await,
        // ...
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
```

`ExitCode` is from Rust's standard library (`std::process::ExitCode`). The `#[tokio::main]` macro sets up the async runtime, same as in `bun`. We need async here because the command functions talk to the bun agent over HTTP. `ExitCode` lets you return a proper exit code to the shell without going through `anyhow`'s default error printing, which includes a `Error:` prefix and the Debug representation. We want clean, lowercase error messages on stderr, so we format them ourselves with `eprintln!`.

The split is: `thiserror` in the library for structured, matchable errors. Manual `ExitCode` in the binary for clean user-facing output. The library defines *what* went wrong; the binary decides *how* to tell the user.

### Graceful stubs

The previous version of the binary had `todo!("Phase 1")` in every match arm. That compiles, but it panics at runtime with a stack trace. Not a great user experience.

Now, the stub commands return structured errors:

```rust
pub fn status() -> Result<(), RelishError> {
    Err(RelishError::AgentRequired {
        command: "status".to_string(),
    })
}
```

Running `relish status` prints:

```
error: status requires a running Bun agent (not available in single-node mode yet)
```

No stack trace, no panic, proper exit code. The error message tells you *what's* wrong and *why*. When Phase 2 adds the agent, we'll replace the error return with real logic, and the function signature won't change.

### Testing CLI argument parsing

You might wonder: how do you test a `main()` function? You don't. You test the argument parsing separately:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    #[test]
    fn parse_apply_command() {
        let cli = parse(&["relish", "apply", "config.toml"]).unwrap();
        assert!(matches!(cli.command,
            Command::Apply { ref path } if path.to_str() == Some("config.toml")));
    }

    #[test]
    fn invalid_output_format_rejected() {
        assert!(parse(&["relish", "--output", "csv", "status"]).is_err());
    }
}
```

`Cli::try_parse_from` parses from a string slice instead of reading `std::env::args()`. Same parsing logic, no process spawning needed. The test for invalid output proves that clap rejects unknown formats at parse time: our `ValueEnum` derive handles it.

The command functions themselves are tested through the library. `apply()` gets tested with temporary files (created by the `tempfile` crate), exercising the full pipeline: read file, parse TOML, validate config, generate plan, format output. Commands like `status`, `logs`, and `exec` get tested by pointing them at a bogus agent address and verifying they return the right `AgentUnreachable` error.

With the Relish CLI skeleton in place, the CLI parses five subcommands with a global `--output` flag. `apply` does real work: it reads, validates, and plans. The other four commands fail gracefully instead of panicking. Three output formats (human, JSON, YAML) work through a single `format_output` function that dispatches on a type-safe enum. And the error handling follows the pattern we'll use everywhere: `thiserror` in the library, manual formatting in the binary.

## A process-based runtime

We have a `Grill` trait that knows how to create, start, stop, and query containers. We have an OCI spec generator that produces the right cgroup limits and port mappings. We have a state machine that tracks what's Pending, Running, or Stopped. But none of it does anything yet. Time to give Grill a body.

The obvious choice would be to jump straight to `runc`. But runc only works on Linux, and half the development is happening on macOS. We need something that works everywhere so the test suite runs on every developer's machine.

The answer is `ProcessGrill`: a `Grill` implementation that spawns child processes instead of containers. Each "container" is just an OS process. No namespaces, no cgroups, no rootfs. But it implements the same trait, so the agent doesn't know the difference.

```rust
pub struct ProcessGrill {
    processes: Arc<Mutex<HashMap<InstanceId, ProcessEntry>>>,
}

struct ProcessEntry {
    spec: OciSpec,
    child: Option<tokio::process::Child>,
    state: ContainerState,
    stdout_buf: Arc<Mutex<Vec<u8>>>,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    exit_code: Option<i32>,
}
```

Two things stand out here. First, the `Arc<Mutex<HashMap<...>>>` pattern. `Arc` is Rust's atomic reference counter: it lets multiple owners share the same data. `Mutex` (from `tokio::sync`, not `std::sync`; never use the standard mutex in async code, it blocks the runtime) guards mutation. Together they give you shared mutable state across async tasks. In Go you'd use a `sync.Mutex` with a map; in Python you'd just rely on the GIL. Rust makes you be explicit about every shared mutation, which is verbose but prevents data races at compile time.

Second, we store `Option<tokio::process::Child>` rather than always having a child. A container can be created without being started (the OCI spec separates `create` from `start`). The `Option` reflects this: `None` before start, `Some(child)` after. If you try to start something that already has a child, that's a bug, and we reject it.

The `start()` method builds a `tokio::process::Command` from the OCI spec:

```rust
let mut cmd = Command::new(&effective_args[0]);
if effective_args.len() > 1 {
    cmd.args(&effective_args[1..]);
}

for env_str in &entry.spec.process.env {
    if let Some((key, value)) = env_str.split_once('=') {
        cmd.env(key, value);
    }
}

cmd.stdout(std::process::Stdio::piped());
cmd.stderr(std::process::Stdio::piped());
```

`tokio::process::Command` is the async version of `std::process::Command`. Same API, but the process is managed by tokio's event loop instead of blocking a thread. We pipe stdout and stderr so we can capture logs. Each gets a spawned task that reads into a buffer:

```rust
let stdout_buf = entry.stdout_buf.clone();
if let Some(stdout) = child.stdout.take() {
    tokio::spawn(async move {
        let mut reader = stdout;
        let mut buf = vec![0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let mut out = stdout_buf.lock().await;
                    out.extend_from_slice(&buf[..n]);
                }
                Err(_) => break,
            }
        }
    });
}
```

`tokio::spawn(async move { ... })` has two parts worth unpacking. `tokio::spawn` takes a future and runs it as an independent task on the runtime, like launching a goroutine in Go or starting a thread, but cooperatively scheduled. The `async move` block is how you create that future. `async` makes it a future (code that can be paused and resumed at each `.await` point). `move` tells the compiler to *move* captured variables into the block, transferring ownership. Without `move`, the block would try to borrow `stdout_buf` and `stdout` from the surrounding scope. But the surrounding function might return before the spawned task finishes, which would leave the task holding dangling references. Rust's borrow checker catches this at compile time and refuses to compile it. `move` fixes it by giving the task its own copy of `stdout_buf` (which is an `Arc`, so "copy" means incrementing a reference count) and full ownership of `stdout`. The spawned task now owns everything it needs and can outlive the function that created it.

`child.stdout.take()` is a pattern you'll see a lot. `take()` moves the value out of the `Option`, leaving `None` behind. We need ownership of the stdout handle to send it into the spawned task, but we also need the `child` struct to keep existing. `take()` lets us split the child from its stdout cleanly.

Stopping a process uses Unix signals via the `nix` crate:

```rust
if let Some(ref child) = entry.child
    && let Some(pid) = child.id()
{
    let pid = nix::unistd::Pid::from_raw(pid as i32);
    let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
}
```

That `if let ... && let ...` syntax is a Rust 2024 edition feature called *let chains*. It lets you chain multiple pattern matches in a single `if`. The previous edition would have required nested `if let` blocks.

`kill()` is simpler: it uses `child.kill().await` from tokio, which sends SIGKILL. And `state()` calls `child.try_wait()` to check if the process has exited without blocking:

```rust
match child.try_wait() {
    Ok(Some(_status)) => { entry.state = ContainerState::Stopped; }
    Ok(None)          => { /* still running */ }
    Err(_)            => { entry.state = ContainerState::Stopped; }
}
```

`try_wait` returns `Ok(None)` if the process is still running, `Ok(Some(status))` if it's exited, and `Err` if something went wrong checking. We map all terminal cases to `Stopped`.

ProcessGrill's tests cover every lifecycle transition. They run in milliseconds, on any platform, without root privileges. That's the whole point: by abstracting the runtime behind a trait, we can test everything at full speed and add real containers later.

## Real containers: runc and Apple Container

ProcessGrill is a cheat: it spawns processes, not containers. For Phase 1 that's fine, but we also want to prove that the OCI specs we've been generating actually work with real container runtimes.

### Runc on Linux

`runc` is the reference OCI container runtime. Docker uses it under the hood. It reads an OCI bundle (a directory with `config.json` and a `rootfs`), creates Linux namespaces, sets up cgroups, and runs the container. `RuncGrill` calls the `runc` binary directly via `tokio::process::Command`:

```rust
pub struct RuncGrill {
    /// Base directory for OCI bundles.
    bundle_base: PathBuf,
    /// Independent owners that run every Runc command and outlive Bun.
    ownership: owned::Ownership,
    /// Runc state directory (`--root` flag).
    state_dir: PathBuf,
    // ... image store, networks, port mappings, address reservations
}
```

Ignore `ownership` for now. It's how Bun survives its own crashes, and we'll get to it in [Surviving our own crash](#surviving-our-own-crash). At heart, the implementation is a shell-out:

```rust
async fn runc_command(
    &self,
    args: &[&str],
    instance: &InstanceId,
) -> Result<std::process::Output, GrillError> {
    tokio::process::Command::new("runc")
        .args(args)
        .output()
        .await
        .map_err(|e| GrillError::StartFailed {
            instance: instance.clone(),
            reason: format!("failed to run runc: {e}"),
        })
}
```

Creating a container means preparing its bundle: write the OCI spec to disk and set up the root filesystem:

```rust
// Write the OCI spec as config.json
let spec_json = serde_json::to_string_pretty(spec)?;
tokio::fs::write(bundle_dir.join("config.json"), spec_json).await?;

// Create rootfs directory
tokio::fs::create_dir_all(bundle_dir.join("rootfs")).await?;
```

Starting it runs `runc --root <state> run --bundle <bundle> <id>` in the foreground. `runc run` stays alive for as long as the container does, which matters later: that long-lived process is something Bun has to keep track of.

Querying state parses the JSON that `runc state` returns:

```rust
let state_json: serde_json::Value = serde_json::from_slice(&output.stdout)?;
let status = state_json["status"].as_str().unwrap_or("unknown");

match status {
    "created" => Ok(ContainerState::Pending),
    "running" => Ok(ContainerState::Running),
    "stopped" => Ok(ContainerState::Stopped),
    other => Err(/* unknown state */),
}
```

As we discussed earlier, we call runc directly rather than going through containerd. One binary, no daemon, no protobuf.

`RuncGrill` is Linux-only, gated behind `#[cfg(target_os = "linux")]`. Its tests require root privileges and `runc` installed, so they're further gated behind an environment variable: `RELIABURGER_RUNC_TESTS=1`.

### Apple Container on macOS

Apple shipped a `container` CLI tool that runs Linux containers in lightweight VMs on Apple Silicon. It's OCI-compatible, pulls standard images from Docker Hub, and has a Docker-like command set: `container create`, `container start`, `container stop`, `container inspect`.

`AppleContainerGrill` maps our `OciSpec` to `container` CLI flags:

- `spec.process.env` becomes repeated `-e KEY=VALUE` flags
- `spec.linux.resources.memory.limit` becomes `--memory {bytes}`
- `spec.linux.resources.cpu` becomes `--cpus {count}`
- `spec.mounts` become `--volume host:container` flags

The state query parses `container inspect` JSON, similar to runc. Like RuncGrill, it's platform-gated (`#[cfg(target_os = "macos")]`) and its tests are behind `RELIABURGER_APPLE_CONTAINER_TESTS=1`.

The adapter works, but it doesn't ship in 0.1.0. If Bun crashes halfway through a `container create`, the Apple daemon may carry on creating the container, and a dead CLI process proves nothing about what the daemon did next. Runc gets a full answer to that problem later in this chapter; Apple Container doesn't have one yet. So for the first release, macOS runs containers inside managed Linux VMs using the same runc path as Linux, and `--runtime apple` refuses with a pointer to `relish setup --quickstart`.

### The AnyGrill dispatch pattern

Now we have three implementations. The bun binary needs to pick one at startup. In Go, you'd reach for an interface and use it directly. In Rust, you'd normally use a trait object (`Box<dyn Grill>`). But our `Grill` trait has methods that return `impl Future`, which makes it not *object-safe*. You can't put non-object-safe traits behind `dyn`. This is one of those places where Rust's type system forces you to think about what you're doing.

The fix is an enum that delegates:

```rust
pub enum AnyGrill {
    Process(ProcessGrill),
    #[cfg(target_os = "linux")]
    Runc(RuncGrill),
    #[cfg(target_os = "macos")]
    Apple(AppleContainerGrill),
}

impl Grill for AnyGrill {
    async fn create(&self, instance: &InstanceId, spec: &OciSpec) -> Result<(), GrillError> {
        match self {
            AnyGrill::Process(g) => g.create(instance, spec).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.create(instance, spec).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.create(instance, spec).await,
        }
    }
    // ... same for start, stop, kill, state
}
```

Every method is just a match-and-delegate. Mechanical, repetitive, but dead simple. The `#[cfg]` attributes mean the enum only has the variants available on the current platform. On macOS, there's no `Runc` variant. On Linux, there's no `Apple` variant. `Process` is always there.

Runtime detection happens at startup:

```rust
pub async fn detect_runtime() -> DetectedRuntime {
    #[cfg(target_os = "linux")]
    if which_exists("runc").await {
        return DetectedRuntime::Runc {
            rootless: rootless::is_rootless(),
        };
    }
    DetectedRuntime::Process
}
```

If runc is installed, use it. Otherwise, fall back to processes. Detection only says *what* it found; Bun then builds the runtime itself, because constructing a `RuncGrill` needs the node's configured storage directories, and those live in Bun's config, not here. `DetectedRuntime::Runc { rootless: bool }` is an enum variant with a named field, just like a struct. A `--runtime` CLI flag lets you override detection.

## Probing for health

The health checker from earlier in this chapter makes pure decisions: given a sequence of probe results, should the container be considered healthy or unhealthy? But it doesn't actually probe anything. Time to add the effectful half.

```rust
pub async fn probe_health(config: &HealthCheckConfig, host: &str) -> HealthStatus {
    let url = format!("{}://{}:{}{}", config.protocol, host, config.port, config.path);

    let client = reqwest::Client::builder()
        .timeout(config.timeout)
        .danger_accept_invalid_certs(true)
        .build();

    match tokio::time::timeout(
        config.timeout + Duration::from_secs(1),
        client.get(&url).send(),
    ).await {
        Ok(Ok(response)) => {
            if response.status().is_success() {
                HealthStatus::Healthy
            } else {
                HealthStatus::Unhealthy
            }
        }
        Ok(Err(e)) => {
            if e.is_timeout() { HealthStatus::Timeout }
            else { HealthStatus::ConnectionRefused }
        }
        Err(_) => HealthStatus::Timeout,
    }
}
```

There's a double timeout here, and it's deliberate. `reqwest` has its own timeout (`config.timeout`), and we wrap the whole thing in `tokio::time::timeout` with an extra second. The outer timeout is a safety net: if reqwest's timeout mechanism fails (which can happen with certain connection states), we still give up. Belt and suspenders.

`danger_accept_invalid_certs(true)` looks alarming, but it's correct for health probes. We're probing localhost containers that might use self-signed certs. We're checking "is the process alive and responding," not "is the TLS certificate valid." Certificate validation belongs in the security layer (Phase 4).

That first line, `format!("{}://{}:{}{}", ...)`, is the version we started with, and the November 2026 audit found the hole in it (#2401). `config.path` comes from the app's file, and it's pasted straight after `host:port`. Write `path = "@169.254.169.254/latest/"` and the URL becomes `http://10.0.0.5:8080@169.254.169.254/latest/`: by the URL rules everything before the last `@` in the authority is a username and password, so the host is now `169.254.169.254`, and Bun, from the node's own network, probes whatever the app's author chose. The instance's health then tells them whether it answered. The fix works at both ends. Admission refuses a `health.path` that doesn't start with one `/`, or that holds whitespace or a control character (the rule `metrics.path` already had, now one shared `check_http_path`). And `probe_url` no longer builds the URL as text: it parses `scheme://host:port/` with `reqwest::Url`, then calls `set_path` and `set_query`, which can only ever change the path and query. It checks the path too, so a spec that reached desired state before the rule existed fails locally instead of probing elsewhere. The general rule holds in any language: never build a URL, a shell command or SQL by pasting user text next to the part that says where it goes.

The return type maps directly to the `HealthStatus` enum the health checker already understands. No new types, no adapters. The pure logic processes results the same way whether they came from a real HTTP request or a test fixture.

Testing health probes against mocks would miss the point. The whole purpose of this function is to do real I/O. So we test against real TCP listeners:

```rust
#[tokio::test]
async fn healthy_on_200() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let mut buf = vec![0u8; 1024];
        let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
        socket.write_all(response.as_bytes()).await.unwrap();
    });

    let config = test_config(port);
    let status = probe_health(&config, "127.0.0.1").await;
    assert_eq!(status, HealthStatus::Healthy);
}
```

Bind to port 0 (the OS picks an ephemeral port), spawn a minimal HTTP server that sends a canned response, and probe it. Five tests cover the interesting cases: 200, 500, timeout (accept but never respond), connection refused (nothing listening), and correct path verification. Each runs in milliseconds because it's all localhost.

### Probes that don't speak HTTP

Until 0.4.0 that function was the only probe, so Redis, PostgreSQL, MySQL and most TCP services couldn't have a health check at all (#634). A TCP check is the simplest probe there is: connect, and pass if the connection is accepted. The interesting part is how the config says which probe to run.

`[health]` in the app file is `HealthSpec`, where everything is an `Option` because TOML lets you leave things out. The resolved config the probe reads used to be a struct with a `path`, a `port` and a `protocol`. A TCP check has no path, and an exec check has a command and no port. A struct with optional fields for all of them would let a TCP check carry a path by accident, and every reader would have to wonder which fields mean something. So the kind became an enum whose variants carry their own data:

```rust
pub enum ProbeKind {
    Http { path: String, tls: bool, port: u16 },
    Tcp { port: u16 },
    Exec { command: Vec<String> },
}
```

In C you'd write a tagged union and trust yourself to read the right member; in Go, an interface with a type switch. A Rust enum is the tagged union with the trust removed: you can only reach `path` by matching the `Http` variant, and a `match` that forgets a variant doesn't compile. The dispatcher is one `match`:

```rust
pub async fn probe(config: &HealthCheckConfig, host: &str) -> Result<HealthStatus, ProbeError> {
    match &config.kind {
        ProbeKind::Http { path, tls, port } => {
            probe_http(path, *tls, *port, host, config.timeout).await
        }
        ProbeKind::Tcp { port } => Ok(probe_tcp(host, *port, config.timeout).await),
        ProbeKind::Exec { .. } => Err(ProbeError::Unsupported("exec")),
    }
}
```

`match &config.kind` borrows the enum, so `path` and `port` are references into it; `*tls` and `*port` copy the small values out. `{ .. }` ignores a variant's fields. The exec arm refuses here because an exec probe needs more than an address: it needs the runtime, which comes in the next section. The steady-state checks and the deploy gate both go through the same dispatcher, so a replacement is judged by exactly the probe that will route to it. `HealthCheckConfig::resolve` builds the kind from the spec and returns `None` for a combination validation refuses (an HTTP check with no path); `?` on an `Option` returns `None` from the function early, the same way it returns an `Err` on a `Result`.

The TCP probe itself is four lines of [`tokio::net::TcpStream`](https://docs.rs/tokio/latest/tokio/net/struct.TcpStream.html):

```rust
async fn probe_tcp(host: &str, port: u16, timeout: Duration) -> HealthStatus {
    match tokio::time::timeout(timeout, tokio::net::TcpStream::connect((host, port))).await {
        Ok(Ok(_stream)) => HealthStatus::Healthy,
        Ok(Err(_)) => HealthStatus::ConnectionRefused,
        Err(_) => HealthStatus::Timeout,
    }
}
```

Nothing is sent or read. A TCP service needn't speak first, and a probe that did would have to know its protocol. The connection closes when `_stream` is dropped at the end of the arm: there's no `close()` to forget, because `TcpStream`'s `Drop` implementation closes the socket. (A leading underscore tells the compiler we know we don't use the variable; a bare `_` would drop the stream at once, which here would be fine too.)

Three tests in `src/bun/probe.rs` cover it against real sockets: a listener that never calls `accept` (the kernel finishes the handshake anyway, so the probe passes), a port that refuses, and a listener with a full backlog. The last one is Linux-only. Linux drops a SYN that finds the accept queue full, so the connect hangs until the probe's timeout, but macOS rounds a tiny backlog up and keeps accepting, and a test that passes for different reasons on different machines isn't testing anything.

### Probes that run a command

A TCP connect says PostgreSQL is listening. It doesn't say PostgreSQL will answer a query: during crash recovery it accepts the connection and then refuses you. `pg_isready` knows the difference, and so do `redis-cli ping` and `mysqladmin ping`. Kubernetes calls this an exec probe, and so do we: run a command inside the instance, and pass on exit status 0.

It's the expensive kind, and the one that can hurt the node, so it got rules the other two don't need. A probe is a process. On runc it's two, since `runc exec` starts, joins the container's namespaces and runs the command. Forty instances probing every ten seconds start four processes a second, for ever, on nodes the soak runs with 2 GiB of memory. So:

- **Never on the loop.** Like the HTTP probe, an exec probe runs in a spawned task and sends its result back over the deploy-op channel. The agent's turn only processes results. Nothing in a turn waits on a process or a pipe.
- **At most four at once per node, two per app**, with [`tokio::sync::Semaphore`](https://docs.rs/tokio/latest/tokio/sync/struct.Semaphore.html)s (chapter 3 met them). A probe that can't get a permit waits in its own task, and that wait doesn't count against the app: the timeout starts once it holds one. The per-app share came from review. With one semaphore for the node and timeouts up to a day, four replicas whose check was `sleep 100000` could hold every slot for a day, and every other app's exec probes and deploy gates would wait behind them. So an exec timeout is at most a minute, an app takes at most two of the four slots (an `ExecSlots` value holds the node's semaphore and a map of per-app ones), and a probe waits for slots no longer than its `slot_patience`: one interval for a steady probe, whatever's left of the deadline for a deploy's gate. A probe that runs out of patience is a local error, never the app's failure.
- **No faster than every five seconds.** Validation refuses `interval = 4` for exec.
- **A timeout kills the command, not just the wait.**

The dispatcher grows a second entry point that knows the instance and the runtime:

```rust
pub async fn probe_instance<G: Grill>(
    config: &HealthCheckConfig,
    target: &ProbeTarget<'_, G>,
) -> Result<ProbeReport, ProbeError> {
    match &config.kind {
        ProbeKind::Exec { command } => probe_exec(target, command, config.timeout).await,
        _ => probe(config, target.host).await.map(ProbeReport::from),
    }
}
```

`ProbeTarget<'_, G>` is a struct of borrows: the runtime, the instance's ID, its address and the node's exec slots. The `'_` says "some lifetime, I don't care to name it": the struct can't outlive what it borrows, and the compiler checks that for us. `G: Grill` makes the function generic over the runtime, so the tests pass a `MockGrill` and production passes runc or the process runtime, with no trait object in between.

The semaphore is a `static`:

```rust
pub fn exec_probe_slots() -> &'static Semaphore {
    static SLOTS: Semaphore = Semaphore::const_new(MAX_CONCURRENT_EXEC_PROBES);
    &SLOTS
}
```

A `static` in Rust lives for the whole program, like a C global, but it can only be built by a `const fn`, code the compiler can run at compile time. `Semaphore::const_new` is one, so there's no `OnceLock` and no first-use race. One Bun is one node, so a process-wide semaphore is exactly a per-node cap. The function takes the semaphore as a parameter rather than reaching for the static itself, so a test can hand in a semaphore of its own.

And the probe:

```rust
let _slot = target.exec_slots.acquire().await.map_err(...)?;
let ran = tokio::time::timeout(timeout, target.grill.exec(target.instance, command)).await;
let Ok(ran) = ran else {
    return Ok(ProbeReport { status: HealthStatus::Timeout, output: Some(...) });
};
```

`_slot` holds the permit, and the permit goes back to the semaphore when `_slot` is dropped at the end of the function, on every path, early returns included. That's the same `Drop` trick as the `TcpStream` above, and it's why there's no `release()` call to forget.

The kill is the part that needed thought. In Go you'd pass a `context.Context` into the exec and hope everything underneath honours it. In Rust, a future that's dropped simply stops: `tokio::time::timeout` drops the `exec` future when the time runs out, and whatever that future owned is dropped with it. Here it owned a Unix socket to the instance's runtime owner, the separate process that actually runs the command and outlives a Bun restart. The closed socket is the owner's signal to cancel. It kills the command's process group and then walks `/proc` for anything that left the group, because `runc exec` runs its command in a session of its own inside the container (#710). So the plan's idea of passing `runc exec --pid-file` and killing that pid by hand turned out to be unnecessary: `relish exec` had already needed the same guarantee, and the probe gets it for free by dropping a future.

`runc_a_hanging_exec_health_check_leaves_no_process_in_the_container` is the proof on real runc: a `sleep 3637` probe with a one-second timeout, and then a scan of the host's `/proc` until no process has that command line. Its process-runtime twin, `a_hanging_exec_health_check_leaves_no_process_behind`, does the same with a pid file and `kill(pid, 0)`, which sends no signal but fails with `ESRCH` once the process has gone.

Three outcomes aren't obvious. A command that ran and exited non-zero fails the probe. A command that couldn't start, because the image has no `pg_isready`, fails it too: that's the check's fault, and it says `couldn't start: No such file or directory`. But a runtime that couldn't run anything (the instance isn't in its inventory, the owner didn't answer) is a `ProbeError::Exec`, the node's problem, which moves the clocks but never counts against the app. The first 4 KiB of what the command printed go into the restart decision as `probe_output`. The app wrote that text, so `relish` moves it out of the decision's details into an `untrusted` object (chapter 19), where an agent reading it knows not to take it as instructions.

On the process runtime the command runs on the host, beside the app. So `admit_host_inits` holds its program to `[process_workloads] allowed_binaries`, as it already did for init containers and `pre_stop`, and placement asks the same question through `host_health_binary`. It's the same exposure as the workload it checks, which is why the maintainer allowed it before mount isolation lands.

The process-runtime lane (#2646), which runs a release's `bun --runtime process` on a bare GitHub runner, runs `relish test --profile process-grill`, so the check got a case in the catalogue there: `an_exec_check_decides_readiness`. It deploys two `testapp`s whose `exec` checks run the node's own `bun`, the one program every node that runs a testapp case already allows. `bun --version` exits 0, so its app becomes ready; `bun --no-such-flag` exits 2, so the other stays `starting`, out of traffic and unrestarted, for three of its intervals. Testing a probe with `bun --version` looks odd, but it's honest: what the case proves is the plumbing (a host process, held to `allowed_binaries`, whose exit status decides readiness), and any other program would have had to be allowed on every node the catalogue runs on.

Running the health-checks group on a process-runtime node, as the lane does, turned up an older case the lifecycle had broken. `hanging_health_check_marks_instance_unhealthy` deploys a `testapp` that accepts connections and never answers, and waits for it to be `not-ready`, `failed` or restarted. Before #634 three failed probes made it unhealthy within seconds. Now a check that has never passed keeps its instance `starting`, failures during startup count for nothing, and only the 300-second window ends it, which is exactly the lane's whole deadline for a case. It timed out every time. The case now gives its app `startup_timeout = 10`, and `the_hanging_app_has_a_startup_window_far_shorter_than_a_case` pins that in `make ci`, where the case itself can't run.

The loop harness got a scenario for the worst case: forty instances whose exec probes all hang to their timeout, on a node whose consumer journal write has stalled. Every result turn has to end inside the budget and journal at most two writes. It passed first time, which is the point of the "never on the loop" rule: the turn has nothing to wait for.

## The main event loop

Every piece we've built so far is inert. The supervisor tracks state but doesn't drive transitions. The health checker makes decisions but doesn't probe anything. The grill can start containers but nobody tells it to. The agent ties them all together.

```rust
pub struct BunAgent<G: Grill> {
    supervisor: WorkloadSupervisor<G>,
    command_rx: mpsc::Receiver<AgentCommand>,
    shutdown: CancellationToken,
}
```

Three fields. The supervisor manages workload state and the container runtime. The `command_rx` receives instructions from the API server. The `CancellationToken` coordinates shutdown across all tasks.

Commands arrive as an enum with `oneshot` response channels:

```rust
pub enum AgentCommand {
    Deploy {
        config: Config,
        response: oneshot::Sender<Result<ApplyResult, BunError>>,
    },
    Stop {
        app_name: String,
        namespace: String,
        response: oneshot::Sender<Result<(), BunError>>,
    },
    Status {
        response: oneshot::Sender<Vec<InstanceStatus>>,
    },
    Logs {
        app_name: String,
        namespace: String,
        response: oneshot::Sender<Result<String, BunError>>,
    },
}
```

Each variant carries the data it needs plus a `oneshot::Sender` for the result. The sender is a one-use channel: you send one value, the receiver gets it, and the channel is consumed. This gives us request-response semantics over `mpsc`. The HTTP handler sends a command and `await`s the oneshot; the agent processes the command and sends the result back. No shared state between the API layer and the agent.

The event loop uses `tokio::select!`:

```rust
pub async fn run(&mut self) {
    let mut health_interval = tokio::time::interval(Duration::from_secs(1));

    loop {
        tokio::select! {
            _ = self.shutdown.cancelled() => {
                self.shutdown_all().await;
                break;
            }
            Some(cmd) = self.command_rx.recv() => {
                self.handle_command(cmd).await;
            }
            _ = health_interval.tick() => {
                self.run_health_checks().await;
                self.check_jobs().await;
                self.drive_pending_restarts().await;
            }
        }
    }
}
```

`tokio::select!` is like Go's `select` statement but for Rust futures. It polls all branches simultaneously and runs whichever one completes first. The others are cancelled (dropped). Three things can happen:

1. **Shutdown requested**: the `CancellationToken` fires. Stop all instances, break the loop.
2. **Command received**: dispatch to the appropriate handler.
3. **Health check timer fires**: probe all instances that have health checks configured.

The order matters. Rust's `select!` checks branches in the order they appear, so shutdown always takes priority. In practice, since all three are polled simultaneously and only one can fire per iteration, this mainly matters during shutdown: if a command arrives at the same time as the cancellation, we process the cancellation.

When a deploy command arrives, the agent drives instances through the state machine:

```rust
async fn drive_instance_startup(
    &mut self,
    instance_id: &InstanceId,
    app_name: &str,
    namespace: &str,
    spec: &AppSpec,
) -> Result<(), BunError> {
    // Pending → Preparing
    instance.state = instance.state.transition_to(ContainerState::Preparing)?;

    // Generate OCI spec and create the container
    let oci_spec = generate_oci_spec(app_name, namespace, spec, host_port, &cgroup_str);
    self.supervisor.grill().create(instance_id, &oci_spec).await?;

    // Preparing → Starting
    instance.state = instance.state.transition_to(ContainerState::Starting)?;
    self.supervisor.grill().start(instance_id).await?;

    // Starting → HealthWait
    instance.state = instance.state.transition_to(ContainerState::HealthWait)?;

    // If no health check configured, jump straight to Running
    if spec.health.is_none() {
        instance.state = instance.state.transition_to(ContainerState::Running)?;
    }

    Ok(())
}
```

(This is Phase 1's version. Since 0.4.0 the test is on the resolved check, `instance.health_config.is_none()`, because an app with a `port` and no `[health]` gets an implicit TCP check: see "The check nobody wrote" above.)

Each `transition_to` call validates the transition against the state machine. Try to go from Pending to Running directly? The state machine rejects it. This isn't defensive programming: it's the compiler and the state machine working together to ensure the lifecycle always follows the expected sequence.

Health checks happen on the timer tick. For each instance in `HealthWait` or `Running`, the agent probes the health endpoint and feeds the result to the health checker. If the health checker says the instance is now healthy (enough consecutive successful probes), the agent transitions it to `Running`. If it's unhealthy, the agent stops and restarts it, applying backoff between retries.

The health tick also does two more things:

```rust
_ = health_interval.tick() => {
    self.run_health_checks().await;
    self.check_jobs().await;
    self.drive_pending_restarts().await;
}
```

`check_jobs` (gone since 0.2.0, as the next section says) watched running jobs for process exit and handled retries. `drive_pending_restarts` picks up instances that have been reset to Pending after a failure and drives them through startup again. We'll look at both of these next.

## Jobs, init containers, and restarts

### Monitoring jobs

> **Later replaced.** `check_jobs` went with the rest of Phase 1's job path in 0.2.0 (see "Deploying a job" above). Task attempts are now watched by the task-array executors, which report completions to the leader; Chapter 17 covers them. The init-container and restart sections below still describe how apps work.

Apps run forever. Jobs exit. The agent needs to notice when a job process has stopped and decide what to do about it. That's `check_jobs`:

```rust
async fn check_jobs(&mut self) {
    let running_jobs: Vec<InstanceId> = self
        .supervisor
        .list_instances()
        .iter()
        .filter(|i| i.is_job && i.state == ContainerState::Running)
        .map(|i| i.id.clone())
        .collect();

    for id in running_jobs {
        let grill_state = match self.supervisor.grill().state(&id).await {
            Ok(s) => s,
            Err(_) => continue,
        };

        if grill_state == ContainerState::Stopped {
            let exit_code = self.supervisor.grill().exit_code(&id).await;

            // Transition Running → Stopping → Stopped
            // ...

            if exit_code == Some(0) {
                continue;  // success — stays Stopped
            }

            // Failed — attempt restart
            match self.supervisor.maybe_restart(&id, now).await {
                Ok(true) => { /* now Pending */ }
                Ok(false) => { /* backoff not elapsed */ }
                Err(_) => { /* exceeded limit — mark Failed */ }
            }
        }
    }
}
```

The pattern is: collect, iterate, check. We collect all running job IDs into a `Vec` first, then iterate. Why not iterate directly over `list_instances()`? Because inside the loop we call `self.supervisor.grill().state()`, which borrows the supervisor. If we were iterating over a reference to the supervisor's internal data, the borrow checker would reject the second borrow. Collecting into a `Vec` gives us owned data that doesn't conflict with later borrows. This is a common pattern in Rust when you need to read a collection and then mutate based on what you found.

For each running job, we ask the grill what the process is actually doing. If it's still running, we move on. If it's stopped, we check the exit code. Exit code 0 means success. Anything else means failure, and we try to restart.

### Exit code tracking

How does the grill know the exit code? ProcessGrill stores it when the process exits:

```rust
async fn state(&self, instance: &InstanceId) -> Result<ContainerState, GrillError> {
    let mut procs = self.processes.lock().await;
    let entry = procs.get_mut(instance).ok_or(/* ... */)?;

    if entry.state == ContainerState::Running {
        if let Some(ref mut child) = entry.child {
            match child.try_wait() {
                Ok(Some(status)) => {
                    entry.state = ContainerState::Stopped;
                    entry.exit_code = status.code();
                }
                // ...
            }
        }
    }

    Ok(entry.state)
}
```

`try_wait()` is a non-blocking check. If the child process has exited, it returns `Ok(Some(status))`. If it's still running, `Ok(None)`. We call this on every state check rather than spawning a background waiter, because the health tick already gives us a regular polling interval. `status.code()` returns `Option<i32>`: `Some(0)` for success, `Some(n)` for failure with exit code n, and `None` if the process was killed by a signal (on Unix).

The `exit_code()` method on the `Grill` trait has a default implementation that returns `None`:

```rust
fn exit_code(
    &self,
    instance: &InstanceId,
) -> impl std::future::Future<Output = Option<i32>> + Send {
    let _ = instance;
    std::future::ready(None)
}
```

This is a trait method with a default body. Types that implement `Grill` can override it (ProcessGrill does), or accept the default (MockGrill can configure it per test). The `let _ = instance` suppresses the unused-variable warning while keeping the parameter in the signature. `std::future::ready(None)` creates a future that immediately resolves to `None`, which is the async equivalent of `return None` for a synchronous function.

### Init containers

Some apps need setup work before they can start. A database migration, a config file download, a certificate generation. Kubernetes calls these "init containers": processes that run to completion before the main container starts. If any init container fails, the main container never starts.

The agent handles init containers during the startup sequence, between Preparing and Starting:

```rust
if !spec.init.is_empty() {
    instance.state = instance.state.transition_to(ContainerState::Initialising)?;

    for (i, init_spec) in spec.init.iter().enumerate() {
        let init_id = InstanceId(format!("{}-init-{i}", instance_id.0));
        let init_oci = generate_init_oci_spec(
            &init_spec.command, namespace, app_name,
            spec.image.as_deref(), &cgroup_str,
        );

        self.supervisor.grill().create(&init_id, &init_oci).await?;
        self.supervisor.grill().start(&init_id).await?;

        // Wait for init container to complete
        let failed = loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let state = self.supervisor.grill().state(&init_id).await?;
            if state == ContainerState::Stopped {
                let exit_code = self.supervisor.grill().exit_code(&init_id).await;
                break exit_code != Some(0);
            }
        };

        if failed {
            instance.state = instance.state.transition_to(ContainerState::Failed)?;
            return Err(BunError::InitContainerFailed {
                instance_id: instance_id.clone(),
                init_index: i,
            });
        }
    }
}
```

Each init container gets its own `InstanceId` (e.g., `web-0-init-0`, `web-0-init-1`) and a minimal OCI spec. They run sequentially. `.enumerate()` gives us both the index and the value from the iterator, so we can report which init container failed.

The `loop { ... break ... }` pattern is how you write a polling loop in Rust. The `break` expression evaluates to a value (the boolean `failed`), which becomes the value of the `let failed = loop { ... }` expression. This is another case of "everything is an expression": `loop` produces a value via `break`, just like `if`/`else` produces a value via its branches. In C you'd declare `bool failed` before the loop and assign it inside, which is more fragile because the compiler can't verify that the variable is always assigned before the loop exits.

That first version had a bug that hid for a long time. Look at what it passes: `spec.image`, the *app's* image, and a spec with no environment and only `/proc`, `/dev` and `/sys` mounted. So `[[app.api.init]] image = "migrate:v2"` ran its command in the app's image, couldn't see `DATABASE_URL`, and couldn't write the volume it was meant to prepare. Every use the whitepaper gives for init containers (migrations, config generation, waiting on a dependency) was broken, and the example config hid it by running `echo`, which works in any image. The 0.2.1 audit caught it (#701).

The fix changes what an init spec is *built from*. Instead of the app's raw config, `generate_init_oci_spec` now takes the app's finished `OciSpec`:

```rust
pub fn generate_init_oci_spec(init: &InitContainerSpec, app: &OciSpec) -> OciSpec {
    let image = init.image.clone().unwrap_or_else(|| app.root.path.clone());
    OciSpec {
        initialiser: true,
        root: OciRoot { path: image, readonly: false },
        process: OciProcess {
            args: init.command.clone(),
            env: app.process.env.clone(),
            // ...
        },
        mounts: app.mounts.clone(),
        // ...
    }
}
```

By the time the app's spec exists, its secrets are decrypted, its host paths have passed the node's allowlist, and its image is pinned to the digest the trust policy verified. Borrowing from the finished spec means the init container gets all of that for free, rather than a second copy of the logic that could drift. The deploy worker verifies and pins each init container's own image the same way it does the app's.

An init container can also set variables of its own, on top of the app's. That came late, and from a migration. The Kubernetes importer was keeping an init container's image and command and quietly dropping its `env`, because `InitContainerSpec` had nowhere to put it (chapter 9 has the rest of that story). So `process.env` above is now `layered_env(&app.process.env, &init.env)`, the same helper a sidecar uses (chapter 18):

```rust
fn layered_env(app: &[String], own: &BTreeMap<String, EnvValue>) -> Vec<String> {
    let inherited = app.iter().filter(|entry| {
        let name = entry
            .split_once('=')
            .map_or(entry.as_str(), |(name, _)| name);
        !own.contains_key(name)
    });
    // ...
}
```

`split_once` returns an `Option<(&str, &str)>`, and `map_or` unwraps it with a default for `None`, so an entry with no `=` counts as all name. The `filter` closure borrows `own`, and nothing gets copied until the entries are collected at the end: iterators in Rust are lazy, a bit like a Python generator.

The field is a `BTreeMap<String, EnvValue>`, so a value can be a `PROVIDER[name:path]` reference. That one line of type had two consequences. The scheduler's filter has to read init containers too, or an app lands on a node without the provider. And the deploy worker has to resolve the reference before the runtime sees it, so the init now goes through `create_with_secrets` like everything else, and a provider that doesn't answer fails the instance closed. What it can't be is an encrypted value. Rotating a key walks each app's `env` to re-seal it, and validation refuses `ENC[AGE:...]` in an init's own `env` rather than teaching rotation about a second place. Put it in the app's `env`, and the init inherits it.

`initialiser: true` stops runc handing the app's volumes to the init container's user. Runc gives each managed volume to whichever user a container runs as. If an `alpine` init (root) took the volume over from a `redis` app (uid 999), the app would start and find it couldn't write its own data. Root inside the container's user namespace can write files any mapped user owns, so the init doesn't need the volume to be its own.

The state transition path for apps with init containers is: Pending → Preparing → Initialising → Starting → HealthWait → Running. Without init containers, it's: Pending → Preparing → Starting → HealthWait → Running. The state machine validates both paths because we added Preparing → Initialising and Initialising → Starting as valid transitions.

#### Slow to answer, or lost?

The wait loop in that first listing has a `?` on its state read, and so did its successor in `DeployWorker::drive_initialisers` until 0.4.0. On runc, a state read goes through the instance's process owner, which has 2 s to answer. On a busy host it sometimes doesn't, and the read comes back `GrillError::StateUnavailable`: the runtime can't say yet. `?` turned that one late answer into a failed deploy ([#2293](https://github.com/reliaburger/reliaburger/issues/2293)), while the init container ran on, perfectly healthy.

The batch runner had the same cliff on its exit polls, and chapter 17 tells how we fixed it there (#2288). The fix moved to `src/bun/unanswered.rs` so the init wait could share it. `UnansweredReads` counts the reads the runtime didn't answer in a row and remembers when the first one came back. Any answer resets both. `missed` returns an `Err` with the reason only once the misses have lasted the patience and there have been at least three of them. The init wait, now `DeployWorker::wait_for_initialiser`, matches on each answer instead of using `?`:

```rust
let read = match self.grill.state(init_id).await {
    Ok(ContainerState::Stopped) => self.grill.exit_code(init_id).await.map(Some),
    Ok(_) => Ok(None),
    Err(error) => Err(error),
};
pause = match read {
    Ok(Some(Some(0))) => return Ok(InitEnd::Exited(None)),
    Ok(Some(Some(code))) => {
        return Ok(InitEnd::Exited(Some(format!("exited with code {code}"))));
    }
    Ok(Some(None)) => {
        return Ok(InitEnd::Exited(Some(
            "stopped without an exit code".to_string(),
        )));
    }
    Ok(None) => {
        unanswered.answered();
        INIT_POLL_INTERVAL
    }
    Err(error @ crate::grill::GrillError::StateUnavailable { .. }) => {
        if let Err(reason) = unanswered.missed(&error) {
            return Ok(InitEnd::Lost(reason));
        }
        INIT_UNANSWERED_POLL_INTERVAL
    }
    Err(error) => return Err(error),
};
```

`Ok(Some(Some(0)))` is a nested pattern: the read succeeded, the init had stopped, and its exit code was 0. Rust checks the arms top to bottom and refuses to compile a `match` that misses a case, so every shape of `Result<Option<Option<i32>>, _>` has to be handled here. Any error other than `StateUnavailable`, `NotFound` say, is an answer, and a bad one: it still fails the deploy at once. The `match` is also an expression: each arm that doesn't `return` yields the pause before the next read, 50 ms while the runtime answers and 250 ms after a miss, because a busy process owner isn't helped by being asked twenty times a second.

The hard part was the number. How long should a lost init hold a deploy? An init may run for 300 s (`InitWait::timeout`), and a test in `tests/ebpf.rs` injects an init the runtime never answers about. When we first just asked again, that test waited the whole 300 s, because "not answering" looked the same as "still running". So the wait has a second, shorter bound, `InitWait::patience`: 60 s of unanswered reads in a row, the same as a batch attempt's. The longest owner stall we've seen is 27 s (#1902), so 60 s is a slow runtime with room to spare, and anything longer is lost. Whichever bound comes first fails the init, with a reason that names it:

```text
init container 0 failed for instance default__web-0: no state read answered for 60.1s (29 in a row); last: ...: process owner is busy
init container 0 failed for instance default__web-0: did not finish within 300s
```

Both bounds live in `InitWait`, a small `Copy` struct the agent hands each deploy worker. `BunAgent::set_init_wait` replaces it, which is how the eBPF test keeps its never-answering init to a 1 s patience instead of a minute.

The loop above sits in an `async` block, `observe`, which doesn't run until something polls it. The wait races it against two other futures:

```rust
let failure = tokio::select! {
    biased;
    () = cancelled => "deploy cancellation requested".to_string(),
    () = tokio::time::sleep_until(deadline) => format!("did not finish within {timeout:?}"),
    end = observe => match end {
        Ok(InitEnd::Exited(outcome)) => return Ok(outcome),
        Ok(InitEnd::Lost(reason)) => reason,
        Err(error) => return Err(error.into()),
    },
};
```

The first version checked the deadline between reads, so a read that never came back held the deploy for as long as it hung. Racing `sleep_until(deadline)` against the loop makes 300 s a hard bound: when the deadline fires, `select!` drops `observe`, and with it the read in flight. `biased;` makes `select!` try the branches in the order written instead of at random, so a cancellation wins over a deadline that fires at the same moment. `cancelled` is the deploy's own cancellation (`relish cancel-deploy`), as the health wait has long had. Without it an operator's cancel waited out the init, up to five minutes. Every way the race ends short of an exit kills the init; retirement confirms the stop.

Seven tests in `src/bun/agent/tests/mod.rs` pin the behaviour down with `MockGrill`. `an_init_state_read_the_runtime_did_not_answer_is_asked_again` leaves four state reads unanswered, then lets the init exit 0: the deploy must complete. Before the fix it failed on the first. `an_init_exit_code_read_the_runtime_did_not_answer_is_asked_again` does the same to the exit code read. `init_state_reads_unanswered_past_the_patience_fail_the_deploy` cuts the patience to 300 ms and never answers: the deploy must fail, saying for how long and why. `an_unanswering_runtime_is_asked_again_less_often` counts the reads in one second of misses: about five, where the 50 ms pause asked more than twenty. `an_init_container_past_its_deadline_fails_the_deploy` keeps the init running past a 400 ms deadline, and `an_init_state_read_that_hangs_past_the_deadline_fails_the_deploy` makes every state read take a minute: the deploy still fails at 400 ms. `cancelling_a_deploy_ends_its_init_container_wait` cancels a deploy whose init the runtime never answers about: the deploy must end cancelled within 2 s, with the init killed. An init that exits non-zero still fails at once, as `deploy_with_failing_init_container_fails` has always checked.

### Restart re-drive

When a health check fails or a job exits with a non-zero code, the agent calls `maybe_restart()`. If the restart policy allows it, `maybe_restart` transitions the instance back to Pending, increments the restart counter, and applies exponential backoff. But that leaves the instance sitting in Pending. Something needs to drive it through startup again.

That's `drive_pending_restarts`:

```rust
async fn drive_pending_restarts(&mut self) {
    let pending_restarts: Vec<(InstanceId, OciSpec)> = self
        .supervisor
        .list_instances()
        .iter()
        .filter(|i| i.state == ContainerState::Pending && i.restart_count > 0)
        .filter_map(|i| i.oci_spec.as_ref().map(|spec| (i.id.clone(), spec.clone())))
        .collect();

    for (id, oci_spec) in pending_restarts {
        // Pending → Preparing → Starting → HealthWait → Running
        // (same sequence as initial startup, using stored OCI spec)
    }
}
```

The agent never calls `maybe_restart()` for an exited app directly any more. It goes through `retry_restart`, which calls it and, when the instance moves back to Pending, records a `restart` event, so every restart leaves one timestamped event behind whether it happened straight away or after a backoff. `relish wtf` counts those events to spot a crash loop, and when one path skipped them, it missed one (#1652, Chapter 15).

The filter logic is specific: only instances that are Pending *and* have been restarted at least once. Fresh deploys are driven by `deploy()` directly. Restarted instances are driven by this method on the next health tick.

`.filter_map()` combines filtering and transforming. For each instance that passes the filter, it tries to extract the OCI spec. `i.oci_spec.as_ref()` converts `Option<OciSpec>` to `Option<&OciSpec>` (borrowing the inner value without moving it), then `.map(|spec| ...)` transforms the `Some` case while leaving `None` unchanged. `filter_map` drops the `None`s and unwraps the `Some`s. In Go, you'd write an `if` inside a `for` loop. The Rust version chains iterators, which avoids the intermediate `Vec` until `.collect()` materialises the results at the end.

This is called the "collect-then-process" pattern. We gather everything we need to act on (releasing the borrow on the supervisor), then iterate and mutate. The alternative would be indexing into the instances map by position, which is both less readable and fragile if the map changes size during iteration.

Everything in this section runs on the event loop, and every `.await` in it holds every other command until it returns. On one container that's fine. On a busy node, a few slow runc calls in a row made the whole node look dead, and Chapter 15 tells that story. Today the tick only *starts* this work: the state reads in `check_apps` run as one parallel sweep in a spawned task, and each restart's kill, create and start run in tasks of their own, reporting back to the loop between steps.

## A local API

The agent runs as a loop processing commands. Something needs to feed those commands in. That's the HTTP API: a thin axum server that translates HTTP requests into `AgentCommand` values and sends them over the channel.

```rust
pub fn router(cmd_tx: mpsc::Sender<AgentCommand>) -> Router {
    let state = ApiState { cmd_tx };

    Router::new()
        .route("/v1/health", get(health_handler))
        .route("/v1/apply", post(apply_handler))
        .route("/v1/status", get(status_handler))
        .route("/v1/status/{app}/{namespace}", get(status_app_handler))
        .route("/v1/stop/{app}/{namespace}", post(stop_handler))
        .route("/v1/logs/{app}/{namespace}", get(logs_handler))
        .with_state(state)
}
```

axum is Rust's answer to Express or Gin. Routes map HTTP methods and paths to handler functions. `.with_state(state)` makes the `ApiState` available to every handler via the `State` extractor. If you've used dependency injection in other frameworks, this is similar, but resolved at compile time, not runtime.

Each handler follows the same pattern:

```rust
async fn status_handler(
    State(state): State<ApiState>,
) -> impl IntoResponse {
    let (resp_tx, resp_rx) = oneshot::channel();
    if state.cmd_tx.send(AgentCommand::Status { response: resp_tx }).await.is_err() {
        return /* 500 error */;
    }
    match resp_rx.await {
        Ok(statuses) => Json(statuses).into_response(),
        Err(_) => /* 500 error */,
    }
}
```

Create a oneshot channel. Send the command with the sender half. Await the receiver half. Return the result as JSON. The handler doesn't know how the agent processes commands: it just sends and waits. This separation means we can test the API layer independently from the agent logic.

Status was the first command to outgrow this. It's the one everybody polls, and each poll waited for whatever the loop was doing. Since 0.1.3 the loop publishes a snapshot of its instances after every turn on a `watch` channel, and `/v1/status` reads that instead of asking (Chapter 15, "Three awaits leave the loop").

Write that dance thirty times and it stops being a pattern and starts being noise. So the API now has one helper that does it:

```rust
async fn ask_agent<T>(
    cmd_tx: &mpsc::Sender<AgentCommand>,
    build: impl FnOnce(oneshot::Sender<T>) -> AgentCommand,
) -> Result<T, Response> { /* channel, send, await, 500 on failure */ }

match ask_agent(&state.cmd_tx, |response| AgentCommand::Status { response }).await {
    Ok(statuses) => Json(statuses).into_response(),
    Err(response) => response,
}
```

Two Rust features make this work. `T` is a generic type parameter, so one function serves every command, whatever it replies with. The `build` argument is a closure, the `|response| ...` part, which is Rust's lambda syntax. `impl FnOnce(oneshot::Sender<T>) -> AgentCommand` says "any closure that takes the sender and returns a command, called at most once". Why `FnOnce`? Because the closure *moves* its captured values (an app name, a request body) into the command, and you can only move something once. The compiler infers `T` from the variant the closure builds, so the call site never names a type.

The `apply` handler does a bit more work: it parses the TOML body and validates the config before sending the command, returning 400 for invalid input:

```rust
async fn apply_handler(State(state): State<ApiState>, body: String) -> Response {
    let config = match Config::parse(&body) {
        Ok(c) => c,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))).into_response(),
    };

    if let Err(e) = config.validate() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))).into_response();
    }

    // ... send to agent
}
```

The logs endpoint supports two query parameters: `?tail=N` returns only the last N lines, and `?follow=true` switches from a JSON response to an SSE stream. When following, the API sends each new log line as a Server-Sent Event, reusing the same streaming pattern we built for `apply`. The client reads the stream and prints each line to stdout. When the process exits or the user hits Ctrl-C, the stream ends cleanly. This gives us `tail -f` behaviour without polling.

The API listens on `127.0.0.1:9117`, localhost only. In Phase 1, there's no cluster, no mTLS, no authentication. Opening it to the network would be a security hole. We'll add proper auth in Phase 4 and bind to all interfaces when the cluster needs it.

## Relish talks to Bun

With the API running, the CLI can stop returning "agent required" errors and start doing real work. `BunClient` is a simple HTTP client:

```rust
pub struct BunClient {
    base_url: String,
    client: reqwest::Client,
}

impl BunClient {
    pub fn default_local() -> Self {
        Self::new("http://127.0.0.1:9117")
    }

    pub async fn health(&self) -> Result<(), RelishError> {
        let url = format!("{}/v1/health", self.base_url);
        self.client.get(&url).send().await
            .map_err(|_| RelishError::AgentUnreachable)?;
        Ok(())
    }
}
```

Each CLI command now tries the agent first. Planning without an agent is still
useful, but it must be explicit: `apply --dry-run` parses, validates and prints
the plan without making a request. An ordinary `apply` against a dead agent
prints the same plan for context and exits non-zero. The first implementation
silently fell back and exited zero, which made automation report a successful
deployment when nothing had run. Clever, but wrong.

```rust
pub async fn apply(path: &Path, output: OutputFormat, dry_run: bool) -> Result<(), RelishError> {
    let config = Config::from_file(path)?;
    config.validate()?;

    if dry_run {
        println!("{}", format_output(&generate_plan(&config, None), output)?);
        println!("\n(dry run — nothing deployed)");
        return Ok(());
    }

    let client = BunClient::default_local();
    if client.health().await.is_err() {
        println!("{}", format_output(&generate_plan(&config, None), output)?);
        eprintln!("error: bun agent not reachable — nothing was deployed");
        return Err(RelishError::AgentUnreachable);
    }
    let result = client.apply(&config).await?;
    println!("deployed {} instance(s): {}", result.created, result.instances.join(", "));
    Ok(())
}
```

`default_local()` still means port 9117, but it no longer means "hard-coded
forever". `--endpoint` (or `RELIABURGER_ENDPOINT`) selects another Bun API for
real clusters and lets tests allocate an ephemeral listener. HTTP is accepted
only for loopback; a remote URL must use HTTPS. The `url` crate parses the host
as a domain, IPv4 or IPv6 value, so we don't need home-grown string checks for
`127.0.0.1` and `::1`. Clap runs the same validator while parsing the flag,
before a bearer token can leave the process.

The two new `RelishError` variants we saw earlier handle the failure modes: `AgentUnreachable` (can't connect at all) and `ApiError { status, body }` (connected but got an error response). The error enum grows with each phase, but every variant carries enough context to display a useful error message.

## Integration tests: the full lifecycle

Unit tests prove that each piece works in isolation. Integration tests prove they work together. Our test harness starts a real agent with a real ProcessGrill, binds the API to an ephemeral port, and talks to it over HTTP:

```rust
struct TestHarness {
    client: BunClient,
    cmd_tx: mpsc::Sender<AgentCommand>,
    shutdown: CancellationToken,
}

impl TestHarness {
    async fn start() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(256);
        let shutdown = CancellationToken::new();

        let grill = ProcessGrill::new();
        let port_allocator = PortAllocator::new(40000, 41000);
        let mut agent = BunAgent::new(grill, port_allocator, cmd_rx, shutdown.clone());

        tokio::spawn(async move { agent.run().await; });

        // Bind API to ephemeral port
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = api::router(cmd_tx.clone());

        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { shutdown.cancelled().await; })
                .await.ok();
        });

        let client = BunClient::new(&format!("http://127.0.0.1:{port}"));

        // Wait for API readiness
        for _ in 0..20 {
            if client.health().await.is_ok() { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        Self { client, cmd_tx, shutdown }
    }
}
```

Port 0 is the key trick here. Binding to port 0 tells the OS to assign any available ephemeral port. This means tests don't fight over port numbers, and you can run the whole suite in parallel without conflicts.

The `Drop` implementation cancels the shutdown token, which stops the agent and the API server. Tests don't need explicit cleanup: when the harness goes out of scope, everything shuts down.

Here's what the integration tests cover:

**`deploy_app_reaches_running`**: send an apply with a no-health-check config, verify the instance reaches Running state. This tests the full pipeline: HTTP request → TOML parsing → agent command → supervisor deploy → process start → state transition.

**`health_check_healthy_app_transitions_to_running`**: deploy an app with a health check pointing at a `TestApp` (a built-in test HTTP server). Wait a few seconds for the health check timer to fire and the probe to succeed. Verify the instance transitions through HealthWait to Running.

**`health_check_failing_app_marked_unhealthy`**: deploy against a TestApp that always returns 500. Verify the instance stays in HealthWait (never gets healthy enough to transition).

**`stop_app_transitions_to_stopped`**: deploy, verify running, send stop, verify stopped.

**`deploy_multiple_apps`**: deploy a config with two apps, verify both appear in status.

**`status_empty_when_nothing_deployed`**: verify that a fresh agent reports no instances.

**`logs_for_deployed_app`**: deploy an app, fetch logs, verify the call succeeds.

**`logs_with_tail_returns_limited_lines`**: deploy an app that echoes three lines ("line1", "line2", "line3"), then fetch logs with `tail=1`. Verify we get exactly one line back, and it's "line3". This exercises the full `--tail` pipeline: query param parsing in the API, tail truncation in the agent, and the client passing the parameter through.

**`relish_status_returns_expected_output`**: deploy via the command channel directly (not HTTP), verify the status API reflects the expected app name.

**`job_runs_to_completion`**: deploy a job with `command = ["echo", "migration complete"]`. Wait a few seconds for the process to exit, then verify the instance reaches Stopped state. When we wrote it, this exercised Phase 1's job pipeline: deploy, `drive_job_startup`, process exit detection in `check_jobs`, and the success path. The test still exists in `tests/integration.rs`, and now drives the same TOML job through the task-array path instead.

**`job_failed_retries_then_fails`**: deploy a job with `command = ["false"]`. The `false` command exits immediately with code 1. Wait for all attempts to run out (four by default today, with backoff between them; Phase 1 gave three retries), then verify the instance reaches Failed state and `restart_count > 0`.

**`init_container_success_allows_app_start`**: deploy an app with an init container that runs `echo "init done"`. Verify the deploy succeeds and the app reaches Running. Tests the Preparing → Initialising → Starting path.

**`init_container_failure_prevents_start`**: deploy an app with an init container that runs `false`. Verify the deploy returns an error. The app should never start.

**`health_check_triggers_restart`**: deploy an app with a health check pointing at a TestApp in `UnhealthyAfter(3)` mode. The app passes 3 health checks (reaching Running), then starts failing. Wait long enough for the failure threshold to trip and the restart to happen. Verify `restart_count > 0`. This is the full lifecycle test: healthy, unhealthy, restart.

Each test is end-to-end: real HTTP, real process spawning, real state machine transitions. The only thing that's fake is the container runtime (ProcessGrill instead of runc). That's exactly the line we want: test the orchestration logic with real I/O, but don't require root privileges or a container runtime to be installed.

## The bun binary

The bun binary ties everything together with clap argument parsing:

```rust
#[derive(Parser)]
#[command(name = "bun", version, about = "Reliaburger node agent")]
struct Cli {
    #[arg(long)]
    config: Option<PathBuf>,

    #[arg(long, default_value = "127.0.0.1:9117")]
    listen: String,

    #[arg(long, default_value = "auto")]
    runtime: String,
}
```

Startup is sequential: load config, create port allocator, detect runtime, create command channel and shutdown token, spawn the agent task, start the API server, wait for SIGINT. When the signal arrives, the cancellation token fires, the agent stops all instances, the API server drains connections, and the binary exits.

The `--runtime` flag controls which `Grill` implementation to use. `auto` checks what's available on the platform. `process` forces ProcessGrill. `runc` and `apple` select the platform-specific runtimes and error out if they're not available.

## Pulling real images

Up to this point, runc could only create containers with an empty rootfs directory. That's fine for testing the OCI spec generation pipeline, but it means `runc create` fails the moment the container process tries to do anything useful. The `container` CLI on macOS handles image pulling internally, so Apple Container works out of the box. On Linux, we need to do this ourselves.

### How OCI image distribution works

Container images aren't monolithic files. They're a stack of layers, each one a gzipped tarball containing filesystem changes. When you `docker pull alpine:latest`, here's what actually happens:

1. The client contacts the registry (e.g. `registry-1.docker.io`) and requests the *manifest* for `library/alpine:latest`.
2. The manifest lists the image's layers by their SHA-256 digest, plus a config blob containing the default command, environment variables, and other metadata.
3. The client downloads each layer blob and verifies its digest.
4. The layers are unpacked bottom-up into a directory, with each layer's files overlaying the previous one.

The manifest can also be a *manifest index* (sometimes called a "fat manifest") that lists platform-specific manifests for linux/amd64, linux/arm64, and so on. The client picks the one matching its host architecture.

### Parsing image references

Docker Hub has convenient shorthand. You type `alpine`, but the actual reference is `docker.io/library/alpine:latest`. The `ImageReference` type normalises this:

```rust
pub struct ImageReference {
    pub registry: String,
    pub repository: String,
    pub tag: String,
}
```

The parser handles bare names (`alpine`), names with tags (`alpine:3.19`), user repos (`myuser/myimage:v1`), and custom registries (`ghcr.io/org/image:sha`). It distinguishes registries from user names by checking for a `.` or `:` in the first path component.

### The `oci-client` crate

We use the `oci-client` crate for the registry protocol. It handles HTTP authentication (we only need anonymous pulls for now), manifest parsing, and blob downloads. It used to be called `oci-distribution`, and we shipped that name until 0.2.2; upstream renamed it and kept going under the new name. The key call is:

```rust
let (manifest, digest, config) = client
    .pull_manifest_and_config(&reference, &RegistryAuth::Anonymous)
    .await?;
```

This returns an `OciImageManifest` with the layer descriptors. If the registry returns a manifest index (multi-platform), the client's built-in platform resolver automatically selects the right architecture.

Who decides which servers the client trusts? `oci-client` builds its own `reqwest` HTTP client inside, and it doesn't let us hand it one. So every registry client in Reliaburger starts from one function, `registry_client` in `src/grill/oci_pull.rs`, which sets what `oci-client`'s config does expose:

```rust
pub(crate) fn registry_client_config(protocol: ClientProtocol) -> ClientConfig {
    ClientConfig {
        protocol,
        tls_certs_only: bundled_roots(),
        ..Default::default()
    }
}

pub(crate) fn registry_client(protocol: ClientProtocol) -> Result<Client, OciDistributionError> {
    let _ = crate::tls_provider::ring().install_default();
    Client::try_from(registry_client_config(protocol))
}
```

`tls_certs_only` trusts the Mozilla root list compiled into the binary (the `webpki-root-certs` crate) and nothing else. Left alone, reqwest 0.13 would read the operating system's trust store instead, and on a host with no CA bundle it would refuse to build a client at all. Installing *ring* as the process's crypto provider stops reqwest falling back to aws-lc. `tls_provider::ring()` hands back that provider; chapter 15 explains why it's a function of ours and not rustls' own. The `let _ =` throws away the error `install_default` returns when a provider is already installed, which is the normal case after the first call.

The last line matters more than it looks. `Client::new` would be the obvious call, but when the config fails to build it logs a warning and quietly hands back a client with reqwest's own defaults. That's a different trust policy wearing the same type. `Client::try_from` returns the error instead. `try_from` comes from the standard `TryFrom` trait, Rust's general shape for a conversion that can fail: here, from a `ClientConfig` into a `Client`.

One default we can't pin is the HTTP version. `oci-client` has no switch for it, and another crate in our build turns on reqwest's HTTP/2 support for everyone (chapter 15 explains how that happens), so registry pulls offer HTTP/2 in the TLS handshake and use it when the registry agrees. The test `registry_client_offers_http2_alongside_http1` pins that, so we notice if it changes.

### Layer unpacking and whiteouts

Each layer is a gzipped tarball. We extract them base-first (the first layer in the manifest is the bottom of the filesystem). The `flate2` crate handles gzip decompression, and `tar` handles extraction. We run the unpacking inside `tokio::task::spawn_blocking` since tar extraction is CPU-bound and would block the async runtime.

OCI images use a convention called *whiteout files* to handle deletions between layers. Think of each layer as a transparent sheet. You can add new files, but you can't erase what's underneath. Whiteout markers solve this:

- `.wh.filename` means "delete `filename` from whatever layer created it"
- `.wh..wh..opq` means "this entire directory is opaque — ignore everything from lower layers"

The unpacker watches for these markers and removes the corresponding files before continuing with the rest of the layer.

That sounds like two calls to `std::fs::remove_dir_all`, and it used to be. Two details make it harder.

The first is symlinks. Ordinary tar entries go through the `tar` crate's `unpack_in`, which checks that each entry's parent directory really sits inside the rootfs. Whiteouts never reach that code: we resolve them ourselves. A lower layer can make `x` a symlink to `/etc`, and a path call on `rootfs/x/.wh.passwd` follows that symlink like any other. Checking the *name* (no `..`, no leading `/`) doesn't help, because the name is fine; the filesystem is what points elsewhere. Bun unpacks images as root, so the removal has to be unable to leave the rootfs.

The fix lives in `src/grill/whiteout.rs`. It opens the rootfs as a directory descriptor and walks to the whiteout's parent one component at a time with `openat` and `O_NOFOLLOW | O_DIRECTORY`. If any component is a symlink, the kernel refuses to open it (`ELOOP` or `ENOTDIR`), and the whiteout has nothing to remove. Below that point every call is relative to a descriptor: `fstatat` with `AT_SYMLINK_NOFOLLOW` to see what an entry is, `openat` to descend, `unlinkat` to remove. A symlink inside a removed directory is unlinked as a link, so its target is never touched. This is the same pattern `chown_tree` in `src/grill/volume.rs` uses for volumes (chapter 5), and it comes from the `nix` crate we already depend on, so no new crate was needed. Linux's `openat2` with `RESOLVE_BENEATH` would do the walk in one call, but it isn't on macOS, where these unit tests also run.

The first version opened every directory on the way with `O_RDONLY`, and review caught a regression in it. Opening a directory for reading needs its read bit, but walking through it on a path only needs the search (`x`) bit. Root doesn't care, but a rootless Bun unpacks as an ordinary user, and an image whose lower directory was `0311` would have failed to pull. On Linux the walk now uses `O_PATH`, a descriptor that's good for `*at` calls and nothing else, which asks only for the search bit. A directory is opened for reading only when we have to list it. The same rootless Bun can't remove anything from a `0555` directory either. There we chose to keep the entry, log a warning and carry on: the leftover is still inside the rootfs, and failing would refuse an image every other runtime runs. Any other error, such as a full disk, still fails the pull.

The same `0311` directory came back in December, through a dependency bump. `tar` 0.4.47 started setting a directory's modification time as it unpacked the entry, and it does that through the `filetime` crate. Built with a compiler older than 1.99, `filetime` sets times by opening the path: first for reading, which the missing read bit refuses, then for writing, which no directory allows. The test above failed on Linux in CI, and only there: root skips the check, and macOS and newer compilers set times by path. We now tell `tar` not to keep a directory's modification time (`entry.set_preserve_mtime(false)`), which is what 0.4.46 did. Little is lost: with a directory listed before its contents, as builders write them, unpacking the contents changes the time again. Files still get the time from their layer, and a test checks that, because tools inside images compare them (Python's bytecode cache, `make`).

Refusing every symlink has one visible effect. containerd follows symlinks that stay inside the root, so if an image has `lib -> usr/lib`, a whiteout written as `lib/.wh.foo` removes `usr/lib/foo` there and nothing here. We accept that. Builders take whiteouts from the overlay snapshot's upper directory, where the kernel has already resolved the link, so they write `usr/lib/.wh.foo`, the real path.

The second is order. The OCI image spec says a whiteout hides only *lower* layers. Builders put whiteouts before their siblings, but nothing forces them to, and a layer listing `d/new.txt` and then `d/.wh..wh..opq` would lose its own `new.txt` if we applied the marker blindly. So the unpacker records each path the current layer has written in a `LayerEntries` set, and a whiteout skips those (and keeps any directory with something from this layer inside it). containerd's applier makes the same choice. The alternative, reading each layer twice so whiteouts can run first, would decompress every layer twice.

`LayerEntries` wraps a `BTreeSet<PathBuf>`, and the "anything beneath this path?" question uses the set's ordering. `PathBuf` compares component by component, so everything under `a/b` sorts directly after `a/b` itself (and `a/b/c` sorts before `a/bc`). One range query answers it:

```rust
self.paths
    .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
    .next()
    .is_some_and(|first| first.starts_with(path))
```

`range::<Path, _>` is a *turbofish*: it names the generic type parameter by hand, here "look this up by `&Path`, not `PathBuf`". A `BTreeSet<PathBuf>` can be searched by `&Path` because `PathBuf` implements `Borrow<Path>`, the same trick that lets a `HashMap<String, _>` take a `&str` key. The tuple of `Bound`s is used instead of the shorter `path..` because the standard library's `RangeFrom<&T>` only works for sized `T`, and `Path` is unsized.

Removing a directory tree uses an explicit stack, not recursion, so a deeply nested image fails with an error instead of overflowing the thread's stack. Each pending name holds an `Rc<Dir>` of its parent: `Rc` is a reference-counted pointer, so siblings share one open descriptor, which closes when the last of them is done.

The tests `whiteouts_under_a_symlinked_parent_stay_inside_the_rootfs` and `whiteout_after_its_siblings_keeps_the_same_layer_entries` pin both rules. Each failed against the old path-based code.

### Content-addressed caching

Every blob is stored by its SHA-256 digest under `{store_root}/blobs/sha256/{hash}`. If the file already exists, we skip the download entirely. Tags always re-fetch the manifest (since `latest` might point to a new digest tomorrow), but if all the layers are already cached, the second pull only costs one HTTP request for the manifest.

### Going rootless

On Linux, runc normally requires root to create namespaces and set up cgroups. Rootless mode uses user namespaces instead: the kernel maps your unprivileged UID to UID 0 *inside* the container, giving the container process the illusion of being root without any actual privileges on the host. Reliaburger currently permits shared image generations in this mode only for read-only OCI roots. Writable image roots need the private OverlayFS lifecycle described in Chapter 5, which needs host mount privilege; rootless deployment therefore refuses them until we own an unprivileged snapshotter.

The `rootless::make_rootless` function adjusts an OCI spec for this:

```rust
pub fn make_rootless(spec: &mut OciSpec, _instance_name: &str) {
    // Add user namespace
    spec.linux.namespaces.push(OciNamespace {
        ns_type: "user".to_string(),
        path: None,
    });

    // Keep the network namespace; Chapter 3 attaches slirp4netns to it.

    // Map current user to container root
    let uid = nix::unistd::getuid().as_raw();
    spec.linux.uid_mappings = Some(vec![OciIdMapping {
        container_id: 0, host_id: uid, size: 1,
    }]);
    // ... gid_mappings and /sys adjustments
    spec.linux.cgroups_path = None; // no delegated user scope yet
    spec.linux.resources = None;    // limited workloads failed admission
}
```

Three things change from the root spec:

1. **User namespace added.** This is what makes rootless work. The kernel creates a new user namespace where UID 0 maps to your real UID.
2. **Network namespace retained.** Chapter 3 attaches `slirp4netns` to the container PID. Removing the namespace would silently give the workload the host network instead.
3. **`/sys` becomes a bind mount.** Mounting `sysfs` requires `CAP_SYS_ADMIN`, which we don't have outside the user namespace. A read-only bind mount of the host's `/sys` works instead.
4. **The rootful cgroup path disappears.** Writing an invented `user.slice` path doesn't create delegation; it just makes runc fail with `permission denied`. Admission already rejects rootless workloads which request resource limits.

The `OciIdMapping` type is new in our OCI spec:

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciIdMapping {
    #[serde(rename = "containerID")]
    pub container_id: u32,
    #[serde(rename = "hostID")]
    pub host_id: u32,
    pub size: u32,
}
```

The `serde(rename)` attributes match the OCI runtime spec's JSON field names. Without them, Rust's snake_case field names would produce `container_id` instead of `containerID`, and runc would reject the spec.

### Wiring it together

`RuncGrill` now has an `ImageStore` and a `rootless` flag. When `create()` is called, it checks whether the spec's `root.path` looks like an image reference (doesn't start with `/` or `.`). If it does, it pulls and unpacks the image, then symlinks the resulting rootfs into the bundle directory:

```rust
if looks_like_image_ref(&spec.root.path) {
    let rootfs = self.image_store
        .pull_and_unpack(&spec.root.path).await?;
    tokio::fs::symlink(&rootfs, bundle_dir.join("rootfs")).await?;
    spec.root.path = "rootfs".to_string();
}
```

The `detect_runtime()` function now auto-detects rootless mode and configures paths accordingly. Non-root users get `~/.local/share/reliaburger/` for images and bundles; root uses `/var/lib/reliaburger/`.

### Doing what the image says

For a long time we pulled the layers and threw the config blob away. Every container ran the app's `command`, with the app's `env`, in `/`, as uid 65534. That works for a test image you built yourself. Now try the official Redis image. Its config says:

```json
{"Entrypoint": ["docker-entrypoint.sh"], "Cmd": ["redis-server"],
 "Env": ["PATH=...", "REDIS_VERSION=8.8.0"], "WorkingDir": "/data"}
```

With no `command`, runc had nothing to run. With one, the entrypoint script never ran, `REDIS_VERSION` was missing, and the process couldn't write to `/data`. Podinfo's image says `"User": "app", "WorkingDir": "/home/app", "Cmd": ["./podinfo"]`, a relative path that only works from the right directory. Almost every public image leans on at least one of these fields, so a Kubernetes manifest that runs fine on a real cluster fell over on ours.

The fix is to do what Kubernetes does. The app's `command` replaces the image's `Entrypoint` (and drops its `Cmd`); the app's `args` replaces `Cmd`; the image's `Env` goes underneath the app's, so the app wins a clash; the image's `WorkingDir` and `User` apply unless the app sets `working_dir` or `run_as_user`. The rule for the argv is small enough to read at a glance:

```rust
process.args = if overrides.command.is_empty() {
    let cmd = if overrides.args.is_empty() { &image.cmd } else { &overrides.args };
    image.entrypoint.iter().chain(cmd).cloned().collect()
} else {
    overrides.command.iter().chain(&overrides.args).cloned().collect()
};
```

`if` is an expression in Rust, so both branches produce the new argument vector and we assign it once. `.iter().chain(other)` walks one sequence and then the next without building an intermediate vector (think `itertools.chain` in Python). `.cloned()` turns the borrowed `&String`s into owned `String`s, and `.collect()` gathers them into whatever type the left-hand side needs, here a `Vec<String>`.

Where does `overrides` come from? Only runc unpacks images itself, so only runc can read the config. The spec generator can't resolve anything yet: it doesn't have the image. So it records what the app asked for in a field the OCI spec doesn't have, `OciProcess::overrides`, and runc resolves it after the pull:

```rust
let Some(overrides) = process.overrides.take() else {
    return Ok(());
};
```

`Option::take()` moves the value out and leaves `None` behind. That does two jobs at once: we own the overrides without cloning them, and the field is empty by the time we write `config.json`, so runc sees a pure OCI document. A `None` means the process is already final, which is how our hand-built test specs keep working.

The config blob decides what runs, and as whom, so it has to be the bytes we verified. The direct pull path already checks the config against the digest in the manifest before it fetches a single layer; `pull_and_unpack` now returns that parsed config alongside the rootfs in a `PulledImage`. The cluster path (Pickle and its peers) hands back the config blob's path and digest, and we hash the file again before parsing it. It's a few kilobytes. We'd rather pay for the hash than trust a file on disk.

The `User` field needs one more step. `"app"` is a name, and names live in the image's `/etc/passwd`. We read that file from the unpacked image, but the image controls its own symlinks: `/etc/passwd -> /etc/shadow` must mean the image's shadow file, not the host's. So `resolve_in_root` walks the path one component at a time, restarts absolute link targets from the image root, and never lets `..` climb above it, the way the kernel would inside the container.

### Root, but not really

Honouring `User` raises an awkward question. Neither Redis nor nginx sets a user, which means root. Their entrypoints rely on it: Redis `chown`s `/data` and then drops to the `redis` user with `gosu`; nginx binds port 80 as root and starts its workers as `nginx`. Keep running everything as 65534 and a large slice of the Kubernetes ecosystem won't start. Run them as real root and a container escape owns the node.

The answer is a user namespace. We already met one for rootless mode, where it maps your uid to root inside the container. Rootful containers now get one too, with a bigger mapping: container ids 0 to 65,535 map onto host ids 2,000,000,000 to 2,000,065,535. Inside, Redis is root and can `chown` and `setuid`. Outside, it's uid two billion, which owns nothing on the node.

```rust
pub const HOST_ID_BASE: u32 = 2_000_000_000;
pub const CONTAINER_ID_COUNT: u32 = 65_536;
```

The underscores are just digit separators, like `2_000_000_000` in Python. We picked two billion because it sits above systemd's container range and below its dynamic ranges near 2^31, so it collides with neither `/etc/subuid` allocations nor systemd-nspawn.

With the namespace comes Docker's default capability set: `CAP_CHOWN`, `CAP_SETUID`, `CAP_NET_BIND_SERVICE` and a handful more. Inside a user namespace a capability only acts on what the namespace owns, so these let an entrypoint manage its own files and processes without any say over the host's.

Three details make it actually work. First, the files. Container root is host uid 2,000,000,000, and the unpacked image was owned by host root, which the namespace doesn't map at all. So the image store shifts ownership once, at unpack time: a file owned by uid 999 in the layer is owned by 2,000,000,999 on disk, and any directory the unpacker invents goes to container root. `chown` quietly clears set-uid bits, so we put the mode back afterwards (which is why Chapter 10 closes the unpacked tree to other local users). Every container on a node shares this one range (like Docker's `userns-remap`), which is what keeps the unpacked image cache shareable. Per-container ranges would need idmapped mounts for every rootfs, and we don't need that yet.

Putting the mode back is where an image once reached the host. `chown` has a no-follow twin, `lchown`, but `chmod` doesn't, so the shift skipped `set_permissions` for symlink entries. It decided that from the tar header, and a *hard link* entry can make a symlink too. Hard-linking a symlink copies the link itself, text and all, and the text resolves from wherever the new name sits. An image with `d/a -> ../etc/shadow` points inside the rootfs, so the `tar` crate's check lets `h`, a hard link to `d/a`, through. At the top of the rootfs, though, `h`'s `../etc/shadow` climbs out of it to the host's file, and the shift then set that file's mode to whatever the layer asked for, setuid bits included. The shift now asks the disk with `symlink_metadata` rather than trusting the header, and `a_hard_linked_relative_symlink_cannot_change_a_host_files_mode` in `src/grill/image.rs` builds exactly that layer. Its neighbours try the other classic tricks, a symlink to a host directory followed by a file under it, `../` and absolute names, hard links to host files, a file or directory over a symlink, and check that the host side of the temporary directory is left alone. The `tar` crate already refuses all of those; the tests keep it that way.

Second, `/sys`. The kernel only lets a user namespace mount a fresh `sysfs` if it also owns the network namespace, and ours was created by the node beforehand. Rootless mode already had the answer, a read-only bind of the host's `/sys`, so both paths share it now.

Third, port 80. For the same ownership reason, container root has no `CAP_NET_BIND_SERVICE` over its network namespace. When we create the namespace we set `net.ipv4.ip_unprivileged_port_start=0` inside it, as Docker does. The namespace holds one container, so there's nobody to impersonate on a low port.

The destructuring assignment in the user resolution is worth a glance, because it's newer Rust:

```rust
if let Some(run_as_user) = overrides.user {
    (uid, gid, home) = by_id(run_as_user)?;
}
```

`by_id` is a closure that returns a `Result` of a three-element tuple. Assigning a tuple to existing `mut` variables in one go works the way it does in Python or Go (`uid, gid, home = ...`). Rust only allowed it on plain assignment, not just in `let`, from version 1.59.

### Confining what root can ask for

A user namespace stops container root being host root, but that's all it does. Until 0.3.4 it was the only barrier: the November 2026 audit found that a container could call any system call the kernel offers a user namespace (`keyctl`, `bpf`, `io_uring_setup`, `userfaultfd`, `unshare`), that a set-uid binary could still raise privileges inside it, and that the read-only bind of the host's `/sys` showed every container the node's whole cgroup tree: every namespace, app and instance, with its memory and CPU use (#2402). The design doc said a seccomp profile was applied. Nothing in the spec types could even hold one.

Now `userns::apply` adds four things. The OCI spec has a field for each, so first the types grew:

```rust
pub struct OciLinux {
    // ...namespaces, resources, mappings, sysctls, devices
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seccomp: Option<OciSeccomp>,
    #[serde(rename = "maskedPaths", default, skip_serializing_if = "Vec::is_empty")]
    pub masked_paths: Vec<String>,
    #[serde(rename = "readonlyPaths", default, skip_serializing_if = "Vec::is_empty")]
    pub readonly_paths: Vec<String>,
}
```

`noNewPrivileges` on the process is a `bool` skipped when false, with `skip_serializing_if = "std::ops::Not::not"`: `Not::not` is the function behind the `!` operator, so serde calls `!value` and leaves the field out when that's true. Every new field has `#[serde(default)]`, so a runtime intent written before them still loads.

The seccomp filter is the interesting one. We could have written our own list, and an earlier design-doc draft did: a dozen calls to block. A deny-list is the wrong shape. It misses every call the kernel adds after you wrote it, and `io_uring` alone has been the source of a steady run of privilege escalations since 2020. Docker and containerd use an allow-list of about 370 calls, maintained against real images for a decade, and that's what we ship, copied unchanged from Moby's `seccomp/v0.3.0` profile into `src/grill/seccomp_default.json`. Writing our own allow-list would only find, one bug report at a time, the images Docker runs and we don't.

The file goes into the binary with `include_str!`, and it's parsed once:

```rust
const MOBY_DEFAULT_PROFILE: &str = include_str!("seccomp_default.json");

fn moby_profile() -> Result<&'static MobyProfile, SeccompError> {
    static PROFILE: OnceLock<Result<MobyProfile, String>> = OnceLock::new();
    PROFILE
        .get_or_init(|| {
            serde_json::from_str(MOBY_DEFAULT_PROFILE).map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| SeccompError::Profile(error.clone()))
}
```

`OnceLock` stores whatever the first caller's closure returns, here a `Result`, and hands every later caller a reference to it. `.as_ref()` turns `&Result<MobyProfile, String>` into `Result<&MobyProfile, &String>`, so we can borrow the profile out without moving it from the static. The `'static` in the return type is the lifetime of anything a `static` holds: the whole run of the program, so the caller can keep the reference as long as it likes.

Moby's file isn't in the OCI format. Each rule may say it applies only on some architectures or only to a container holding some capabilities: `mount` and `unshare` are allowed only with `CAP_SYS_ADMIN`, `reboot` only with `CAP_SYS_BOOT`. `default_profile` does what Docker does at container start: keep the rules for this machine's architecture and the container's capability set, and drop the conditions. That's also how a runtime knob (#1122) that adds a capability works: `knobs::apply_to_spec` rebuilds the filter from the new capability set, so asking for `CAP_SYS_ADMIN` brings `mount` with it, as `docker run --cap-add` does. Without that the knob would grant a capability whose calls still failed.

The other three are short. `noNewPrivileges` sets the kernel's `no_new_privs` bit, after which no set-uid binary or file capability raises the process's privileges. An image that starts as a non-root user and runs `sudo` breaks; an image that starts as root and drops with `gosu`, as Redis's does, doesn't notice. Masked paths hide `/proc/kcore`, `/proc/keys`, `/sys/firmware`, `/sys/kernel/security` and the rest of Docker's list (plus `/sys/fs/bpf`, where the node pins its eBPF maps), and read-only paths cover `/proc/sys` and `/proc/sysrq-trigger`. Finally a cgroup namespace: runc creates one, and a `cgroup` mount after the `/sys` bind covers `/sys/fs/cgroup` with the container's own cgroup as its root. Mount order matters here, since runc mounts in order and a mount under `/sys` that came first would vanish beneath the bind.

The first `make test-linux` run broke every shared-runc job, with the helper reporting `ENOENT` for each task. Chapter 17's executor starts a task with `clone3(CLONE_INTO_CGROUP)` straight into a *sibling* of its own cgroup, and the kernel refuses a target outside the caller's cgroup namespace, with "no such file" rather than "permission denied". So the executor gets no cgroup namespace, and its `/sys/fs/cgroup` is masked instead: Bun already hands it the task cgroup as a file descriptor, so it never needed the path.

`runc_container_runs_under_seccomp_without_new_privileges` (`make test-linux`) checks the result from inside: PID 1's `/proc/1/status` shows `Seccomp: 2` (filtering) and `NoNewPrivs: 1`, `/sys/fs/cgroup` lists the container's own `cgroup.procs` and no `reliaburger` tree, `/proc/kcore` reads as empty, and `unshare -U` fails. The Redis and nginx tests and the shared-runc executor suite run under the same filter.

### Testing image pulling

The unit tests for `ImageReference::parse` and layer unpacking run unconditionally. They create synthetic gzipped tarballs in temp directories and verify that whiteouts, symlinks, and multi-layer ordering work correctly.

The OCI protocol integration tests run against an in-process, digest-pinned registry fixture.
The fixture serves a small synthetic manifest, config and compressed layer over loopback, so
the tests can verify manifest fetching, digest checks, unpacking and cache reuse without a
mutable Docker Hub tag or network access. The real runc acceptance remains a separate
provisioned Linux suite because its promise is runtime execution, not registry protocol.

The image-config rules are pure functions over a parsed config and a scratch rootfs, so
`image_config`'s unit tests cover every combination of `command`, `args`, env, working
directory and the `User` forms (`app`, `100`, `100:50`, `app:staff`, an unknown name, a
passwd symlink that points at the host) on any machine. The user namespace mapping is
unit-tested the same way. Two provisioned-Linux tests then run the real thing, pinned by
digest: Redis with no `command` must reach "Ready to accept connections", show
`REDIS_VERSION`, run in `/data`, drop `redis-server` to uid 999 and map container root to
2,000,000,000; nginx must answer on port 80 while every one of its processes has a host uid
of at least two billion.

## Surviving our own crash

Run `relish apply`, then `kill -9` Bun halfway through. What's left on the machine? Maybe a network namespace. Maybe a half-written bundle. Maybe a `runc run` that's still busy starting your container. When Bun comes back, it has to answer two questions: what did I leave behind, and is any of it still moving?

A PID written to a file answers neither. The process might have exited, and Linux might have handed the same number to your database. Our first Runc implementation spawned `runc` as Bun's own child and wrote the PID down afterwards, so every crash window lived in the gap between those two steps. We patched a few windows one at a time before admitting the shape was wrong. Now every Runc container goes through the same *owned* lifecycle, built from three ideas.

**Write the intent down first.** Before Bun touches the kernel, it records the original request (the OCI spec as the user gave it, before image and network preparation rewrite it) together with the runtime configuration that gives it meaning: bundle directory, runc state directory, image cache, rootless or not. Each attempt gets a random *generation* ID, so two attempts that reuse the instance name `default__web-0` can't be mistaken for each other. The record lands in a private staging directory, gets synced, and only then is renamed into place. Its lifecycle is a small enum:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum IntentPhase {
    /// Preparation or execution may have created resources; absence is unproven.
    Owned,
    /// New workload mutations are fenced while commands and resources retire.
    Retiring,
    /// The runtime confirmed every command and resource retired.
    Retired {
        /// Actual workload exit code, when known independently of cleanup.
        exit_code: Option<i32>,
    },
}
```

Like `DetectedRuntime::Runc` earlier, `Retired { exit_code: Option<i32> }` carries a named field, a tiny struct living inside the enum. C would need a tagged union and discipline; here the compiler won't let you read `exit_code` unless you've matched `Retired`. The serde attribute `tag = "state"` picks the JSON shape, `{"state": "retired", "exit_code": 0}`, rather than serde's default of nesting the variant name as an object key. `deny_unknown_fields` makes a record with a typo or an extra field fail to load instead of loading half-understood.

Read the phases as: `Owned` means cleanup is still owed, `Retiring` means cleanup has started and nothing new may begin, and `Retired` means Bun has proof everything is gone. Only a `Retired` generation may be replaced. Recovery refuses a live intent whose recorded configuration differs from the current one (a changed runc binary or state directory would make a surviving container look absent), and the error names the instance so you know what to stop first. We originally applied that check to retired records too, which meant that changing the DNS resolver stopped Bun from starting once any container had ever run. A retired generation owns nothing, so it's exempt now.

The V02 soak found the same mistake one phase earlier. When a rollout stops an instance whose address discovery still holds, its intent sits in `Retiring` until the withdrawal is confirmed. Adoption treated that as "needs recovery first" and returned an error, and Bun exits on an adoption error. So any restart in that window (a graceful `systemctl restart`, a SIGKILL, a reboot) left Bun crash-looping for good, and two such nodes lost the council. A `Retiring` generation will never run again, so adoption now finishes its cleanup, keeps the held address until the caller releases it, and moves on. `restart_recovers_a_retiring_generation_that_still_holds_its_address` fails on the old code and passes on the new.

An external tester then hit the same message on their own Ubuntu servers (issue #241). The binary on the node turned out to predate the fix, but their report raised a case we'd never tested: a unit without `KillMode=process`. systemd's default, `KillMode=control-group`, sends SIGTERM and then SIGKILL to every process in Bun's cgroup, and that includes the runtime owners Bun started. The container itself lives in its own cgroup, so the question is what the next Bun sees. `restart_after_unit_cgroup_stop_recovers_a_running_generation` and `..._a_retiring_generation` rebuild that stop for real: the test creates a stand-in unit cgroup, starts the fixture inside it, signals every member the way systemd does and writes `1` to `cgroup.kill`. Then a fresh runtime adopts. Both cases start cleanly, retire the generation and keep discovery's address held until the original reference releases it. Put the old adoption check back and the retiring case fails with the exact error from the issue.

**Hold a lock for as long as you act.** A Tokio mutex coordinates tasks inside one Bun. It can't coordinate the Bun that died with the one that replaced it. So each instance has a lock file, and anyone who wants to act on a generation must first *claim* it: take an exclusive lock on that file, then re-read the journal and check that the generation is still the one they expected. The lock lives inside the claim (`src/grill/runc_intent.rs`) and is released by `Drop`:

```rust
pub struct IntentClaim {
    journal: IntentJournal,
    instance: InstanceId,
    record: Option<RuntimeIntent>,
    _lock: FileLock,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}
```

`Drop` is Rust's destructor trait. The compiler calls `drop` when the value goes out of scope, including when a `?` returns early with an error, so no path out of a function can forget to unlock. Go would need a `defer`; C would need discipline again. Dropping an `IntentClaim` drops each of its fields, so the lock goes with the claim. The leading underscore in `_lock` tells the compiler we keep the field only for its `Drop`, so it doesn't warn that nobody reads it. `FileLock` lives in `src/file_lock.rs`, and every file lock in Bun goes through it: this claim first had a guard type of its own, and Chapter 9's "Resume the operation, don't create a second cluster" tells how eight such guards became one. We never delete the lock file, because a second process could then lock a fresh file under the same name while the first still holds the old one.

The methods that write to the journal take the claim by value and hand it back: `pub async fn retire(mut self, exit_code: Option<i32>) -> io::Result<Self>`. Taking `self` rather than `&self` *moves* the claim into the function, and from there into the `spawn_blocking` worker doing the write. If the async caller is cancelled mid-write, the worker still owns the lock until the write finishes. Ownership, not convention, keeps the lock alive.

**Let something else own the process.** Every command Runc runs, from the long-lived `runc run` launcher to a two-second `ip link add`, starts under an independent *process owner*: a small Bun helper process that outlives Bun. The owner records the child's identity on disk before opening an execution gate that lets the command actually start. It holds its own lock file for its whole life, makes itself the subreaper so orphaned grandchildren come back to it, and is the only thing that ever reaps or signals the child. Bun talks to it over a private Unix socket. If Bun can take an owner's lock, the owner is gone, and an owner that vanished without recording a result is an error, never "probably finished". A timed-out wait means "still running", and the command stays on the books until its owner confirms it has retired.

That socket conversation once panicked a Bun that had already shut down cleanly. Bun's owner bookkeeping takes file locks, so it runs in `tokio::task::spawn_blocking`, which hands a closure to a separate pool of threads where blocking is allowed. Inside it, `request` borrowed the runtime back with `Handle::current().block_on(...)` so it could put a Tokio `timeout` around the connect, write and read. Tokio's shutdown order is what broke it: when the runtime is dropped, async tasks are dropped first, then the timer stops, and only then does Tokio wait for blocking threads to finish. A status request still running at that moment registered a timer on a stopped driver, and Tokio panics with "A Tokio 1.x context was found, but it is being shutdown". It happened once in a jobs soak, during a graceful stop. The request now uses a plain `std` Unix socket instead. A nonblocking `connect` still fails at once on a full backlog, and socket read and write timeouts, plus one overall deadline, replace the Tokio timer. The code that runs on a blocking thread no longer needs the runtime at all, and a test calls it from a thread that has no runtime.

`relish exec` and exec health checks use the same machinery. Each exec gets a helper owner of its own, in an `exec-*` directory inside its workload owner's, and the command's output used to go straight into two files there. The 1 MiB limit was checked only when the files were read back, after the command had finished. A command that printed a lot wrote gigabytes to the node's disk first, for up to five minutes, and then the caller got an error and none of the output ([#2392](https://github.com/reliaburger/reliaburger/issues/2392)). `exec_output_file_never_grows_past_its_limit` in `tests/process_recovery.rs` runs `yes` for two seconds and watches the file: on the old code it reached 4 GB.

A workload's own output can't move off files: [Chapter 14](14-changing-the-tyres.md) explains how a pipe whose reader dies kills its writer with SIGPIPE. An exec is different. Its command is short-lived and its helper retires it anyway, so the helper hands the command pipes and drains them itself:

```rust
let (source, sink) = std::io::pipe()?;
fcntl(&source, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
```

`std::io::pipe` returns the two ends as owned values, `PipeReader` and `PipeWriter`, each closed when it's dropped and marked close-on-exec, so no other child inherits them. The writer becomes the command's stdout through `Stdio::from(sink)`. The reader is non-blocking, because the helper is a single-threaded loop that mustn't stall on a quiet command. Each turn, `OutputDrain::drain` copies what the pipe holds into the file, up to 1 MiB plus one byte, and throws away the rest. It keeps reading past the cap, or the command would block on a full pipe and never finish. The extra byte is the evidence that there was more. When Bun reads the files back, it returns the first mebibyte with `[output cut at 1 MiB]` as the last line, rather than an error. The in-process path that tests use reads its pipes with the same cap, and `runc exec`, which runs under the same helper, behaves the same way.

There's one owner per workload, so whatever an owner costs, a busy node pays 500 times. Its loop used to look at everything (new clients, the child, adopted orphans, exec helpers) and then sleep for 10 ms, for as long as the workload ran. An idle owner woke 187 times in two seconds in `an_idle_owner_does_not_wake_on_a_timer`, which counts its voluntary context switches in `/proc/<pid>/status`. At 500 apps that's 50,000 wake-ups a second spent finding nothing to do, and it keeps a small CPU like a Wyse 3040's out of its deeper idle states ([#2447](https://github.com/reliaburger/reliaburger/issues/2447)).

The owner can't just block on one thing, because the things it waits for arrive in different ways. A client arrives on the listening socket and output arrives on a pipe, and those are file descriptors that `poll(2)` can wait on together. A child's exit and a cancellation arrive as signals, SIGCHLD and SIGTERM, which no file descriptor reports. The classic answer is the *self-pipe trick*: the owner opens a socket pair, and the signal handler writes one byte to it. Now a signal is a readable descriptor too:

```rust
pub(super) extern "C" fn wake(_: nix::libc::c_int) {
    let saved = nix::errno::Errno::last_raw();
    let sender = WAKE_SENDER.load(std::sync::atomic::Ordering::Relaxed);
    if sender >= 0 {
        unsafe { nix::libc::write(sender, b"!".as_ptr().cast(), 1) };
    }
    nix::errno::Errno::set_raw(saved);
}
```

A signal handler can interrupt the program anywhere, even halfway through a `malloc`, so it may only make *async-signal-safe* calls. Loading an atomic integer and calling `write(2)` are safe. Allocating, locking or printing aren't. `extern "C"` gives the function the C calling convention the kernel uses to call it, and the descriptor lives in a `static AtomicI32` because a handler can't capture anything: it's a plain function, not a closure. It saves and restores `errno` because the code it interrupted may be about to read its own. The sending end is non-blocking. If the channel is full a wake-up is already pending, so a failed write loses nothing.

The loop drains the channel *before* it looks at anything, then looks, then calls `poll` on the listener, the channel and any output pipes. A signal that lands while it's looking leaves a byte behind, so the next `poll` returns at once. Drain after looking instead, and that byte would be swallowed with the work it announced still undone. While an exec is in flight or the workload is retiring, the loop keeps its 10 ms tick, since those paths are written as polling state machines. Otherwise it waits up to five seconds, as a safety net: a missed wake-up delays work, but can't lose it. Linux has a neater tool for the child alone, `pidfd_open`, a descriptor that turns readable when one process exits. But orphans the owner adopts as subreaper raise SIGCHLD too, and macOS has no pidfd, so one handler covers both. The same test now sees the idle owner wake no times at all in two seconds (three runs in the Lima VM, against 187 before), and `an_owner_sees_its_workload_exit_promptly` checks that a workload's exit still reaches Bun at once.

With those three pieces, restart becomes a matter of reading and checking. For each instance, Bun finds its *adoption record* (its own note of what it was running: spec, PID, process start time, log location). `owned_adopt` claims the generation and cross-checks everything:

```rust
let intent = context.intent().await?;
if intent.spec != adoption.oci_spec /* || ...runtime and container ID... */ {
    return Err(io::Error::other("runtime intent conflicts with adoption record"));
}
if matches!(intent.phase, IntentPhase::Retired { .. }) {
    return Ok(false);
}
let Some(CommandState::Running { pid: launcher_pid }) =
    context.role_state(RuntimeRole::Launcher).await?
else {
    runtime.owned_cleanup(&id, &context).await?;
    return Ok(false);
};
```

`matches!` is a macro that returns `true` if a value fits a pattern; `{ .. }` means "ignore the fields". `let Some(...) = ... else { ... }` is *let-else*: if the pattern matches, its bindings (`launcher_pid` here) stay available for the rest of the function; if not, the `else` block runs and must leave the function. A launcher that isn't running gets cleaned up rather than adopted. After this excerpt, the launcher's PID and start time must agree with the adoption record.

What "start time" means took us three tries. The kernel stores a process's start as clock ticks since boot (field 22 of `/proc/<pid>/stat`), and that number never changes. Our first version asked the `sysinfo` crate, which adds the boot time to get seconds since 1970. The kernel doesn't store the boot time, though. It works it out as "now minus uptime", so every time NTP steps the wall clock, the boot time moves with it. The first symptom was an exact comparison refusing a healthy container after a one-second correction, so we allowed two seconds either way. Then the 0.1.5 release soak ran three Lima VMs whose guest agent stepped the clock back about 120 ms every ten seconds. Twenty minutes of that moved the boot time back 17 seconds. Every adoption record on the node then looked 17 seconds too late, and Bun refused to start. A tolerance can't fix a drift that keeps growing. So on Linux we now read the tick count ourselves and compare it exactly:

```rust
fn stat_start_ticks(stat: &str) -> Option<u64> {
    let (_, fields) = stat.rsplit_once(')')?;
    fields.split_whitespace().nth(22 - 3)?.parse().ok()
}
```

The command name in field 2 sits in parentheses and can contain spaces and `)` itself, which is why we split at the *last* parenthesis (`rsplit_once`). The state is then the first field (field 3), so the start is `nth(19)`. A tick count resets when the machine boots, so every adoption record now also stores the boot ID (described below), and a record from another boot never matches.

The same incident fixed what happens on a mismatch. The check used to return an error, and Bun refuses to start on any adoption error, so one stale record took every workload on the node down. The process owner is the authority on which launcher runs this generation. A record that names a different process is therefore just out of date, so adoption now cleans the generation up and returns `Ok(false)`, and the instance starts again like any other that wasn't adopted.

The 0.2.8 release gate found the same mistake in the next check down ([#1849](https://github.com/reliaburger/reliaburger/issues/1849)). Besides the PID, the adoption record names the launcher's log files, and adoption compared that with the log stem bound in the generation. A mismatch returned an error. In the soak, Bun was SIGKILLed one second into a rollout, came back and adopted everything, and a minute later the node lost power for 25 seconds. The record and the launcher binding are written at different moments, and the page cache that held one of them was lost. Every Bun after that exited at startup with "adoption log identity conflicts with runtime generation", over 500 times, and the node never rejoined. Either way round the record is stale: if it names logs the generation never bound, the record is newer, and if it names none, or another launch's, the generation is newer. So adoption treats it like a record that names another process. It retires the generation, says so on stderr and returns `Ok(false)`, and the instance is rescheduled. It also checks for a `Retired` or `Retiring` generation before comparing logs, because a sealed generation's logs don't matter. `a_record_and_generation_split_by_a_power_cut_retire_and_others_still_adopt` builds both orders on disk, beside a healthy instance that must still adopt, and the reboot qualification (`scripts/release/qualify-oci-reboot.sh`) now carries a split record across a real power cycle. On the old code the first fails with the exact error from the gate. The rule we keep relearning: on startup, a record that disagrees with the runtime's own evidence describes the past, and the cure is to retire it, never to stop the node.

Two checks one level up, in Bun's startup preflight, still stopped the node ([#1852](https://github.com/reliaburger/reliaburger/issues/1852)). Before adopting anything, `reconcile_runtime_launches` in `src/bun/agent/records.rs` pairs each adoption record with the runtime's list of launches. A record with no launch, or one whose spec conflicts with its launch, returned an error, so one half-written record cost the whole node rather than one instance. A spec conflict now gets the treatment a launch with no record already got: the launch is what the runtime actually runs, so it's fenced (killed if it's still running) and retired, and the record goes with it. A record with no launch needs more care. Nothing in the runtime owns its process, so Bun can't kill it by generation. That's only safe to retire when the record's boot ID differs from the current one, which proves the process died with the old boot (see below). Within the same boot the check still refuses startup, because a process might be running with nothing tracking it. `reconcile_runtime_launches` now returns the set of records it retired, and the adoption loop skips them. That's a `HashSet<String>`, Rust's hash set; `contains` is the membership test. The tests, `a_record_from_an_earlier_boot_with_no_runtime_launch_is_retired`, `a_record_from_this_boot_with_no_runtime_launch_still_refuses_startup` and `a_record_conflicting_with_its_runtime_launch_is_retired_and_the_launch_fenced`, each put the broken record next to a healthy one that must still adopt.

One question remains: did the *machine* restart? Kill Bun and the container can keep running. Reboot Linux and it can't. Every intent and owner record stores the kernel's boot ID from `/proc/sys/kernel/random/boot_id`, a random UUID that changes on every boot. A different boot ID proves that every process from the old record is dead, so recovery records the execution as interrupted with no exit code and removes the stale runc state directly. It never passes the old PID to `runc delete --force`; that number might belong to something else by now.

All this paperwork has to go somewhere when an instance goes for good. A retired generation keeps its intent record, its owner directory and, on a node that mixes containers with host processes, a small route file saying which runtime ran it. That's deliberate: the record is the proof that nothing still runs. But for a long time nothing ever deleted it. Delete an app, scale it down or roll it to a new version, and each retired instance left its files behind, forever. `Grill::forget_retired` deletes them, and it refuses to delete anything while the generation could still own a process or an address. Batch executors learned to call it in [Chapter 17](17-a-million-jobs.md). App instances didn't, until [#738](https://github.com/reliaburger/reliaburger/issues/738). The agent now calls it once the supervisor has let an instance go, which happens when its app is deleted, when a scale-down or a rollout retires it, and when startup retires a launch it won't adopt. A `relish stop` doesn't count, because its stopped replicas stay owned until the next apply rolls over them, and an adopted instance keeps its files.

The call runs in its own task, so a slow disk never holds up an agent turn. Couldn't it race a new deploy of the same name, since `default__web-0` comes back the moment you apply the app again? It can, and that's fine. The runtime takes the instance's lifecycle lock and checks that the generation it's about to delete is the same retired one it saw, so a successor that got there first wins and keeps its files. If the delete is refused or Bun crashes halfway through, the files describe a retired launch with no adoption record, which the next start retires and forgets. `tests/process_recovery.rs` checks all of this against the real process runtime: deleting an app and scaling one down both empty its `process-owners` directory, and a restart keeps the adopted instance's journal while forgetting the one that died.

Init containers were the awkward case, and #738 left them out on purpose. An initialiser runs as `default__web-0__init-0`, exits, and the deploy worker reads its exit code from the runtime's journal. Delete the app and apply it again straight away, and the new initialiser gets exactly the same name. Now the late forget from the deletion can arrive after the new initialiser has exited, when it's retired too, and delete the journal before the worker has read its exit code. The lifecycle lock doesn't help: the successor is retired, so as far as the runtime can tell it's fair game. The deploy then fails with "stopped without an exit code" for an init container that succeeded.

The fix ([#850](https://github.com/reliaburger/reliaburger/issues/850)) is to say which generation you mean. The worker asks the runtime for the initialiser's generation (`Grill::launch_generation`) right after creating it and hands it to the loop, which keeps it next to the parent. When the parent retires, the agent calls `Grill::forget_retired_generation` with that generation, and the runtime refuses unless it's still the current one. A successor has a fresh generation, so it keeps its journal however late the forget arrives. The agent test for it parks the forget inside the mock runtime and releases it at the worst moment, between the redeploy's create and its exit-code read.

Testing the same thing against the real process runtime turned up a second race, older than either fix and nothing to do with init containers. Delete an app, apply it again at once, and the redeploy's `create` failed with "No such file or directory". The process runtime prepares a new generation in two steps: it reads the old generation, then takes the identity's locks and replaces it. The forget could take those locks first and move the whole directory away, so the second step woke up holding the lock of a directory that no longer existed. Nothing owns the identity at that point, so `prepare` now simply starts again from nothing, as it would on a fresh node, and only gives up after three attempts. `tests/process_recovery.rs` deletes an app with an init container, redeploys it straight away and deletes it again, and checks that both journals go.

"Runs in its own task" had one more consequence, and it took a CI flake to find it ([#877](https://github.com/reliaburger/reliaburger/issues/877)). Startup adoption walks the node's records one by one. When it retires a launch it won't adopt, it spawns the forget and moves on to the next record, and on a cluster node that next record starts by reading the runtime's whole inventory. The inventory lists the `records` directory, then reads each entry it found. If the forget renames an entry away between those two steps, the inventory used to find a name with nothing behind it, call that corruption, and refuse. Bun refuses to start on any adoption error, so a node in the middle of an upgrade exited instead of coming back. On CI it took down one node of the three-node upgrade-and-rollback qualification test, which then waited a minute for an upgrade that never settled.

The forget isn't wrong to run there, and the inventory isn't wrong to be strict about corruption. It just had the wrong idea of what a vanished record means. Only a forget removes a published record, it only does that to a retired generation, and it renames the whole directory away in one step. So a record that disappears mid-read owned nothing, and the inventory now leaves it out, exactly as it would have a moment later. A directory that's still there but has no readable intent in it is still corruption, and still refuses. The process runtime's owner inventory had the same gap and got the same fix. `record_forgotten_after_enumeration_is_absent_from_the_inventory` and its process twin list a retired record, forget it, then read what they listed.

The single-instance status read had it too, and another flake found it ([#2032](https://github.com/reliaburger/reliaburger/issues/2032)). `ProcessControl::status_if_present` checks that the owner's directory exists and then reads its journal. A reader in another process, such as a test's own `ProcessGrill` looking at the same data directory while a restarted Bun forgets the initialiser it just retired, could pass the first check and then lose the journal with the directory, and the read failed with "No such file or directory". It now treats that the way the inventory does: if the journal is missing because the whole directory has gone, the owner was forgotten and the answer is "not found"; if the directory is still there without its journal, that's corruption and it refuses. `optional_status_reads_a_generation_forgotten_under_it_as_absent` runs three readers against a forget a hundred times; before the fix it failed within the first thirty.

All of this is careful about flushing, and on one disk that care turned out to be expensive ([#2628](https://github.com/reliaburger/reliaburger/issues/2628)). The Wyse appliance runs on eMMC under Btrfs, and there a flush (`fsync`) isn't one small write: it commits a log tree, its metadata twice over and the superblock. We measured about 70 KiB for the smallest flush, and about 200 KiB for a temporary-file-and-rename. A cron job that ran once a minute made its node write four times what the others did. Most of that was the executor's setup and teardown, and each `ip`, `nft` and `runc` call in it is an owned command with its own published directory and journal. So we asked which flushes protect against a crash and which only feel safe. Two of them only felt safe. Deleting a retired command, or a forgotten generation, happens after the rename that took it out of the inventory has been flushed. If a crash undoes the deletion, what comes back is garbage that nothing reads, and the next pass deletes it again. So the deletion isn't flushed any more, and neither is an empty pass, which used to flush the garbage directory before every single command. The other was in `start`. It flushes the owner directory again in case the preparer died between its rename and its flush. When the same Bun prepared the command a moment earlier, that flush already happened. `ProcessControl` now remembers the nonces it published and flushed, in a `HashSet<String>` behind an `Arc<std::sync::Mutex<…>>` that every clone shares. `HashSet::remove` returns whether the value was there, so `take_published` is one call that answers the question and forgets the nonce. A restarted Bun starts with an empty set and flushes as before. We use `std::sync::Mutex` rather than tokio's because the set is only touched on the blocking pool, for a moment, and never across an `.await`. The tests count flushes per directory through a test-only hook in `sync_directory`, and `garbage_a_crash_brings_back_stays_out_of_the_inventory_and_is_reaped` replays the crash the dropped flush allows.

That wasn't the end of it. A trace of a one-node run on a Btrfs loop device, with DUP metadata like the Wyse's, counted the full filesystem commits behind each run of the cron job, and a dozen of them came from one line: the prune still flushed the garbage directory after renaming a finished command into it. Why is that one so expensive? Btrfs can usually answer an `fsync` by writing a small log tree. It can't when the directory lost a subdirectory in the current transaction, and the garbage directory had always just lost one, because the previous prune deleted its contents a moment earlier. So every owned command paid a full commit. The fix was to ask the same question again for each flush that was left: what does a crash lose without it?

- **The prune's two flushes.** If a crash undoes the rename, the finished command is back in the inventory. That's exactly what the inventory held before the prune ran, and every caller already copes with it: command IDs are never reused, `start` wants `Prepared`, so it can't run again, and the next prune removes it once more. The next command's publication flushes the same directory before anything runs anyway. Both flushes are gone, and `a_pruned_command_a_crash_brings_back_is_finished_and_pruned_again` replays that crash.
- **The intent journal's second flush.** `IntentClaim::forget` renames a retired generation to `.preparing-forgotten-<generation>`, flushes, deletes the tree and flushed again. The first flush is what takes the generation out of the inventory, which skips `.preparing-` names. The second only made the deletion durable, and it was the Btrfs case again: a directory flushed just after a subdirectory left it. Now it's gone, and so that a leftover tree can't pile up after a crash, each forget first deletes any `.preparing-forgotten-` entries an earlier one left behind. Forgets of different instances run at once, so `remove_forgotten` treats "someone else deleted it first" as done.
- **Reads.** `runc state`, `nft list chain` and `nft -j list ruleset` were owned commands too, with a published directory, three owner journal writes and a prune each: 13 flushes to protect a command that changes nothing. A command record exists so that recovery can find a mutation a crash cut short and retire it before cleanup. A read has nothing to retire. So `RuntimeCommandExecutor` has a second method, `query`, for commands that only read. It's a *default method*: a trait can give a method a body, and an implementor that doesn't override it gets that body. `DirectCommandExecutor` keeps the default, which just calls `output`. `ClaimedCommandExecutor` overrides it to run the command as a plain child of Bun, with the same environment and output bound as an owned command, while it holds the generation's mutex. It still waits for every earlier mutation to retire first, so a read never overtakes the write it's reading (`a_query_waits_for_a_mutation_its_predecessor_left_running`).

Some flushes stayed, and it's worth saying which. `forget_retired` on the process runtime still flushes the owners' directory after its rename: the router deletes its own route file durably once the forget returns, and a crash that undid the rename after that would leave a launch with no route, a state no crash before the forget can produce. The owner's four record rewrites (`Running`, the gate's report, `Retiring`, `Retired`) stayed as well. `Running` must be on disk before the command is activated, or a dead owner's command could run twice, and `Retiring` carries the exit code that `Retired` is written from after the cgroup goes. Merging them would save flushes by losing exactly the evidence recovery reads.

Did it work? We measured the short-job lifecycle the cron job runs (network setup, `runc run`, state polls, cleanup and the forget) twelve times in a row on a loop Btrfs with DUP metadata, twice before the change and twice after. Full commits went from 13 per job to none (the one left in the count is the `sync` that closes the measurement), and flushes from 383 to 277. The bytes didn't move: 28.8 MB before, 29.4 MB after. That surprised us, and it's the honest result. On this filesystem a flush the log tree can answer still writes about 100 KiB, so once the commits were gone, the flushes that remained wrote what the commits had. Fewer commits still matter, because a commit stalls every writer on the filesystem while it runs, but the wear on the Wyse's eMMC is about the number of flushes, and most of the 277 left are the owner's four record rewrites and each command's publication ([#2621](https://github.com/reliaburger/reliaburger/issues/2621)).

The flushes per command couldn't go, but the commands could. Counting the owner processes a job starts gave 22, and most of them were network setup: fourteen `ip` calls, four `nft` calls and a `sysctl`, each one its own owned command with its own fresh exec of Bun, its own published directory and its own dozen flushes. The kernel doesn't need them one at a time. `ip` reads a whole file of commands with `-batch`, and `nft` applies everything on one command line as a single transaction. So setup now runs five owned commands: one `ip -batch` on the host side (the namespace, the veth pair, the host end's address, link and route), one `ip -n rb-<id> -batch` inside the namespace (the container's address, its links and its two routes), one `sysctl -w` with both namespace settings, one `nft` transaction and the `ip_forward` sysctl. Teardown is one `ip -force -batch` that deletes the veth and the namespace. The veth's container end is now created straight inside the namespace, `peer name eth0 netns rb-<id>`, which saved the move and the rename that used to follow it.

Batching is only safe if a batch that stops half way leaves nothing recovery can't handle, so we checked each one.

- **The host batch.** `ip -batch` runs its lines in order and stops at the first that fails; a crash can stop it anywhere too. Either way some prefix of its lines has run. That prefix creates a subset of what a prefix of the old single commands created: the namespace, the veth pair and the address and route attached to the veth. Teardown deletes the veth and the namespace by name whatever ran, and the rest goes with them. `a_batch_that_fails_part_way_is_torn_down_like_single_commands` makes the second line fail on a real host, and `killed_network_caller_cannot_publish_a_veth_after_recovered_retirement` now kills Bun with two of the five lines applied, recovers and tears down.
- **The namespace batch.** Everything it touches is inside the namespace, so deleting the namespace removes whatever part of it ran.
- **The sysctls.** `sysctl -w a b` writes both even when the first fails, where the old pair stopped at the first failure. Either way setup fails and the namespace, which holds the values, is deleted. The app's own network sysctls still run one command each, and `ip_forward` is still written on every setup, as before.
- **nft.** One invocation is one transaction, so a crash or an error leaves the table as it was. The old code read the chains first and added the masquerade and the port-map rule only when missing. Now the transaction flushes both chains and writes their single rule each, which is idempotent without the reads, and also closes a race in which two setups at once could both see no masquerade and both add one.
- **Teardown.** `-force` keeps going after a failed line, so a veth that's already gone doesn't stop the namespace's deletion. A non-zero exit still means nothing; the checks that follow look for the namespace file and the veth. The veth check used to look for `/sys/class/net/<veth>`, and that proved nothing under `unshare --net`, which is how the OCI interruption gate runs Bun: sysfs lists the links of the namespace that mounted it, not the caller's, so a veth that survived in Bun's namespace looked gone. Teardown now asks `ip link show dev <veth>` through the executor's `query`, since it only reads. Only `ip`'s "does not exist" counts as gone; a link it shows fails the teardown, and any other answer means the teardown can't confirm it (`teardown_fails_unless_ip_says_the_veth_does_not_exist`). The same blind spot was in three more places, the checks that refuse to create an instance whose veth already exists and to clean one up past a veth it doesn't hold. They now share one function, `netns::link_presence`, which returns an enum of three answers: `Present`, `Absent`, and `Unknown` with the reason. A `bool` would have had to fold "`ip` couldn't say" into one of the other two, and whichever it picked, some caller would read it the wrong way. With three variants, `match` makes every caller decide, and each one refuses on `Unknown` (`a_veth_ip_cannot_answer_for_refuses`). The tests that checked a veth was gone had the same bug, and under `unshare --net` they passed whatever was left; they ask `ip` now too.

The batch file itself needs some care, because root runs whatever it says. It's made with the `tempfile` crate, which opens a fresh name with `O_EXCL` and mode `0600`, so no other user can create it first or swap it. `into_temp_path` closes the file but keeps a `TempPath`, a value whose `Drop` deletes the file, and that value lives until the command has retired. We call `close` on the blocking pool rather than letting it drop, because unlinking is a blocking call, and a dropped future deletes it through `Drop` instead. The file is never flushed: a command never runs again after a crash, since recovery retires or cancels it, so nothing needs the file to outlive the call. `ip` splits a line at whitespace and reads quotes, backslashes and `#`, so `ip_batch_text` refuses any word that holds one rather than running a different command.

A `Drop` doesn't run when the process is killed, though. The first version put the files in `/tmp`, and a Linux test run that killed Bun mid-command left seven of them there for good. Sweeping `/tmp` for the `rb-ip-batch-` prefix at startup would have been wrong: parallel test nodes share `/tmp`, and one node's sweep would delete a file another node's `ip` was about to read. So each node now keeps its batch files in a directory of its own, `.ip-batch` beside its runc bundles, which must be a directory only its owner can open (mode `0700`; anything else is refused rather than written into). `AnyGrill::remove_owner_leftovers`, the housekeeping Bun runs once at startup before recovery, deletes that directory along with the process owners' leftovers. Nothing can still need a file by then: Bun holds the node's data directory alone, a command never runs again after a crash, and an `ip` that was already running has its file open, which an unlink doesn't take away. `killed_network_caller_cannot_publish_a_veth_after_recovered_retirement` checks that the killed caller's file is in that directory and that the sweep removes it, and `an_ip_batch_file_is_private_to_the_node_and_goes_after_its_command` checks the modes.

On the same twelve-job measurement, the owner execs per job went from 22 to 7, flushes from 277 to 112, and bytes written from 29.9 MB to 11.1 MB. This time the bytes moved with the flushes, as the last measurement said they would.

And the time? That's what first made us look: a first deploy on a saturated host once took 41 to 58 seconds, against 9 on a quiet one, and its forty-odd network setup steps cost half a second to a second each ([#925](https://github.com/reliaburger/reliaburger/issues/925)). So we timed setup and one port publication through a real owner, before the batching and after it, in a Linux VM pinned to one or two CPUs with `taskset`, with and without six busy loops beside it. On two quiet CPUs it went from 633 ms to 187 ms. With the busy loops it went from 1.5 s to 0.5 s, and squeezed onto one CPU from 3.75 s to 1.5 s. Each owned command costs about what it did before; there are just a third as many of them. The seven that remain run different programs, so `ip -batch` can't swallow them, and making each one cheaper is the fresh-exec problem again, not a batching one.

For a while this owned path was opt-in, and rootful Runc without eBPF quietly took the old spawn-and-record path with all of the crash windows above still open. Nothing had been released, so nobody depended on it, and we deleted it (about 1,900 lines). `RuncGrill::new` now takes the owner executable as a plain argument:

```rust
pub fn new(
    bundle_base: PathBuf,
    image_store: ImageStore,
    rootless: bool,
    state_dir: PathBuf,
    owner_executable: PathBuf,
) -> std::io::Result<Self>
```

An `Option` field set by a builder method would make every method ask "is it there?", and a forgotten check is a silent second code path. A required argument means the question never comes up.

### Testing the awkward moments

Unit tests can edit records to exercise each decision, but that's not the same as a crash. `tests/oci_crash.rs` starts the real Bun binary with real runc, and wraps `ip` and `runc` in small scripts that pause at a known step (preparation, launch, namespace removal) while still running the real tool. Then it kills Bun with SIGKILL. Recovery must retire whatever wasn't adopted before serving a new apply, an already-adopted workload must survive with exactly one execution, and an explicit retry must run the payload once more. One window is too narrow to hit by pausing a script, so the fixture compiles a small `LD_PRELOAD` shim that pauses the file open for the intent lock itself. The shim exists only in the test; production code contains no injected waits.

The reboot test taught us something about green ticks. It power-cycles a disposable Lima VM between two phases, and a driver script tells it where its state lives through an environment variable. Our first version said `let Ok(directory) = std::env::var(...) else { return; };`, and returning early made the test *pass*. The Linux suite runs every ignored test in the binary, so CI reported a green reboot test that had never rebooted anything. Now it calls `.expect("...")` (an `unwrap()` with our own panic message), the automated suites skip it, and a pass can only come from the driver that actually restarts the VM.

A time budget can lie the other way. Each fixture waits for its workload to write a marker file, and it used to give up after 25 seconds. In the Lima VM the clustered fixture's first deploy then failed in streaks (#908). We timed it. Two init containers and the main one each get their own network, which is about forty `ip`, `nft` and `sysctl` calls, and every one runs under a freshly spawned process owner so it survives a Bun crash. That took about 9 seconds when the host was quiet, and 41 to 58 seconds while the Mac under the VM was saturated. Nothing was stuck; the deploy just finished after the test had stopped looking. The wait is 90 seconds now, and a timeout prints Bun's log, so a deploy that really is stuck still fails and says why.

Real runc also caught a mistake that inspecting our generated JSON never would. We put the host path `/sys/fs/cgroup/reliaburger/default/web/0` into the OCI `cgroupsPath`. Runc accepted it and created the container under `/sys/fs/cgroup/sys/fs/cgroup/reliaburger/...`, because OCI treats absolute cgroup paths as relative to the cgroup mount. Our resource policy guarded an empty cgroup while the container ran somewhere else. The spec now carries `/reliaburger/default/web/0`, and the regression has the container print `/proc/self/cgroup` from the inside. Checking the JSON we generated would only have repeated our own wrong assumption.

## What we built

Phase 1 started with parsing TOML and ended with a working container lifecycle that can pull real OCI images from Docker Hub and run them rootlessly on Linux. We can now:

- `cargo run --bin bun` starts a node agent that auto-detects the runtime, spawns containers (or processes), and runs health checks on a timer
- `cargo run --bin relish -- apply app.toml` deploys workloads to the running agent
- `cargo run --bin relish -- status` shows what's running
- `cargo run --bin relish -- logs web` shows captured output, with `--tail N` for the last N lines and `--follow` to stream new output
- `cargo run --bin relish -- exec web echo hello` runs a command inside a running instance
- `cargo run --bin relish -- apply app.toml --dry-run` previews without an agent; an ordinary apply to a dead agent fails
- `cargo run --bin testapp -- --mode healthy --port 8080` runs the test server for demos
- RuncGrill pulls real OCI images from Docker Hub (e.g. `alpine:latest`) and unpacks them into a rootfs
- The rootless runc spec path supports read-only image roots without sudo using user namespaces and UID/GID mapping; declarative apps request writable roots and therefore fail closed until an unprivileged snapshotter exists
- Jobs run to completion with exit code tracking and retry on failure
- Init containers run sequentially before the main app, with failure halting the deploy
- Unhealthy apps get restarted automatically with exponential backoff

The tests verify all of it: config parsing, validation, state machine transitions, OCI spec generation, cgroup computation, port allocation, health check decisions, HTTP probing, process management, exit code tracking, job lifecycle, init container execution, restart re-drive, image reference parsing, layer unpacking with whiteouts, rootless spec modifications, the agent event loop, the API server, the CLI with its init command, streaming apply progress via SSE, log tailing and follow support, exec command execution, and integration tests that exercise the full stack end to end.

### Two bugs the abstraction hid (post-audit fix)

Getting the trait boundaries right doesn't stop you from wiring them up wrong. A later audit found two.

First, restart re-drive stores the container's OCI spec on the instance so a crashed workload can be re-created from it. The rolling-redeploy path (added later to swap instances during a deploy) built the spec, started the container, and then stored `None`. The restart driver silently skips any instance without a spec, so a replica that crashed *after* a redeploy sat wedged in `Pending` forever. Nothing errored; the instance just never came back. The fix is one line (store the spec you already built), but the lesson is about test coverage: the redeploy test asserted the new instances were *running*, not that they were *restartable*. A second deploy is the common case, not the edge case, so that's exactly the path that needed the crash-and-recover assertion.

Second, `WorkloadInstance` carries a `container_ip` field so health probes and service routing target the address the workload actually listens on. Runtimes with per-container networking (runc, Apple) know that IP, but nobody ever asked them for it, so the field stayed `None` and everything fell back to `127.0.0.1`. On ProcessGrill that's correct by luck (the process really is on loopback), which is why the tests passed. The fix adds one method to the `Grill` trait, `container_ip`, and calls it right after `start()`. This is the flip side of "getting the abstractions right": a clean trait boundary means a missing method is invisible until something on the other side of it needs the value.

What we deferred: real multi-node clustering (Phase 2), network namespaces (Phase 3), mTLS and authentication (Phase 4), the Pickle registry (Phase 5). ProcessGrill doesn't provide real isolation, and there's no scheduler, no gossip protocol, no persistent state. All of that is coming.

The foundation is solid. The trait boundaries (`Grill`, the state machine, the health checker) were designed so that adding real implementations doesn't change the orchestration logic. When we add runc support, the agent doesn't know the difference. When we add a scheduler in Phase 2, it sends the same `AgentCommand::Deploy` that the API sends today. That's the payoff of getting the abstractions right early: each phase adds new capabilities without rewriting what came before.

### A slow health endpoint must not stop the agent

The laptop cluster caught a problem that a responsive mock server hid. Each
health probe waited on the agent's command loop. An endpoint taking five seconds
to time out delayed status requests, shutdown and cluster resource reports too.
The scheduler could then move work because its reports were stale.

We now start each probe in a Tokio task and send its result back through the
agent's existing channel. `tokio::select!` waits for either the probe or the
shutdown token; whichever finishes first determines the branch, and the other
future is dropped. The task owns cloned channel and cancellation handles, while
the agent keeps exclusive ownership of lifecycle state. At most one probe per
instance is outstanding. The next deadline starts when its result arrives.

A result includes the instance's creation time. If a replacement has reused the
same name, the agent ignores the old result rather than marking the replacement
healthy. The regression uses a real TCP listener which accepts a connection but
never answers. Status and shutdown must still complete within half a second.

### Storage failures are ordinary errors

Creating a storage directory can fail because a parent is a file, a disk is
read-only, or the process lacks permission. None of these warrants a panic.
Bun now creates metrics, logs and image directories through Tokio's filesystem
API and propagates failures with `?`. Where the existing user-directory fallback
applies, an error names both attempted paths and the storage component. A
successful fallback is also printed, so you know where the data went.

The test first creates the configured directory, then replaces it with a file
to exercise the fallback, and finally occupies both paths with files. The last
case must return an error containing both paths. The nested Parquet log directory
also has to be created successfully before its store starts; ignoring that error
would merely postpone the failure until the first log write.

### Preserve the settings across runtimes

A runtime adapter must translate the workload, not merely its image name. Apple
Container previously ignored bind mounts, process identity, working directory,
read-only root and host-port publication. The CLI accepted the deployment, but
it wasn't the deployment you asked for.

The adapter now passes these settings to `container create`. Its Linux VM
supplies the standard `/proc`, `/dev` and `/sys` mounts; application and identity
bind mounts become explicit `--mount` arguments. Read-only mounts retain that
restriction. Unsupported mount options fail before the CLI is called. Because
Apple's mount syntax uses commas as separators, paths containing commas or
newlines are rejected rather than interpreted as extra mount fields. Spaces
remain safe: each argument is a separate string passed directly to the process,
not shell source.

Apple allocates whole virtual CPUs, so fractional CPU hard limits are explicitly
unsupported instead of being rounded into a different limit. The adapter also
rejects zero CPU periods before dividing. This runtime remains experimental;
the supported laptop cluster uses Linux VMs and runc.

The real-runtime acceptance test mounts a temporary directory read-only, runs
BusyBox's HTTP server as UID 123 and GID 456 with `/work` as its current directory,
and reads the file through a published host port. It then verifies process
identity, working directory and the root mount's read-only flag from inside the
container. Finally, it removes only that test's container.

### Reuse the probe client and distinguish local errors

A node may probe hundreds of containers every second. Constructing a new HTTP
client for each probe repeatedly builds connection pools and TLS configuration.
The probe module now keeps one client in `OnceLock`, a standard-library cell
which initialises a value once and then shares immutable access. Reqwest handles
the pool's internal synchronisation. Each request still has its own deadline;
sharing a client doesn't give a slow workload extra time.

Client construction can fail, so the cell contains a `Result`, not a client
created with `unwrap()`. Malformed probe requests and client setup errors return
`ProbeError`. They are local failures, distinct from a workload refusing a
connection. The agent reports them and schedules another probe without changing
that workload's failure counters. Deploy health gates return the error directly.

These probes target local workloads, so they bypass shell proxy settings and
don't follow redirects. A 302 isn't a successful health response. Tests exercise
two requests over one HTTP connection, malformed targets, redirects, timeouts,
and a healthy workload retaining its state after a local probe failure.

Moving probes out of the agent loop also changed what observers can see between
steps. The completion message increments the restart counter and schedules the
restart; the next reconciliation tick recreates the workload. `pending` is a
valid intermediate state. Our wall-clock acceptance test now waits for both a
positive restart count and a live post-restart state within its existing
deadline. Looking at the counter alone raced that transition and falsely called
a scheduled restart stuck. A workload which really stays pending still fails.
