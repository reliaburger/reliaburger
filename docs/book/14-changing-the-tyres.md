# Changing the Tyres at Full Speed

Everything we've built so far assumes the Reliaburger binary itself stays put. Apps roll, nodes join and leave, leaders come and go, but `bun` (the process running the whole show on each node) has been immortal. It isn't, of course. We ship bug fixes. We add features. Sooner or later every node in the cluster needs a new binary, and "SSH in, stop everything, copy the file, start everything" is exactly the kind of operational folklore this project exists to kill.

This chapter builds self-upgrade: the cluster replaces its own binary, node by node, while the workloads keep serving. The pieces, assembled one at a time:

- a way for a binary to know and prove **what version it is** (this section),
- **dual-signature verification**, so a node never executes a binary it can't trace to a release key *and* to the operator's own key,
- an on-disk **binary store** with atomic symlink activation and rollback retention,
- a node-level **state machine** that survives crashes mid-upgrade and reverts on its own,
- **workload adoption**, so containers and processes sail through the swap untouched,
- and finally the leader-side **rolling orchestration**: workers first, council one at a time, leader last.

One warning before we start. The single most important syscall in this chapter is `exec()`, and the single most important fact about it is what it *preserves*. We'll get there properly in the adoption section. But it casts a shadow over even this first, innocent-looking one.

## 14.1 What version am I?

A version sounds like the least interesting thing a program can know about itself. It's a string in `Cargo.toml`; Cargo exposes it at compile time; you print it in the banner. Done?

Not quite, twice over. First, versions need to be *compared*: the whole rolling upgrade turns on questions like "is this node already at the target?", and comparing version strings lexically is a classic bug factory (`"0.10.0" < "0.9.0"` as strings, since `1` sorts before `9`). Second, our integration tests will need two binaries that behave identically but *report different versions*, without paying for two full compiles of a 70,000-line project per test run. That second requirement leads somewhere genuinely instructive.

### Semver, and why we don't hand-roll it

Reliaburger versions follow [semantic versioning](https://semver.org): `MAJOR.MINOR.PATCH`, with optional pre-release tags like `1.0.0-rc.1`. Most of the comparison rules are obvious. The pre-release rules are not: `1.0.0-rc.1` comes *before* `1.0.0`, pre-release identifiers compare segment by segment, numeric segments compare numerically but alphanumeric ones lexically... it's a page of spec that is very easy to get subtly wrong. So we don't write it. The `semver` crate (maintained by the people who maintain Cargo, which lives and breathes this format) does it for us:

```toml
semver = "1"
```

What we *do* write is a newtype around it:

```rust
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BinaryVersion(semver::Version);
```

You met the newtype pattern back in Chapter 1 with `NodeId`. Here it earns its keep three ways: it gives us somewhere to hang Reliaburger-specific behaviour (like generating file names: `bun-v0.2.0`), it keeps `semver` out of our public API so we could swap the crate later without touching callers, and it lets us control the serialised form. Note what `#[derive(PartialOrd, Ord)]` does on a one-field tuple struct: it delegates to the field. Our ordering *is* semver's ordering, pre-release rules included, for free.

### Parsing and printing

Users type `v0.2.0`; the semver crate wants `0.2.0`. Files on disk are named `bun-v0.2.0`. We settle the ambiguity at the edges: accept an optional `v` on the way in, always print one on the way out:

```rust
impl FromStr for BinaryVersion {
    type Err = UpgradeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let stripped = trimmed.strip_prefix('v').unwrap_or(trimmed);
        // ... parse with semver, wrapping errors in UpgradeError::InvalidVersion
    }
}

impl fmt::Display for BinaryVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}
```

`FromStr` and `Display` are the standard traits for string conversions; implementing them is what makes `"v0.2.0".parse::<BinaryVersion>()` and `format!("{version}")` work. Coming from Go, they're roughly `encoding.TextUnmarshaler` and `fmt.Stringer` with compiler enforcement; from Python, `__str__` and a classmethod constructor, except the caller names the target type and the compiler checks the whole chain.

One new trick in this chapter: we implement `Serialize` and `Deserialize` *by hand* instead of deriving them. Derived serde on a tuple struct would expose the inner struct's shape (`{"major":0,"minor":2,...}`), which is miserable to read in an API response or a marker file. Six lines get us `"v0.2.0"` instead:

```rust
impl serde::Serialize for BinaryVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)   // reuses our Display impl
    }
}
```

Deserialisation is the mirror image: read a string, run it through the `FromStr` impl we already tested. One parser, one printer, used everywhere: JSON, TOML, CLI arguments, file names.

### The trap: why the version override is a file, not an environment variable

Now the interesting part. Integration tests for self-upgrade need a "v0.1.0 binary" and a "v0.2.0 binary". Building the project twice with different `Cargo.toml` versions works, but costs minutes per test run. The obvious cheap alternative: copy the compiled binary twice and tell each copy what to claim, say via `RELIABURGER_VERSION_OVERRIDE=v0.2.0`.

Can you see the problem? Recall how the upgrade will actually happen: the running process calls `exec()` on the new binary, replacing itself in place. And `exec()` **preserves the environment**. The old binary was started with `RELIABURGER_VERSION_OVERRIDE=v0.1.0`; the new binary inherits that variable and dutifully reports... v0.1.0. Your test passes the swap, then fails the version check, and the failure points at everything except the actual cause. The same trap springs in reverse when the supervisor restarts a reverted binary.

The fix is to attach the override to the *artefact* instead of the *process*: a sidecar file next to the binary. `bun-v0.2.0` looks for `bun-v0.2.0.version`; whichever binary ends up being exec'd finds its own truth sitting beside it on disk:

```rust
pub fn resolve_running_version(exe_path: &Path) -> BinaryVersion {
    if cfg!(debug_assertions)
        && let Some(version) = sidecar_version(exe_path)
    {
        return version;
    }
    compiled_version()
}
```

Two bits of Rust worth pausing on. `cfg!(debug_assertions)` is a compile-time boolean: `true` in debug builds, `false` in release builds, where the optimiser deletes the whole branch. Release binaries physically do not contain the sidecar-reading path: this is a test hook, and we'd rather not ship a way to lie about versions. (Contrast with the `#[cfg(...)]` attribute, which removes code from compilation entirely; `cfg!` keeps both branches compiling, so the test-only code can't silently rot.)

And that `if cfg!(...) && let Some(version) = ...` line is a *let chain*, stabilised in the 2024 edition: boolean conditions and pattern-match bindings mixed in one `if`. Before this you'd nest an `if let` inside an `if`, one indentation level deeper for no gain.

Two implementation details, both future bug reports pre-empted. We canonicalise the executable path before looking for the sidecar, because `std::env::current_exe()` resolves symlinks on Linux (it reads `/proc/self/exe`) but isn't guaranteed to elsewhere, and the sidecar lives next to the real versioned file, not next to the `bun` symlink. And we build the sidecar name by *appending* `.version` rather than calling `Path::with_extension`, because `with_extension` replaces everything after the last dot: `bun-v0.2.0` would become `bun-v0.2.version`. The unit test `sidecar_path_appends_rather_than_replacing_extension` exists so nobody "simplifies" that back.

### What we decided not to do

- **Hand-rolled comparison.** Tempting for something this small; the pre-release rules alone justify the dependency.
- **An env-var override.** See above. It isn't just inelegant, it's *wrong* under exec.
- **Overriding in release builds.** A signed binary that can be told to misreport its version undermines the signature story we're about to build.

The tests for this section read like a specification: parsing with and without the `v`, rejection of garbage, the `0.2.0 < 0.10.0` ordering that string comparison gets wrong, pre-release precedence, the serde round-trip, and the sidecar behaviour through a symlink. Run them with `cargo test --lib upgrade::version`.

Next: nobody should run a binary just because it showed up claiming to be v0.2.0. Signatures.

## 14.2 Trust, but verify twice

Here is the threat we're defending against. An upgrade means a node downloads an executable from the network and *replaces itself with it*. If an attacker can slip a malicious binary into that pipeline (a compromised CDN, a poisoned mirror, a man-in-the-middle on a badly configured network), they don't get a foothold, they get everything, on every node, wearing the orchestrator's own uniform. Image signing (Chapter 10) protected the workloads. This is the same idea pointed at ourselves, with less room for error.

Reliaburger requires **two** signatures on every network-distributed binary, from keys with different owners and different failure modes:

1. **The embedded release key.** A set of Ed25519 public keys compiled into the binary itself. Signature by one of these proves the file came out of the Reliaburger release process. If this key leaks, the *project* has a problem.
2. **The external key.** An Ed25519 public key the operator generates themselves and puts in `node.toml` (`upgrades.external_signing_key`). Signature by this proves *this cluster's operator* approved *this specific binary*. If this key leaks, one organisation has a problem, and rotating it is a config change, not a re-release.

An attacker has to compromise both, and they don't live in the same place. That's the whole design. Air-gapped upgrades (`relish upgrade start --binary`, where an operator hand-carries a file to the cluster) require only the embedded signature: the operator's approval is implicit in the hand-carrying, matching how `UpgradeConfig` was specced in the design doc. That holds on one node. In a cluster the other nodes fetch the hand-carried file from the registry, which is the network again, so they want both signatures.

Why Ed25519, when Chapter 10's image signing used ECDSA P-256? The image path needed X.509 certificate *chains*: delegation, intermediates, revocation. Binary signing needs none of that; it's a fixed set of raw keys, and for raw keys Ed25519 is the boring, fast, hard-to-misuse choice. We already have an implementation in the tree: `ring`, which has been signing our OIDC tokens since the identity work. No new dependency, no new audit surface.

### The envelope

Signatures are *detached*: the binary stays byte-identical to what the release process produced, and the proof travels alongside as `bun-v0.2.0.sig`:

```json
{
  "schema": 1,
  "sha256": "9f2c…",
  "embedded": "base64 signature from a release key",
  "external": "base64 signature from the operator key, or null"
}
```

Verification runs in a fixed order, cheapest and most-diagnostic first:

```rust
pub fn verify_binary(
    bytes: &[u8],
    envelope: &SignatureEnvelope,
    release_keys: &[PublicKey],
    external_key: Option<&PublicKey>,
    network: bool,
) -> Result<(), UpgradeError> {
```

Hash first: a corrupted download fails with `HashMismatch` and a retry is the fix, no need to wonder about attackers. Then the embedded signature, accepted if it verifies against *any* key in the release set. A set rather than a single key is what makes rotation survivable: ship a version trusting old+new, sign the next release with new only, drop old a release later. No flag day.

Then the external signature, and here the type system does something worth noticing. The function takes `network: bool`, and the external logic is one `match` over three facts:

```rust
match (network, external_key, envelope.external.as_deref()) {
    (true, None, _) => Err(UpgradeError::ExternalKeyRequired),
    (true, Some(_), None) => Err(UpgradeError::ExternalSignatureInvalid),
    (_, Some(key), Some(sig)) => { /* verify, either way */ }
    (false, _, _) => Ok(()),
}
```

Tuple matching like this is why Rust people keep banging on about exhaustiveness: every combination of "is this a network upgrade / is a key configured / did a signature arrive" is visibly handled, and adding a fourth input later makes the compiler list every arm that needs rethinking. Note the third arm's `_` for `network`: even on an air-gapped upgrade, if an external key *and* an external signature are both present, a mismatch is an error. Silently ignoring a failed check because it wasn't strictly required is how verification code rots.

### Keys in source code, on purpose

`src/upgrade/keys.rs` contains the release *public* key as a plain constant:

```rust
pub const EMBEDDED_RELEASE_KEYS: &[&str] =
    &["ed25519:zSUgsFfmv0WohbjRJE7FJf/xgLIgMuK7AbnDgOdduRM="];
```

Public keys are public; committing one is fine and pinning it in the binary is the point: a config file must never be able to widen what a production binary trusts. The *private* key lives outside the repository (generated with `relish dev keygen`, which chmods it 0600 and prints a warning to that effect).

Which raises the testing problem. Integration tests need to sign binaries, and they obviously don't get the real private key. So `node.toml` grows `upgrades.release_keys_override`, and the code that honours it is gated the same way as the version sidecar from §14.1:

```rust
if let Some(override_keys) = &section.release_keys_override {
    if cfg!(debug_assertions) {
        return override_keys.iter().map(|k| parse_public_key(k)).collect();
    }
    eprintln!("bun: warning: upgrades.release_keys_override is ignored in release builds");
}
```

In a release build that branch collapses to the warning. A production binary's trust anchor is in its text segment, full stop.

### What we decided not to do

- **Certificate chains for binaries.** Sesame has a whole CA hierarchy we could have reused. It solves delegation problems we don't have here, at the cost of parsing X.509 in the most security-critical path we own.
- **Signed release metadata (TUF-style).** The metadata file (`upgrade check`) travels over HTTPS unauthenticated-beyond-TLS. It can lie about what versions exist; it cannot make a node run anything, because the binary signatures gate execution. Full TUF adds freshness and rollback-attack protection, noted as future work, deliberately not built today.
- **A single dual-purpose key.** Two signatures from keys in the same drawer is theatre. Different owners or don't bother.

The tests are the specification again: correct dual signatures verify; a wrong hash fails before any signature work; tampered bytes fail even with a "fixed-up" hash; an unknown release key fails; the second key of a rotation-window set passes; a network upgrade without the external key or signature fails with the right error; air-gapped skips what it may skip and still rejects a present-but-wrong signature. `cargo test --lib upgrade::signing`.

### Countersigning without the release key

For a long while the only signing tool was `relish dev sign-binary --key release.key [--external-key operator.key]`. Look at who holds which key and you'll spot the problem: the release key belongs to the project, the external key to the operator, and the one command that could add the operator's signature demanded both. Nobody outside the project could countersign a release. Our own V02 soak harness walked straight into it: it started every upgrade walk with a release-signed soak build, each node asked for the second signature, and every walk was refused.

So there's a second command, `relish dev countersign-binary --external-key operator.key bun-v0.2.0`, built on one small function:

```rust
pub fn countersign(
    envelope: &SignatureEnvelope,
    external_pkcs8: &[u8],
    bytes: &[u8],
) -> Result<SignatureEnvelope, UpgradeError> {
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(&envelope.sha256) {
        return Err(UpgradeError::HashMismatch { expected: envelope.sha256.clone(), actual });
    }
    Ok(SignatureEnvelope {
        external: Some(sign(external_pkcs8, bytes)?),
        ..envelope.clone()
    })
}
```

`..envelope.clone()` is the struct update syntax from Chapter 1: every field not named comes from the envelope, so the release signature is copied, never recomputed. The hash check stops you countersigning a `.sig` that belongs to a different binary, which would otherwise produce an envelope that fails on every node.

One more wrinkle. `ring` has two ways to load a PKCS#8 private key: `from_pkcs8`, which insists on version 2 (the document carries the public key, and ring checks it matches), and `from_pkcs8_maybe_unchecked`, which also takes version 1. `openssl genpkey -algorithm ed25519` writes version 1. Operators should be able to make their key with whatever tool they trust, so signing now uses the second. Nothing is lost: a signature that doesn't match the operator's real public key fails verification on every node anyway.

Next: where verified binaries live on disk, and how to swap one in atomically.

## 14.3 The symlink two-step

A node that upgrades itself needs somewhere to keep binaries — plural, because rollback means the previous version must still be on disk when the new one turns out to be a lemon. The layout is old Unix wisdom, nothing clever:

```
{binary_dir}/
  bun            -> bun-v0.2.0     (symlink, the entry point)
  bun-v0.1.0                       (previous version, kept for rollback)
  bun-v0.2.0                       (current version)
  bun-v0.2.0.sig                   (detached signature envelope)
```

Every version is a separate immutable file; "which version runs here" is a single symlink; changing the version is changing the symlink. `BinaryStore` (in `src/upgrade/store.rs`) wraps this directory with five operations: `stage`, `activate`, `current_target`, `installed_versions`, `garbage_collect`.

### Why not just overwrite the binary?

Because you can't do it atomically, and this is the one file on the node where a half-written state is fatal. If the node loses power halfway through `cp new-bun /usr/local/bin/bun`, it now has *no working orchestrator binary* and no way to fix itself. (There's a separate, funnier failure on Linux: overwriting a binary that's currently executing gets you `ETXTBSY`, and "fixing" that by truncating first crashes the running process. Ask me how people learn this.)

So writes never touch a live name. `stage` writes the new binary to a hidden temp file, `fsync`s it, sets the permission bits, and only then `rename(2)`s it to `bun-v0.2.0`. Rename within a filesystem is atomic: any observer sees the old state or the new state, never a torn one.

`activate` plays the same trick one level up, on the symlink itself:

```rust
let tmp_link = self.binary_dir.join(format!(".{}.link-{}", self.stem, std::process::id()));
let _ = std::fs::remove_file(&tmp_link);        // stale leftover from a crashed attempt
std::os::unix::fs::symlink(&target, &tmp_link)?; // create pointing at bun-v0.2.0
std::fs::rename(&tmp_link, self.symlink_path())?; // atomically replace `bun`
```

The naive `rm bun && ln -s bun-v0.2.0 bun` has a window (between the `rm` and the `ln`) where `bun` doesn't exist. Crash there and the supervisor's next restart fails with `ENOENT`. The temp-symlink-plus-rename dance has no window at all. You'll find this exact pattern in every serious deployment tool; now you know why.

Two smaller touches. The symlink target is *relative* (`bun-v0.2.0`, not `/usr/local/bin/bun-v0.2.0`) so the directory survives being moved or mounted at a different path, which our tests, running out of temp directories, immediately rely on. And after every rename we `fsync` the *directory*: file renames are directory mutations, and a power cut can otherwise undo a rename whose file data had long since hit the platter. `File::sync_all` on a `File::open` of the directory is the slightly odd-looking Rust spelling of `fsync(dirfd)`.

### Rust bits worth a look

Setting the executable bit is our first brush with the `std::os::unix` extension traits:

```rust
use std::os::unix::fs::PermissionsExt;
std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o755))?;
```

Rust's portable `std::fs` API has no concept of Unix permission bits, so the Unix-only parts live in extension traits you import explicitly. It's the same philosophy as `#[cfg(unix)]` (which guards this block): platform-specific code is allowed, but it announces itself.

The GC's core is a nice little exercise in iterator thinking: sort ascending, and the deletion *candidates* are everything except the newest `retain`:

```rust
versions.sort();
let candidate_count = versions.len().saturating_sub(retain as usize);
for version in versions.into_iter().take(candidate_count) {
    if protect.contains(&version) { continue; }
    // delete binary + .sig sidecar
}
```

`saturating_sub` is subtraction that stops at zero instead of panicking: with 2 versions installed and `retain = 3`, `2 - 3` on a `usize` would otherwise abort the process (in debug builds) or wrap around to a number with eighteen digits (in release builds, which is much worse). The sort works on `BinaryVersion` directly because of that derived `Ord` from §14.1; the semver rules quietly do the right thing when a pre-release is among the candidates.

The `protect` list is the subtle part of GC, and it's the caller's job to fill it. Retention says "keep the newest three", but a live upgrade marker may reference an *older* version as its rollback target: deleting that one to satisfy a retention count would saw off the branch the node plans to retreat along. Passing protection explicitly (rather than having the store peek at marker files) keeps the store dumb and testable; `gc_never_deletes_protected_versions` pins the contract.

### What we decided not to do

- **Hard links or copies instead of a symlink.** Both make "which version is live?" a forensic question. `readlink` is self-documenting: `current_target` is five lines.
- **Keeping binaries in Raft or Pickle only.** Distribution goes through Pickle (that's later in this chapter), but the *local* store must work with zero cluster dependencies: rollback happens at the exact moment the node is least able to talk to anyone.
- **A manifest file listing installed versions.** The directory *is* the manifest. `installed_versions` scans for `{stem}-v*` names and ignores everything else; a manifest would just be a second copy of that truth, one crash away from disagreeing with it.

Tests: staging writes content, signature, and mode bits; activation swaps atomically and keeps the old file; activating a missing version refuses; GC keeps the newest three of five, respects protection, removes `.sig` sidecars, and does nothing when there's nothing to do; foreign files in the directory are ignored. `cargo test --lib upgrade::store`.

Next: the state machine that decides, at every startup, whether this process is a fresh boot, a just-upgraded binary that must prove itself, or a crash-looping mistake that should put the old version back.

## 14.4 A state machine you can trust your process to

Here's the uncomfortable property of self-upgrade: the code that must recover from a failed upgrade runs *inside the thing that failed*. There is no adult in the room. If the new binary crashes on boot, whatever puts the old binary back has to be a fresh start of... the new binary, again, restarted by the supervisor, with no memory of the last attempt.

No memory *in the process*, that is. So we give it memory on disk: a single marker file, `{data_dir}/upgrade/marker.json`, that exists exactly while an upgrade is in flight on this node. It records where we came from, where we're going, how the attempt is progressing, and (the crucial field) `boot_attempts`, how many times a binary has started with this marker present.

Why a file and not Raft, where all our other state lives? Timing. The marker matters most in the exact moments when the runtime *isn't up*: between `exec()` and a working gossip mesh, or halfway through a crash loop. Raft needs a quorum; the marker needs `open(2)`. (Written atomically, of course: temp file, `fsync`, rename, same recipe as §14.3. A half-written marker would be a lie about the one thing we must not lie about.)

### The phases, and the missing one

```rust
pub enum MarkerPhase {
    Staged,        // binary + sig written, symlink NOT yet swapped
    Executed,      // symlink swapped, exec called
    Verifying,     // new binary booted, running self-checks
    RevertPending, // give up: revert on next startup
    Reverted,      // old binary back in control, failure not yet reported
}
```

Notice what's *not* there: `Committed`. A committed upgrade deletes the marker. This is deliberate and worth stealing for your own designs: if "everything is fine" were a marker state, then every startup would have to distinguish "fine" from "stale leftover saying fine", and any bug that forgot to write the final state would leave a zombie marker changing future behaviour. Absence can't go stale. No marker, no upgrade in flight, one source of truth.

Making the marker's *absence* the "settled" signal has a consequence that bit us once. `upgrade_in_flight()` is literally `marker_path.exists()` (one stat) and the whole cluster reads it to decide an upgrade is done. So whatever `commit()` still has left to do after it removes the marker happens in a window where an outside observer already believes the node has settled. Our first `commit()` removed the marker and *then* ran retention GC (§14.3), which deletes each aged-out binary and its `.sig` sidecar as two separate syscalls. A retention test that polled for "settled" and immediately checked the store would, on a loaded CI runner, occasionally catch the prune half-done: the binary gone, the sidecar not yet. It passed a thousand times locally because the window is microseconds on an idle machine. The fix is just an ordering rule: **do all the work first, flip the visible flag last**: run GC (best-effort; pruning an old binary must never fail a verified upgrade), then remove the marker. Once "settled" means the marker is gone, "settled" must also mean everything the commit promised has already happened.

### One pure function decides everything

Every bun startup begins the same way: load the marker (if any), and hand it to a pure function together with two facts, what version am I (§14.1) and how many boot attempts are allowed:

```rust
pub fn decide_startup(
    marker: Option<UpgradeMarker>,
    running: &BinaryVersion,
    max_boot_attempts: u32,
) -> StartupDecision
```

It returns one of five instructions:

```rust
pub enum StartupDecision {
    NormalBoot,
    VerifyUpgrade { marker: UpgradeMarker },          // I'm the new version: prove myself
    RevertAndExecPrevious { marker: UpgradeMarker },  // I've crash-looped: put the old one back
    CompleteRevert { marker: UpgradeMarker },         // I'm the old version, back in control
    ArchiveStaleMarker { reason: String },            // marker makes no sense: move it aside, boot
}
```

The logic reads like a table. Marker says `Staged`: the process died *between* staging and the symlink swap, so nothing actually changed; archive the attempt and boot. Marker says `Executed` or `Verifying` and I'm the target version: count this boot: within budget, verify; past budget, flip to `RevertPending` and revert. Same phases but I'm the *previous* version: someone (an operator, probably) already put the old binary back; complete the revert so the failure gets reported instead of silently forgotten. `RevertPending` and I'm the previous version: the revert worked, complete it. And any combination that doesn't add up (running a version the marker never mentions) is `ArchiveStaleMarker`, because the one thing bookkeeping must never do is brick the node. The marker is moved to `marker.json.stale-1` (kept for the post-mortem), not deleted, and boot continues.

Trace the crash-loop story through it, because this is the automatic rollback promised at the start of the chapter. Upgrade swaps and execs: `Executed`, attempts 0. New binary boots, decision increments to 1 (under the limit of 2): `VerifyUpgrade`. It crashes. The supervisor (systemd in production, the test harness in tests) restarts the symlink, which still points at the new binary. Attempts 2: still `VerifyUpgrade`. Crashes again. Attempts 3: over budget. `RevertAndExecPrevious`. Startup flips the symlink back and execs the old binary, which wakes up, sees `RevertPending`-and-I'm-the-previous-version, and completes the revert: report the failure to the leader, archive the marker, get on with life. No human involved, and every step of that story is a unit test with the same name.

### Count the boot before anything can fail

That story has a quiet assumption: the new binary gets far enough to count. For a long time it counted in startup recovery, right after it had loaded its config, run about ten validations, checked the state format and taken the registry's upload lock. A release that renamed a config key, or tightened a validation this node's config broke, exited before any of that. The supervisor restarted it, it exited at the same line, and `boot_attempts` stayed at 0 for ever. The node was down until someone logged in and moved the symlink by hand, and on an appliance there's no one to log in (#2415).

So now the very first thing an agent boot does, before it opens its config, is count. The trouble is that the marker lives in the data directory, and only the config says where that is. The old binary solves it for the new one: just before it swaps the symlink, it writes a small pointer beside it, `{binary_dir}/.bun.upgrade-pending`, holding the marker's absolute path and the boot budget. The new binary finds its own directory from the executable path alone, reads the pointer, loads the marker and runs the same `decide_startup`. That's `count_upgrade_boot` in `src/upgrade/manager.rs`. A counted boot is written to disk at once. A boot past the budget flips the symlink back and execs the previous version, still without a config. Everything else (completing a revert, archiving a stale marker) waits for startup recovery as before, and the pointer goes wherever the marker goes: commit, completed revert, stale archive, failed `execv`.

Startup recovery runs later in the same boot, so it's handed what the early step did (`EarlyBoot::Counted`), and a boot is never counted twice. Even a command line the new release won't parse counts. `bun` calls clap's `Cli::try_parse()` instead of `Cli::parse()`: `parse` prints the error and exits on its own, while `try_parse` returns a `Result`, so we can count the boot before calling `error.exit()` ourselves. (`error.use_stderr()` tells a real error from `--help` and `--version`, which aren't boots.)

The test is `an_upgrade_that_fails_before_config_load_reverts_by_itself` in `tests/self_upgrade.rs`. It poisons v0.2.0 with a `.fail-early` sidecar, a debug-only hook that exits before the config is read, and waits for the node to come back on v0.1.0 by itself.

### Why pure?

`decide_startup` touches no filesystem, spawns nothing, execs nothing. All I/O happens before it (loading the marker) or after it (persisting the mutated marker the decision carries, then acting). That split is what makes the scariest logic in the chapter *boring to test*: the crash-loop test doesn't crash anything, it calls a function with `boot_attempts: 2` and asserts on the returned enum. Fourteen tests cover every phase-times-version combination, and they run in six milliseconds.

The pattern deserves a name on the wall: **decide, then act**. Compute the decision as data with a pure function; let a thin imperative shell carry it out. You met a milder version in the scheduler (Chapter 2's filter/score pipeline). Here it's load-bearing, because the "act" part includes `execv`, which we can't unit-test at all (it replaces the test process!) and therefore want as thin and dumb as possible. The real exec-crash-revert cycle does get tested end to end, with real binaries and a real supervisor loop, in §14.7.

One Rust note for the road. The decision arms use *match guards* (`MarkerPhase::Executed | MarkerPhase::Verifying if is_target =>`), combining or-patterns with a boolean condition. Guards cost you the compiler's exhaustiveness guarantee (it can't reason about the `if`), which is why the function ends with an explicit `_ => ArchiveStaleMarker` arm: the fallback isn't an oversight, it's the designed answer for "anything I didn't plan for".

### What we decided not to do

- **Keeping attempts in the supervisor.** systemd's `StartLimitBurst` could count restarts, but then the logic lives in a unit file we don't ship and can't test, and macOS/test environments behave differently. The marker makes the binary self-contained: any dumb `while true; do bun; done` loop is an adequate supervisor. The price is that the binary has to count before it can fail, which is why the count runs before the config is read.
- **Having the old binary count, and a shim decide.** The old binary could bump `boot_attempts` before each exec, with a second small binary in front of `bun` deciding whether to revert. That's a second binary to ship, sign and upgrade. The pointer file gets the same result with one.
- **Reverting on the *first* failed boot.** Transient failures exist (a port not yet released, a slow disk). One retry is cheap; the budget is configurable (`upgrades.max_boot_attempts`, default 2).
- **Deleting stale markers.** Archiving costs nothing and the file is exactly what you'll want when diagnosing "why did node 7 revert last night".

`cargo test --lib upgrade::marker`.

Next, the prerequisite that makes the swap invisible to workloads: teaching the runtimes to *adopt* processes and containers they didn't start.

## 14.5 Your children survive exec()

Time to pay off the warning from the top of the chapter. When bun upgrades itself, it calls `execve(2)`: the kernel throws away the process's entire memory image and loads the new binary into the *same process*. Not a child, not a replacement — the same PID, mid-flight.

What survives an exec, and what doesn't, is the single most important table in this chapter:

| Survives | Destroyed |
|---|---|
| The PID | All memory: every struct, every `HashMap`, every `Child` handle |
| Parent/child relationships: **your children are still your children** | All threads (including the entire tokio runtime) |
| File descriptors *without* `O_CLOEXEC` | FDs *with* `O_CLOEXEC`, which is everything Rust's std and tokio open |
| The environment (the §14.1 trap) | Signal handlers |
| Working directory, resource limits | Locks tied to closed FDs (redb's, usefully) |

Read the first column again. The workload processes ProcessGrill spawned, and the foreground `runc run` processes driving our containers, are children of bun. Exec doesn't touch them. **The workloads survive the upgrade by default.** The kernel does the hard part of "containers survive" for free.

What doesn't survive is our *knowledge* of them. The `tokio::process::Child` handles, the entry maps, the supervisor state: all of it was memory. The new binary wakes up with running children it has never heard of. So the real work of this section isn't keeping workloads alive; it's rebuilding the bookkeeping. Three problems, each with a sharp edge.

### Problem 1: remembering — instance records

Every successfully started instance now writes a record to `{data_dir}/instances/{id}.json`: pids, ports, the OCI spec it was started from, the app spec (to rebuild health checks), where its logs go and, for rootless runc, the userspace network owner. On startup (before any reconciliation), the agent scans the records and asks the runtime to `adopt` each one. Adopted instances are seeded into the supervisor as `Running`; the reconcile loop then sees nothing missing and starts nothing twice. Records for dead processes are deleted, and those instances reschedule through the normal path.

The sharp edge: **pids get reused**. A record saying "web-0 is pid 4242" proves nothing: 4242 might now be someone's text editor. Adopting it would mean health-checking, signalling, and eventually SIGKILLing an innocent process. So records also store the process's *start time*, and adoption requires both to match:

```rust
pub fn is_live(record: &InstanceRecord) -> bool {
    from_this_boot(record) && process_matches(record.pid, record.pid_started_at)
}
```

A pid plus its start time is, for practical purposes, a unique process identity, as long as you stay within one boot. The start time has to be one the clock can't move. On Linux it's the kernel's tick count since boot, from `/proc/<pid>/stat`, and it must match exactly. A wall-clock start time computed from the boot time drifts whenever NTP steps the clock, and in the 0.1.5 release soak that drift stopped a node from starting (Chapter 1 has the story). Ticks restart from zero on every boot, so the record also stores the kernel's boot ID, and `from_this_boot` rejects a record written in any other boot. On macOS the kernel stores an absolute start time at fork, which is safe from later clock steps too. There we keep a two-second slack, because it's reported in whole seconds that platforms round differently depending on when you ask. The comparison uses `abs_diff`, the panic-free way to ask how far apart two unsigned integers are: `a - b` on `u64` panics in a debug build if `b > a`.

### Problem 2: the pipe trap — logs must be files

ProcessGrill used to capture workload output with pipes: spawn with `Stdio::piped()`, read the other end in a tokio task. Follow the pieces through an exec. The reading task: gone (all threads). Bun's read-end FD: closed (CLOEXEC). The workload's write end: now points at a pipe nobody will ever read. The workload keeps serving happily until the pipe buffer fills or the kernel notices, and then its next `println!` gets **SIGPIPE, whose default action is process death**. The workload survives the upgrade and is then murdered by its own logging.

The fix is the one runc used from day one: redirect stdout/stderr to *files*. A file doesn't care who reads it or whether the reader is alive; the workload appends through the swap without noticing, and the new bun just keeps reading from the recorded path. The binary builds its ProcessGrill with `with_owner`, which gives it file-backed logs and the durable process owners described below. This is the quiet lesson of the section: in a system where processes replace themselves, *shared state belongs in the filesystem, not in process plumbing*.

### Problem 3: reaping — waitpid, ECHILD, and the two afterlives

An adopted process has no `Child` handle, so someone must still collect its exit status when it dies, otherwise it lingers as a zombie. Our first answer was a poller, `poll_adopted_process`, that knew about the two histories an adoptee can have:

- **After an exec** (the upgrade path): it's still our child (same PID, remember). `waitpid(pid, WNOHANG)` works: it reports "still alive", or reaps the zombie and returns the exit code.
- **After a full restart** (the crash path: the supervisor spawned a *new* bun process): the orphaned workload was reparented to init. `waitpid` returns `ECHILD` ("not your child"), and we fall back to `kill(pid, 0)`, the classic no-op signal that only answers "does this process exist?". The exit *code* is unknowable in this history; init reaped it.

```rust
match waitpid(nix_pid, Some(WaitPidFlag::WNOHANG)) {
    Ok(WaitStatus::Exited(_, code)) => Ok((false, Some(code))),
    Ok(WaitStatus::Signaled(..)) => Ok((false, None)),
    Ok(_) => Ok((true, None)),
    Err(Errno::ECHILD) => match kill(nix_pid, None) {
        Ok(()) => Ok((true, None)),               // alive, someone else's child
        Err(Errno::ESRCH) => Ok((false, None)),   // gone
        Err(error) => Err(error.into()),
    },
    Err(error) => Err(error.into()),
}
```

(The real function also rejects a PID of zero, since `waitpid(0)` means "any child in my process group", and re-checks the start time before trusting the answer.) If you've only ever managed processes from Go's `os/exec` or Python's `subprocess`, this is the machinery those libraries hide from you; it stops being hideable the moment the process that called `spawn` isn't the process calling `wait`.

It works, and it has two holes. A job that finished while Bun was down has no exit code, so "did my job succeed?" becomes "unknown". And there's a gap between spawning a process and writing its record: crash there and nobody knows the process exists. So in production, neither Bun nor its successor is the parent any more. Every workload, in process mode and under runc alike, runs beneath a small *process owner*: a helper that outlives Bun, records its child before letting it run, reaps it, and writes the real exit code to disk. Chapter 1 walks through how it works for runc and Chapter 8 for process workloads. For this chapter, the point is that Bun's exec can't lose a reaper it never was. After an exec or a restart, Bun reconnects to each owner over its private socket and asks. The poller above survives only in the owner-less, file-backed mode the unit tests use.

Adoption still cross-checks the adoption record against the owner. For runc, the owner must report the `runc run` launcher as running, and its PID and start time must match the record. If they don't, the record is the stale side: the owner decides which launcher runs the generation, so adoption cleans that generation up and the instance starts again, rather than refusing to start Bun at all. A rootless container's network helper is an owned process too, so the same machinery covers it.

Apple Container adoption drops the pid check entirely. An Apple workload runs *inside a VM* managed by the `container` daemon; it was never a child of bun, so there's no pid to fingerprint. The recoverable handle is the container itself: `container inspect <id>` reporting `running` means the VM sailed through our exec, so we re-track the entry and re-discover its IP. A vanished container declines adoption; an inspection that *fails* is an error, not absence, and stops startup rather than deleting a record we might still need. (The Apple adapter isn't part of the 0.1.0 release, for reasons Chapter 1 explains, but its adoption tests still run behind `make test-apple`.)

### What we decided not to do

- **A pidfd-based watcher.** Linux's `pidfd_open` gives race-free process handles and would beat polling, and doesn't exist on macOS. Polling from `state()` is portable and already on a loop we pay for.
- **Persisting restart-backoff counters.** Adopted instances restart their backoff history from zero. Defensible (the new binary is a new regime) and one less thing to keep consistent; documented behaviour.
- **Re-registering cluster routing at adoption time.** The reconcile paths rebuild routing anyway; doing it twice invites disagreement.

The tests to read: `records::liveness_rejects_reused_pid` (the start-time fingerprint doing its job), `process::state_detects_adopted_instance_exit` (a real child, deliberately never `wait()`ed by the test, reaped through adoption polling), and `agent::startup_adopts_recorded_instances_instead_of_restarting` (the mock grill proving the supervisor calls `adopt`, and never `create`/`start`, for a recorded instance).

With workloads able to out-live the process that started them, we can finally build the thing that kills that process on purpose: the node-level upgrade manager.

## 14.6 Replacing yourself without dying

All the pieces exist: versions, signatures, the store, the marker, adoption. The `UpgradeManager` strings them into the actual node-level upgrade, and its design pivots on one uncomfortable fact: somewhere in the middle of this sequence is a function call that, if it works, *never returns*.

You can't unit-test `execv`. It replaces the test process. So the manager splits the sequence at exactly that line:

- **`prepare(directive, inventory)`** — everything testable: check no upgrade is in flight (idempotent on `upgrade_id`, so a re-delivered directive is a no-op), fetch the binary (local file, or Pickle blob by its sha256), verify the dual signatures, stage into the store, write the `Staged` marker with the pre-upgrade workload inventory. If any of it fails, the error propagates and *the running system is untouched*. The symlink never moved.
- **`execute(prepared)`** — the point of no return, kept almost too dumb to break: write the `Executed` marker, `activate` the symlink, `execv`. Three lines of consequence. It returns only on failure, and then puts the symlink back before reporting.

The ordering inside those three lines is not negotiable, and it's worth spelling out why. Marker *before* symlink: if we crash between them, the marker says `Executed` but the previous version is still what runs, so startup recovery reads that as a failed upgrade and reports it. Symlink *before* the marker would invert the failure: a crash leaves the *new* binary active with a marker claiming nothing was executed; the stale-marker path would archive it and the node would silently run an unverified version. Same three operations, opposite safety, purely from order.

### The exec itself

```rust
let path_c = CString::new(path.to_string_lossy().into_owned())?;
let mut argv_c = vec![path_c.clone()];
for arg in self.original_argv.iter().skip(1) { argv_c.push(CString::new(arg.as_str())?); }

// execv only returns on failure.
let err = nix::unistd::execv(&path_c, &argv_c).err();
```

Three Rust-meets-Unix notes. `CString` is the NUL-terminated string C expects, and `CString::new` *fails* if the input contains a NUL byte, a check C callers routinely forget and Rust makes unskippable. We exec the *symlink* path, not the versioned file, so the new process's identity is the stable entry point (and §14.1's canonicalisation finds the real file behind it). And we replay the original argv (captured at startup), so `--config`, `--cluster` and friends survive into the new regime; the new binary re-parses them like any boot.

What about all the open sockets, the redb database, the log files? This is where a decision Rust's std made years ago quietly pays off: every file descriptor Rust opens is `O_CLOEXEC`: closed atomically by the kernel *during* exec. No shutdown code runs (there's no code left to run), yet the listener port is free for the new process to bind, and redb's file locks (which live on the fds) evaporate with them. The new binary just... boots, like any boot. There's a sub-second blip where the API answers nothing; gossip shrugs it off (the incarnation number bumps on restart, existing behaviour).

One genuinely awkward wrinkle: the upgrade arrives over HTTP, and the response must escape the process before exec destroys the socket. The agent replies `202 Accepted` after `prepare` succeeds, then waits for that reply to leave before `execute`.

The first version slept 200 ms instead. Yes, a sleep. We argued that hooking response-flush completion through axum's internals bought precision nobody needed, since the caller polls `/v1/version` anyway. Then a three-node test on a busy CI runner got `AgentUnreachable` from a node that upgraded perfectly well (#526). The handler hadn't been scheduled to write its answer within 200 ms, so exec closed the socket first. The orchestrator shrugs that off and re-sends, but `relish upgrade apply` told the operator the agent was unreachable while the node swapped itself out underneath them.

The fix turned out to need no axum internals at all. Our own connection loop (`serve_http_connection`, in `src/sesame/connection.rs`) already owns the Hyper connection future, and that future only finishes once every answer on the connection is written and the socket is closed. So it hands each request a `ConnectionClosed` extension, a `CancellationToken` cancelled by a drop guard (a local whose `Drop` cancels the token, so it fires however the function returns, early exits included). The upgrade handlers answer with `Connection: close`, which makes Hyper close the connection straight after the 202, and pass the extension to the agent inside the `UpgradeApply` command. The agent waits on it, bounded at two seconds so a client that stops reading can't keep the node on the old version, and only then execs. `an_upgrade_execs_only_after_its_answer_is_delivered` holds the "delivered" signal back and checks that the marker is still `Staged` well past the old 200 ms.

The sleep turned out to have been hiding a second bug. A leader rolling the cluster back directs itself last, and it records "directive sent" only after the send returns (§14.9 explains why it sends first). With the 200 ms pause, that Raft write usually beat the exec. Without it, the leader exec'd straight after its answer left, its successor process found the node still `Pending` and sent the rollback again, and the node refused: a rollback marker was already verifying. Upgrades never hit this, because a re-delivered upgrade with the same `upgrade_id` was already a polite no-op. Rollbacks now get the same treatment: a rollback to the version the in-flight marker is rolling back to answers `Ok(None)`, and a re-delivery that starts nothing clears the drain flag rather than leaving the node refusing work.

### Draining, verifying, committing

While an upgrade is staged, the agent sets a **drain flag**: new deploys are refused with a clear message; running workloads are untouched. It's one `AtomicBool`: the cluster-level version of "don't schedule onto an upgrading node" comes later, in the orchestrator; this is the node defending itself.

After the exec, the new binary's boot does what §14.4 and §14.5 built: startup recovery returns `Continue { verify: Some(marker) }`, workloads get adopted, and a task waits out `boot_grace_secs` (default 30; surviving the grace period is itself part of the proof, since crashing inside it burns a boot attempt). Then it commits: write history, GC old binaries (protecting the one we'd revert to and the one now running: the §14.3 `protect` list in action), delete the marker. A genuinely broken new binary never reaches this point: it crash-loops inside the grace window and the boot-attempt budget (§14.4) reverts it first.

There's a subtlety about *what* counts as a broken upgrade, and it bit us in the cluster tests. On a **single node**, the agent also checks the marker's inventory: every workload that was `Running` before the swap must be `Running` after. A vanished workload there really is a failed swap (nothing else could have moved it), so it triggers `mark_revert_pending` + `exit(1)`. But in a **cluster**, workload placement belongs to the scheduler, not the node: while the node bounces, the leader may legitimately reschedule an app elsewhere. A node that reverted its own (perfectly good) binary because the cluster moved a workload would be confusing correctness for coincidence. So in cluster mode the inventory mismatch is logged, not fatal: liveness through the grace window is the proof, and the "containers survive" guarantee rests on adoption (§14.5) plus the crash-loop budget, not on a placement census the node no longer owns. (The inventory skips jobs either way: a run-to-completion job finishing *during* the upgrade is success, not a casualty.)

### Committing off the loop

The commit is three bits of file work, and for a long time the agent did all three inside one turn of its loop: `handle_upgrade_verify` called `UpgradeManager::commit`, which is plain `std::fs`. On a healthy disk that's a millisecond or two. The GC step, though, deletes old Bun binaries of about 100 MB each, and a disk that's busy (or a VM whose host is busy) can make that take seconds. While it does, nothing else on the node gets a turn: no status, no deploy step, no health probe. The 0.2.3 candidate's soak caught one: `agent loop turn took 2260 ms in command (upgrade_verify)`, more than twice the 1 s turn budget (#1381).

The fix is the deal every other slow writer on the loop already gets (chapter 15 tells that story at length): wait for the work only until the turn's deadline, then let it land off the loop. `commit_verified_upgrade` in `src/bun/agent/follow_ups.rs` hands the whole commit to a blocking thread and keeps the handle:

```rust
let committing = marker.clone();
let mut commit = tokio::spawn(async move {
    commit_outcome(tokio::task::spawn_blocking(move || manager.commit(&committing)).await)
});
match tokio::time::timeout_at(self.turn_deadline(), &mut commit).await {
    Ok(joined) => finish_upgrade_commit(UpgradeCommit {
        marker,
        committed: commit_outcome(joined),
        response,
    }),
    Err(_) => {
        self.follow_ups.spawn(async move {
            FollowUp::UpgradeCommitted(UpgradeCommit {
                marker,
                committed: commit_outcome(commit.await),
                response,
            })
        });
    }
}
```

`spawn_blocking` runs a closure on Tokio's pool of threads set aside for blocking calls, so a slow `unlink` holds one of those, not the thread the loop runs on. The interesting Rust is `&mut commit`. A `JoinHandle` is itself a future, and `timeout_at` takes any future by value. Pass the handle by value and a timeout would drop it, and with it our only way to hear how the commit ended (dropping a `JoinHandle` doesn't stop the task; it just stops anyone listening). A `&mut F` is also a future whenever `F` is a future that's `Unpin`, which `JoinHandle` is. So we lend the handle to the timeout, and if the deadline wins we still own it, and can move it into a follow-up task that awaits the rest. On a healthy disk the commit finishes within the turn and the caller is answered there, exactly as before. On a slow one the turn ends at its 500 ms deadline, and a later `follow_up` turn answers once the commit lands.

The tests pin both paths, and neither leaves the choice to the host's disk. The slow one stalls the commit for 2.5 s through a test hook, so the deadline always wins. The healthy one used to race real fsyncs against the 500 ms deadline, and on a CI runner busy with a coverage build the fsyncs lost: the commit moved to a follow-up turn and the test, still waiting for its answer in the first turn, failed (#3177). It now gives its turn a 30 s deadline, which no commit to a temporary directory misses. A test about what the code does when the work beats the deadline should make sure the work beats it, not hope the disk is fast that day.

Who's waiting for that answer? Only the boot task in `bun` that sent `UpgradeVerify`, and it ignores what comes back. Nothing in `relish`, the orchestrator or the scripts calls verify, so it doesn't need the `StillRunning`-and-ask-again dance other commands use. The orchestrator learns the outcome the way it always did: it polls `/v1/version`, and `upgrade_in_flight` turns false once the marker has gone.

What does have to hold is the order inside `commit`. The history entry is written first and now fsync'd (`sync_all` on the file, and on its directory the first time it's created), so the marker never disappears before the record that says the upgrade committed is on disk. Then GC, then the marker. Keeping GC *before* the marker matters twice over. It's the "do all the work first, flip the visible flag last" rule from §14.4. And it's what makes GC safe against the next upgrade: while the marker is on disk, `prepare` and `prepare_rollback` refuse anything but a re-delivery of the same upgrade, so no new binary can be staged while GC decides what to delete. GC protects the version we came from and the one now running; the marker protects everything else.

The exec has the same kind of file work. `execute` writes and fsyncs the `Executed` marker and swaps the symlink before the exec. If the exec fails, it puts the old symlink back and appends an `Abandoned` entry to the history, fsync'd too (#1381). All of that ran on a Tokio worker thread, where the project's rule says no blocking call belongs. Since 0.2.4 the loop runs the whole of `execute` under `spawn_blocking` (#1442). Can a blocking-pool thread exec? Yes. `execv` replaces the whole process from whichever thread calls it, and the call never came from the main thread anyway: the agent loop is a spawned task. The loop's turn still waits for the answer, because there's nothing else for a node to do mid-exec. What changed is that the worker thread underneath it is free. The history entry's serialisation lost its `.expect` on the way. It can't fail, but `serde_json::to_string` returns a `Result`, and a library function that can return an error shouldn't panic instead.

The tests are in the agent's loop harness. `status_answers_while_an_upgrade_verification_commits_to_a_stalled_disk` runs the whole loop with the commit stalled for 2.5 s and checks that a status queued meanwhile is answered within the budget, that the verify isn't answered before the commit lands, and that the marker is still there until it does. `an_upgrade_verification_leaves_its_slow_commit_in_flight` drives the turns by hand and counts: one commit, the turn under budget, the answer only from the landing turn. `an_upgrade_commit_prunes_old_binaries_off_the_loop_and_refuses_the_next_upgrade_meanwhile` sends a rollback while the commit is stalled and checks it's refused, and that GC kept the right binaries. Against the inline commit, the counting one failed with `the verification's turn waited for its commit: 2.517645416s in command (upgrade_verify)`. A unit test in `upgrade::manager`, `commit_keeps_the_marker_and_the_binaries_when_history_cannot_be_written`, pins the order: a history file that can't be written leaves the marker and every binary where they were.

`commit_outcome` turns a task that panicked into an `UpgradeError::Io`, so the caller hears about it rather than seeing a dropped channel, and the marker stays for the next boot to sort out. (The test build also has the spawned task wait on a `LoopStall::UpgradeCommit` hook first; that's how the harness makes the commit slow without a slow disk.)

### The first-ever upgrade

A fresh install is a plain `bun` binary, no versioned files, no symlink. The first `prepare` on such a node detects that the running version has no file in the store and copies the current executable in as `bun-v0.1.0` before staging the new one, so rollback has something to return to even on a node that has never upgraded. (The copy gets a stub signature envelope; it isn't re-verified locally: we're already running it, that ship has sailed.) The chapter's opening honesty applies here too: a v0.1.0 *cluster* has no upgrade code at all, so the first deployment of upgrade-capable binaries is a manual rollout. Everything in this chapter applies from that version onward.

### API surface

Three protected endpoints and one public one land with this step: `POST /v1/upgrade/apply` (admin; the directive as JSON; 202 then exec), `POST /v1/upgrade/rollback` (admin; optional version, defaulting to the newest installed version older than the running one: no download, no re-verify, the binary was verified when it was staged), `GET /v1/upgrade/status` (marker + history), and public `GET /v1/version`. That last one is deliberately *not* routed through the agent's command channel: the upgrade orchestrator will poll it to gate every rolling step, and it must answer even when the agent loop is busy deploying. It reads the manager directly: one version string and one `stat()`.

Tests: `cargo test --lib upgrade::manager`. The ones worth reading are `apply_verifies_before_staging` (a bad signature leaves *zero* trace: no staged file, no marker, symlink untouched) and `prepare_stages_binary_and_writes_staged_marker` (staging is visible, activation hasn't happened). The exec path itself gets its reckoning in the next section, with real binaries and a real supervisor.

## 14.7 Testing a program that replaces itself

Everything so far has been unit-testable because we kept carving the untestable parts away: the pure state machine, the prepare/execute split. The bill for that carving now comes due: nothing has actually exec'd anything. Time to run the real binary and watch it eat itself.

`tests/self_upgrade.rs` is a different kind of test file. It doesn't call functions; it plays *operator*. Cargo helps more than you'd expect: for every `[[bin]]` target, integration tests get an env var with the compiled path (`env!("CARGO_BIN_EXE_bun")`), so the tests always drive the exact binary the build just produced, no `target/debug` guessing.

Each test builds a miniature production node in a temp directory:

```
{tmp}/bin/bun -> bun-v0.1.0      # the store, symlink and all
       bun-v0.1.0                # both "versions" are copies of the same
       bun-v0.2.0                #   build, told apart by .version sidecars
{tmp}/data/                      # marker, records, history
{tmp}/node.toml                  # throwaway keys via release_keys_override
```

and then — the piece that makes the whole file honest — a **supervisor loop**, fifteen lines of tokio that impersonate systemd:

```rust
loop {
    let mut child = Command::new(&symlink).args(...).spawn()?;
    tokio::select! {
        _ = child.wait() => {
            if *stop_rx.borrow() { break; }
            sleep(Duration::from_millis(200)).await;   // Restart=always
        }
        _ = stop_rx.changed() => { let _ = child.kill().await; break; }
    }
}
```

There's a lovely subtlety hiding in `child.wait()`. When the upgrade *succeeds*, the supervisor never notices: exec keeps the PID, so as far as `wait()` is concerned the child simply hasn't exited. The supervisor only wakes for crashes, which is exactly systemd's view of the world too. The test can even assert on it: the bun process's pid before and after a successful upgrade is *the same pid*.

The five tests are the roadmap's five promises, verbatim:

- **`single_node_upgrade_preserves_running_containers`**: deploy a testapp, note its pid, post a signed directive, wait for `/v1/version` to say v0.2.0. Assert the workload's pid didn't change and it still answers HTTP. The console output of this test is the whole chapter in four lines: `upgrading to v0.2.0` → `reliaburger node agent v0.2.0` → `adopted 1 running instance(s) from a previous process` → `upgrade to v0.2.0 verified and committed`.
- **`single_node_rollback_reverts_to_previous_version`**: upgrade, then `POST /v1/upgrade/rollback`. Same workload pid across *both* swaps.
- **`failed_upgrade_triggers_automatic_rollback`**: the star witness. The test drops a `bun-v0.2.0.fail-boot` sidecar (the §14.2-style debug-only hook; it fires *after* startup recovery, so each crash burns a boot attempt). Then: exec → crash → supervisor respawn → crash → respawn → attempts exhausted → symlink reverted → old binary boots → history records `Reverted`. No assertion in the test lifts a finger to help; it just waits for `/v1/version` to read v0.1.0 again. And the workload? Its parent died repeatedly, it got reparented to init, and the reverted binary adopted it back through the `ECHILD` path from §14.5, same pid, never stopped serving. That single test exercises the marker, the boot-attempt budget, the symlink revert, reparenting, and adoption in one story.
- **`version_retention_gc_keeps_last_three`**: the node starts on v0.4.0 with v0.1.0 to v0.3.0 already installed, each beside its `.sig` envelope, and takes one real upgrade to v0.5.0. The moment the node reports itself settled, exactly v0.3.0–v0.5.0 must remain on disk, and v0.1.0 and v0.2.0 must have taken their `.sig` sidecars with them. Why not start on v0.1.0 and save the setup? Because GC protects the version a commit came from, so after one upgrade from v0.1.0 the oldest binary would legitimately survive.
- **`upgrade_rejects_bad_external_signature`**: right key, wrong bytes, `409`, and the node is byte-for-byte untouched.

Two practical notes that will save you an afternoon. First, everything that can binds ephemeral ports, including the Pickle registry, whose default port turned out to be squatted on macOS dev machines (AirPlay sits on 5000; ask us how we know). The API port can't, because the node must come back on the same address after every exec. Our first version picked that port the lazy way: bind `127.0.0.1:0`, note the number, close the socket, hand the number to Bun. That number comes from the kernel's ephemeral range, the same pool every other process's `bind(0)` and outgoing `connect()` draws from. Each exec closes Bun's socket, so for a moment nobody holds the port, and on a busy CI runner another test can take it. The new binary then dies with "Address already in use", and the test only ever sees an upgrade that never settles (#734). The fixtures now lease their fixed ports from a range below the ephemeral one, through `reserve_port_block_lease` in `tests/support/bun_process.rs`, and hold the lease until the test ends. A lease is only a file lock, though, so it keeps out only the processes that check it. Months later, with eight agents' test runs sharing one Mac, held ports still went: the plain `reserve_address` helper let go of its lease before its Bun had bound, and Bun's default workload port range, 10000 to 32767, covered the whole leased range, so a test's workload could sit on another test's port while that test's Bun was restarting (#2261). Now every helper keeps its lease until the test process exits, and every test Bun hands its workloads ports from 10000 to 14999, below the leased range. A lease means nothing to a Linux VM on the same Mac either. Lima forwards every port a guest process binds onto the Mac's loopback, so a VM made from Lima's stock template can sit on a node's leased port while the node restarts, and the new binary burns its boot attempts on "Address already in use" and reverts (#3080). The test targets now name any running VM that forwards the test ports before they start. Second, the tests are **serialised** with a file-local `tokio::sync::Mutex`: each one runs a full node with real processes, and five at once starve each other into flaky timeouts on a laptop. A `static SERIAL: Mutex<()>` and one `lock().await` per test is the cheapest fix that doesn't add a dependency.

The waits had one more assumption baked in: an idle host. `wait_for_version` gave a node 30 s after the `202` to report its new version, and on a Mac running other agents' builds the retention test timed out waiting for v0.2.0 ([#1049](https://github.com/reliaburger/reliaburger/issues/1049)). We logged every poll next to the node's marker file and the entry symlink. At load average 190 to 280 the wait took 13 to 21 s. With three loops starting fresh copies of an 840 MB binary as well, it took 31 to 50 s, and the first upgrade went over 30 s in three runs out of three. The marker was on disk for the whole wait. That window holds real work, all of it the node's: exec a 600 MB debug build that macOS hasn't seen run yet (the harness copies each version into the store, and staging keeps the copy that's already there), start up, and hash itself before `/v1/version` can answer with its digest. So the wait now asks the node instead of a clock. While the marker is on disk the node hasn't decided, and the wait goes on, up to a 300 s hang guard. Once the marker is gone, the version has the old 30 s to show up, so a revert still fails quickly. The test's whole budget changed too. It used to walk four upgrades, v0.1.0 to v0.5.0, and under the same loads each took 50 to 135 s, past the 360 s nextest gives the other upgrade tests. So `.config/nextest.toml` gave it 720 s, four of the slowest. Under the same loops it then passed five runs out of five, in 414 to 510 s each. Three of those four upgrades only set the stage, though. Since #1055 the test installs v0.1.0 to v0.3.0 by hand, starts on v0.4.0 and pays for one upgrade, the one that crosses the retention window, so it's back under the shared 360 s and the special budget is gone.

What we decided not to do: mock the supervisor (its behaviour under exec, *not waking up*, is part of what's under test), and share one harness across tests (isolation is the entire point; 40 seconds per test is the price and it's worth paying).

Run them with `make test-upgrade` (they're gated behind `RELIABURGER_UPGRADE_TESTS=1`; spawning real binaries under a supervisor takes minutes, too slow for the default CI test job, so they live in their own workflow job like the runc and eBPF suites). Next: teaching the *cluster* about upgrades: state in Raft, and a leader that walks the fleet.

## 14.8 Where upgrade state lives

A rolling upgrade across a cluster is a long-running process with a coordinator — and the coordinator is a node that will itself be upgraded before the run ends. If the plan lived in the leader's memory, "leader upgrades last" would be a paradox: transferring leadership would forget the plan. So the plan lives where everything durable lives in Reliaburger: the Raft-replicated `DesiredState`.

```rust
/// The rolling binary upgrade in progress, if any (at most one).
#[serde(default)]
pub active_upgrade: Option<ClusterUpgradeState>,
/// Completed/abandoned cluster upgrades, newest last (bounded to 20).
#[serde(default)]
pub upgrade_history: Vec<ClusterUpgradeState>,
```

`ClusterUpgradeState` is the whole plan as data: target version, signatures, worker parallelism, direction (upgrade or rollback), the cluster phase (`Preparing → UpgradingWorkers → UpgradingCouncil → TransferringLeadership → UpgradingLeader → Completed`, with `Paused { reason }` as the escape hatch, and `Aborted { reason }` for a pause the operator ended; see "A pause with no way out" at the end of the chapter), and one `NodeUpgradeRecord` per node: role, address, observed version, per-node phase. When leadership moves mid-run, the new leader reads this and continues from exactly where the old one stopped. No handover protocol; the handover *is* the replication that already happened.

Two new log entries drive it, and their design follows the deploy machinery from Chapter 7: `UpgradeUpdate { state }` (last-writer-wins full replacement; only the leader's orchestrator writes, so merging semantics would be complexity without a customer) and `UpgradeClear { upgrade_id }` (archive to bounded history). The clear checks the id: a stale clear racing a newer upgrade must not delete the wrong run.

0.3.0 split a third entry off the first, `UpgradeStart { state }`, after a review of the OS rollout (Chapter 15a) found that the same "write" did two jobs. The orchestrator reads the run, spends seconds probing a node, then writes what it learnt. If an operator ends the run in between, archiving it and clearing the slot, that late write found an empty slot and filled it, so the run came back. Now a start only lands in an empty slot (or over a paused run, which is how a resume works) and with an id that's never run before, and an update only lands on the active run with the same id while it hasn't ended. Anything else gets `CouncilResponse::Refused` with a reason, which the handlers turn into a 409.

The paused-run exception needed tightening too. `UpgradeStart` carries `replaces: Option<ReplacesPaused>`, naming the paused run it takes over: `Resume { id }` for `relish upgrade resume`, which carries the run on under a new id, or `Supersede { id, reason }` for a rollback, which ends it. The rollback used to archive the paused run (two writes) and then start itself (a third), and an OS rollout starting in between got the rollback refused, leaving the paused run archived and nothing rolling back. Now the state machine archives the superseded run, marked aborted, in the same entry that starts the rollback. It's one entry, so it's all or nothing.

### The rule that can brick a cluster

Here's the part to read twice. The Raft log entries and the council's Raft RPC both carry `RaftRequest`, and `RaftRequest` is serialised as **self-describing JSON**: serde tags each enum variant by its *name* (`{"AppSpec": {...}}`), not by a numeric index. (This is the same reason the snapshot uses JSON, and the same lesson Chapter 2 learned the hard way: `RaftRequest` embeds config types like `replicas = "*"` that need serde's `deserialize_any`, which a positional format like bincode can't drive. So the log had to become self-describing.) Which sets the compatibility rule:

**A parseable entry is not a compatibility contract.** Renaming a variant breaks every old log entry with that tag. Adding one is subtler: a newly elected leader may emit it while an old follower is still running, and that follower can't decode it. Leader-last ordering makes that less likely; it can't stop an election. So we don't pretend that "it parses" means "it's compatible".

For 0.1.0 the promise is deliberately narrow:

- **Fresh clusters only.** 0.1.0 doesn't load data written by pre-release development builds. Each node writes a `state-format.json` stamp into its data directory before opening any subsystem, and refuses unmarked or mismatched data rather than guessing, leaving it untouched so you can keep a copy. The stamp is written through a temporary file and renamed into place. That file is named `.state-format-*` because a crash between the two steps leaves it behind; the next start removes it instead of mistaking it for unversioned state (#2053).
- **Two generations, not one version.** Every binary advertises a *protocol* generation (what it speaks on the wire) and a *state* generation (what it writes to disk: Raft snapshots, backups, the stamp). They're plain integers in `src/compatibility.rs`, independent of the product version.
- **Rolling upgrades and rollbacks need an exact match of both.** Product versions may differ; the generations may not. An incompatible change bumps the relevant generation, and migration between generations is designed separately when we need it.

```rust
/// Formats understood by one binary. Equality is the initial rolling-upgrade policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compatibility {
    /// Cluster protocol generation, independent of the product version.
    pub protocol: u32,
    /// Durable state generation, including Raft snapshots and sealed backups.
    pub state: u32,
}
```

`Copy` in the derive list means the struct is copied bit-for-bit on assignment, like a C struct, instead of being moved. That's fine for two integers, and it lets `require_current(self)` take the value without anyone losing it.

Every boundary checks the pair. Raft requests carry both generations, gossip rejects a mismatch before touching membership, reporting frames carry a fixed header, and a joining node has to match before it reveals its one-time token. Absent evidence is a refusal.

#### A refusal you can act on

A refusal is only as good as its first line. The 0.1.0 version said `invalid or incompatible state format at /var/lib/reliaburger/data/state-format.json; preserve the data and use a compatible binary`. Correct, and nearly useless. It didn't say which format it found, which one it wanted, or what "a compatible binary" might be. And `journalctl` cuts long lines at the terminal's width, so the part a user saw was mostly a path. A user who'd swapped in a newer dev build (issue #241) had no way to tell what went wrong or what to do about it.

So every refusal now leads with the pair, then the remedy, then a link to the policy:

```text
incompatible state format: found 63; this binary (reliaburger v0.2.0 (465fdeb)) needs 68. Pre-1.0 builds don't migrate state: run the reliaburger release that wrote /var/lib/reliaburger/data/state-format.json, or move the data aside and recreate the cluster. See https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#compatibility-before-100
```

A stamp from another generation used to share a variant with a corrupt one. They're different problems (one has an answer, the other doesn't), so the number now travels in its own variant:

```rust
#[error(
    "incompatible state format: found {found}; this binary ({}) needs {expected}. \
     Pre-1.0 builds don't migrate state: run the reliaburger release that wrote {}, \
     or move the data aside and recreate the cluster. See {POLICY_URL}",
    this_binary(),
    .stamp.display()
)]
StateMismatch { stamp: PathBuf, found: u32, expected: u32 },
```

Two bits of `thiserror` syntax are new here. `{found}` names a field of the variant, as before. The arguments after the string are extra format arguments, like trailing arguments to C's `printf`. They can be any expression, and a leading dot (`.stamp`) means "this variant's field", so `.stamp.display()` calls a method on it. `{POLICY_URL}` isn't a field at all: Rust's format strings capture a name from the surrounding scope, and a module-level `const` counts. The backslash at the end of a line continues the string literal and swallows the next line's leading whitespace, so the message stays one line on screen and readable in the source.

`this_binary()` names the release and, when the build knew it, the commit, reusing the same `describe` that `relish --version` prints (`v0.1.3 (465fdeb)`). Two dev builds can share a version number and still hold different code, so the commit is what tells a user which one refused.

The join refusal gets the same treatment. It used to wrap the mismatch as `cluster member rejected the join: ...`, which blamed a member that never rejected anything: the joiner itself refused the member's formats after asking for them (then on `/v1/version`; see below for why it now asks `/v1/cluster/ca`). `JoinClientError::Incompatible` now carries the `CompatibilityError` through `#[from]`, so `?` converts it and the message starts `cannot join: incompatible cluster formats: found protocol 46, state 63; this binary (...) needs protocol 51, state 68`.

The tests pin the order, not just the content. A helper takes everything before the first `". "` and checks that it holds both numbers and the version, so a future edit can't push the key facts past the point where the journal cuts the line.

A candidate binary gets checked too, before it's staged. Run `bun --compatibility` and it prints the pair as JSON without loading config or starting a runtime. The upgrade manager verifies the release signature first, writes those verified bytes to a private temporary file, runs *that* copy with `--compatibility`, and caps the output at 4 KiB with a sixty-second deadline (it used to be ten; see below). Why a copy? Checking the download path and executing it later would let the file change in between. `NamedTempFile::into_temp_path` hands us a path that deletes the file when dropped, and closes our writable descriptor first, because Linux refuses to execute a file that's open for writing (`ETXTBSY`, "text file busy"). Even then, the full test suite caught the occasional `ETXTBSY`: another thread forking at the wrong moment briefly inherits the descriptor. That's a [known race in process launching](https://github.com/rust-lang/rust/issues/114554), so the probe retries that one error within the same deadline. Retrying can't turn an incompatible binary into an accepted one.

### The deadline was timing macOS, not the candidate

Ten seconds sounds generous for a program that prints twenty bytes. It wasn't always enough. Two tests kept timing out on macOS, in CI and on loaded Macs, and passed every time we ran them alone: `verified_upgrade_probes_survive_concurrent_process_creation` (32 probes at once while four tasks spawn `true` in a loop) and the agent's `an_upgrade_execs_only_after_its_answer_is_delivered`. The agent test's own diagnostics said the candidate script hadn't even run its first line by the time the ten seconds were up.

Nothing failed on the machine we were debugging on, under any load we threw at it. That turned out to be the clue. macOS assesses the first exec of every new executable file before letting it run (`syspolicyd` does it, part of Gatekeeper and XProtect), and it skips that for programs started from a terminal that has the "Developer Tools" permission. A CI runner, a launchd service and a sandboxed agent don't have it. So we wrote a ten-line C launcher that starts a program as its own "responsible process" (`posix_spawn` with `responsibility_spawnattrs_setdisclaim`), which drops the terminal's exemption, and measured:

- `posix_spawn` returns in about 1 ms. The wait comes after, before the child runs any of its own code.
- A fresh shell script waits about 0.13 s. A fresh copy of a release `bun` (104 MB) waits about 1 s, and a fresh copy of the 800 MB debug test binary about 7.5 s. Run the same file again and it starts in milliseconds.
- Assessments go one at a time across the whole host. 32 fresh scripts launched together took 12.9 s; four fresh `bun` copies answered after 1.0, 1.9, 2.9 and 4.1 s. A tiny script launched just after a fresh 800 MB binary waited 6.0 s.

The probe always writes a fresh private copy (that's the point of the copy), so every probe pays for one assessment and waits behind every other new executable the host is starting. The 32-probe test built a 32-deep queue all by itself. The agent test queued behind whatever else was going on: freshly built debug binaries launched by the rest of the suite, the upgrade gate's copies of `bun`, another build. Under the disclaimed launcher with eight loops copying and running `bun`, both tests failed 40 runs out of 40, the agent test with exactly the signature from CI.

So we changed three things, none of them a retry:

1. **The bound is now 60 seconds** (`QUERY_DEADLINE` in `src/upgrade/compatibility.rs`). It's still a hang guard: a candidate that answers takes milliseconds, and one that hangs still gets refused. Sixty seconds covers about 55 release-sized assessments queued ahead of ours, or about eight debug-sized ones, where ten covered barely one debug build. The leader's directive request has no client timeout of its own, so nothing else had to move.
2. **A timeout says how far the candidate got.** The probe now waits for the end of the answer and the exit separately in a `tokio::select!` loop, noting when each happens. Both `read` and `wait` are cancel-safe, so the branch that loses a round drops nothing. The error reads `compatibility query timed out after 60s (launched as pid 4242 after 2ms, no output, still running)`, which tells "never got to run" apart from "ran and said nothing".
3. **The 32-probe test keeps four probes in flight**, with `buffer_unordered(4)`. They still overlap each other and the fork churn, which is what the Linux `ETXTBSY` race needs, but they no longer measure macOS's queue. A node only ever runs one probe at a time.

One Rust detail bit us on the way. The test first built all 32 fixtures, then moved each into an `async move` block that only used `fixture.manager`. Since the 2021 edition a closure or async block captures just the fields it names, so the fixture's `TempDir` field stayed behind and was dropped the moment the stream's `map` closure returned, deleting the candidate before the probe could read it. A `let fixture = fixture;` inside the block makes it take the whole struct.

Tests and CI got one more change: `make test` now depends on `make warm-executables`, which builds the `[[bin]]` targets and runs each once with `--help` (`scripts/ci/warm_executables.py`, macOS only). nextest already runs every test binary once to list its tests, so after that step no freshly built binary of ours pays its assessment inside a test's deadline.

That step had a hole we only found in 0.2.1. It built the binaries with `cargo build --bins`, which picks features without the dev-dependencies, so nextest's own `cargo test --no-run` rebuilt the library and the binaries with different features, and replaced the very files the step had just warmed. The step now runs `cargo test --no-run` itself, so it warms exactly what the suite launches and nextest has nothing left to build. Chapter 15 has the story and the timings ([#846](https://github.com/reliaburger/reliaburger/issues/846)).

Four probes in flight still meant 32 assessments in a row, and in October the test ran into nextest's one-minute limit during a `make ci` beside other agents' builds ([#1078](https://github.com/reliaburger/reliaburger/issues/1078)). Under the agents' load alone it took 5 to 6 s, about 0.58 s a probe, which is one assessment each. With three loops copying an 840 MB test binary to a new file and running it, the way a build-and-test cycle does, it failed 10 runs out of 10. A probe waits behind every new executable on the host, so the test's length was set by its neighbours, not by our code. Then we checked the premise. The race the 32 probes give chances to is Linux's: a short script that runs a file it still holds open for writing gets `ETXTBSY` on Linux and runs fine on macOS. So on a Mac the extra probes were catching nothing. Linux keeps 32; everywhere else the test runs one round of four (`const PROBES: usize = if cfg!(target_os = "linux") { 32 } else { 4 };`, where `cfg!` is the expression form of `#[cfg]` and folds to a constant at compile time). Under the same three loops it passed 20 runs out of 20. The slowest took 53 s, which is how long a single new executable can wait on a Mac that busy.

Tests cover mismatched gossip and Raft messages, refused development state, rejected joins, signed-but-incompatible executables and rollback refusal. Test fixtures that model a *compatible* peer take their pair from `compatibility::CURRENT` rather than hard-coding numbers. We learnt that one when a state bump turned ten unrelated tests red at the compatibility check instead of at the behaviour they were meant to test.

That fresh-cluster promise outlived 0.1.0. We sketched a stricter rule for after the release: bump a generation only for a change old nodes can't read, ship a migration with every bump, and let additive JSON fields through without one. Then we asked who it would serve. Before 1.0.0 every release is a development release, and every migration is code we'd have to test and then carry for a cluster you could simply rebuild. So the rule waits for 1.0.0. Until then, any incompatible change bumps its generation, nodes refuse old peers and old state, and you start a fresh cluster.

Two lines of work bumping the same counters is where this gets fiddly. The 0.3.0 appliance work lives on its own merge train, and it added two things to the council's log and state: the OS rollout (`RaftRequest::OsRolloutUpdate` and `OsRolloutClear`, with `DesiredState::os_rollout` and its history) and the cluster-wide council size (`RaftRequest::CouncilSize`, `DesiredState::council_size`). Meanwhile main moved on to 48/65 for 0.2.0's jobs. The two bumps don't add up by themselves: the train said 36/51, main said 48/65, and a merge that kept either number would let a train binary talk to a main binary that can't read its Raft entries. So the merge takes the larger pair and goes one past it, 49/66, and `peers_and_state_from_before_the_appliance_train_are_refused` pins main's 48/65 as a generation the train must refuse.

The next merge, after 0.2.0 and the 0.2.1 cluster-safety train, found a third line in the way. Main was at 52/69, and the 0.2.2 train had already taken 53/70 for its own formats. One past main would have given the appliance train 53/70 as well: two different formats under one pair, which is exactly what the pair exists to prevent. So the train skipped to 54/71, and the test pinned both 52/69 and 53/70 as generations it refuses.

Main then skipped in its turn. 0.2.3 kept 0.2.2's 53/70, and 0.2.4 jumped over the appliance train's 54/71 to 55/72, so no two formats ever shared a pair. When the 0.2.4 train merged in, the appliance train went one past it again, to 56/73. The test now pins 0.2.4's 55/72 as the generation before the appliance, and 0.2.2's and 0.2.3's 53/70 beside it.

### Cordoning

While a node swaps binaries, the scheduler shouldn't hand it new work. The mechanism is two small pieces: `ClusterUpgradeState::is_node_cordoned` says whether a node's record is in an actively-swapping phase (`Directed` or `Verifying`; a `Pending` node keeps taking work until its turn actually comes; cordoning the whole fleet at once would be a self-inflicted capacity outage), and `meat::filter::apply_upgrade_cordon` flips those nodes' `ready` flag in the scheduler's cache, which the existing filter already respects. No new filter logic: readiness was designed as the "don't place here" bit, and upgrades are just one more thing that clears it.

Tests: `cargo test --lib council::state_machine` (the update/clear/bounded-history/compat set) and the filter tests. Next: the orchestrator that actually walks the fleet.

That cordon didn't last. In 0.4.1 (#2106) the cluster got one cordon record for every reason a node takes no new work, and the upgrade became one writer of it ([Moving Day](20-moving-day.md#why-three-cordons-became-one)). The state machine writes the upgrade's marks (the `Directed` and `Verifying` nodes) in the same Raft entry as each `UpgradeStart`, `UpgradeUpdate` and `UpgradeClear`, so the run and its cordon can't disagree after a crash, and `apply_upgrade_cordon` is gone. One behaviour changed on purpose: clearing `ready` had also moved the node's replicas away, which nobody chose and a bun upgrade doesn't need, because its workloads survive the `exec`. The upgrade's cordon now keeps new work off and leaves the running work alone.

## 14.9 Workers first, leader last

Why that order? Blast radius, then arithmetic. Workers are individually expendable: the scheduler routes around any one of them, so they absorb a bad release cheapest, in configurable batches (`--parallel`). Council members carry Raft, so they go strictly one at a time: with 3 voters, quorum is 2, and one member mid-restart is exactly as many as you can spare (5 voters can spare 2, but one at a time keeps reasoning simple: a second is only directed after the first reports healthy). The leader goes last because it's the orchestrator; by the time its turn comes, every other node has proven the new binary works *in this cluster*, and the machine that directs its upgrade is already running it.

There's a trap hiding in "with 3 voters you can spare one". You can spare one *live* voter. If a voter is *already* down (a hardware fault, a network partition, whatever), then a 3-voter council is really running on 2 live votes, and taking a second down for its swap drops you to 1, below quorum, and the cluster loses its leader for the whole bounce (or forever, if the swap goes wrong). So the quorum check counts **live** voters, not configured ones. It cross-references the Raft voter set against the gossip `Alive` view (bridging Raft's numeric ids to gossip names through the same stable hash the rest of the cluster uses), and refuses the next council step whenever taking one more down would leave fewer than a quorum standing. The leader always counts itself live: it's the thing running the check. `live_quorum_headroom_ok(configured, live)` is a two-line pure function, and its unit tests pin exactly the boundaries that matter: 3 voters with one already dead is refused, 5 voters with two dead is refused, and the fully-live cases proceed.

The orchestrator (`src/upgrade/orchestrator.rs`) has three layers, testability decreasing as consequence increases, the same pattern as §14.6:

1. **`step`**: one tick of the walk, generic over a `NodeControl` trait (probe a node, send a directive). Every behaviour test runs against a mock cluster in a `HashMap`; not one of them opens a socket.
2. **`HttpNodeControl`**: the trait's boring production body, reqwest calls to each node's API with the cluster service token.
3. **`run_orchestrator`**: the driver loop, spawned on every cluster node. Every 3 seconds, *if I am the leader and an upgrade is active*, run `step`, persist to Raft if anything changed.

### Idempotency is the resume story

Every `step` begins by *polling reality* (`/v1/version` on each node it cares about) rather than trusting its own records. This one habit collapses a pile of failure modes into non-events:

- A `Pending` node that's somehow already at the target (leader crashed after directing it, before recording it)? First poll says so; it's marked `Healthy` without ever being directed. There's a test named for it: `resume_skips_nodes_already_at_target`.
- A directive sent but lost (node rebooted at the wrong moment)? `Directed` nodes that don't show an upgrade in flight get the directive re-sent next tick, and re-sending is safe because the node side is idempotent on `upgrade_id` (§14.6). We *chose* send-then-record over the classic record-then-send write-ahead: with idempotent directives, the worst outcome of either crash window is a retry, and retries are free.
- A leadership change mid-walk? The new leader's copy of the loop reads the same Raft state and its first `step` re-polls everything. Resuming *is* the normal path; there is no special recovery code.

Failure detection also falls out of polling. A node that was `Verifying` and reappears on its *old* version, no upgrade in flight, has self-reverted (§14.4 did its job): mark it `Failed`, pause the whole run. A node that vanishes entirely trips a stuck-node timeout. Per the design doc, cluster-level reaction to failure is deliberately *pause and tell the operator*, not auto-rollback of the fleet: one node's revert is contained, but yanking N healthy nodes back because one disagreed multiplies the blast radius on the worst day. `upgrade resume` returns `Failed` nodes to `Pending` (where the poll-first habit sorts out what actually needs doing) and re-enters the earliest unfinished group.

One more thing has to be true before a node counts as *done*, and it's easy to miss: the node has to be back in the **gossip mesh**. HTTP-healthy at the target version is necessary but not sufficient: a process can come up, answer `/v1/health`, and still be isolated from the mesh (a firewall that didn't reopen, an interface that didn't come back). An isolated node takes no service traffic and its vote doesn't count; calling it "upgraded" and moving on would quietly shrink the cluster one node at a time. So the `Healthy` transition needs all three: target version, HTTP-healthy, *and* `Alive` in the current gossip snapshot. A node that's healthy-but-not-in-gossip is held in `Verifying` until it rejoins, and if it never does, the stuck-node timeout catches it and pauses the run, which is exactly the operator's cue that something's wrong with that box. The two unit tests spell out the difference: same probe (healthy, on target), one with the node in the gossip-alive set and one without: the first completes, the second doesn't.

### The replacement must prove rejoin locally too

The leader's check isn't the only one. The upgraded node itself decides whether to commit its new binary or revert, so it needs its own proof. It removes its upgrade marker only after it has survived `boot_grace_secs` *and* its own gossip transport has received a direct acknowledgement from a peer within `gossip_rejoin_secs`. Membership restored from disk or a configured seed list doesn't count. The observation lives in a `watch::Receiver<bool>` that starts at `false` and is never saved, and `tokio::join!` waits on the grace timer and the gossip deadline at the same time, so a long grace period can't stretch the rejoin deadline. If either fails, the node writes `RevertPending` and exits, and the supervisor brings back the old binary, which adopts the same workloads.

When do those two clocks start? At first they started as soon as the new binary had recovered its marker, before its API answered anything. That measured the wrong thing (#771). `/v1/version` reports the hash of the running binary, so a replacement can't say what it runs until that hash is ready. A debug `bun` is 581 MB. On a Mac at a load average of 150, hashing it took up to 7.2 seconds, longer than the whole five-second rejoin window that the isolated-node test uses. The replacement spent its window unable to answer, then reverted before anyone could see it. The deadline wasn't measuring the node's time to rejoin. It was mostly measuring the hash.

So the verification task now starts after the API task, and `upgrade::rejoin::verify_after_answerable` waits for the replacement to become answerable before it starts either clock. Bun passes the hash itself as that future: `running_binary_sha256()` awaits the `OnceCell` that the boot task is filling. The function is generic over any `F: Future`, which lets the unit tests pass `tokio::time::sleep` or `std::future::pending()` in its place and check the timing under paused time. A peer's acknowledgement that arrives during the hash still counts, because the `watch` receiver keeps the latest value. And a hash that never finishes (a hung disk, say) can only delay the clocks by one `gossip_rejoin_secs`, so the node still reaches a verdict instead of leaving its marker in flight forever.

We could instead have made `/v1/version` answer at once and report the digest as pending. That would change what every reader of `binary_sha256` has to handle: the leader's same-version gate, the orchestrator's re-check when a node reaches the target, and `relish`. They'd all need a third state, and a "pending" that slipped through would be read as "unknown bytes", which the gate refuses. Moving when the clock starts changes one task and nothing on the wire. The cost is that a slow hash lengthens a replacement's total verification time, by at most one rejoin period.

### A cluster of one

That rule had a hole, and it took until 1 December 2026 to find it ([#2607](https://github.com/reliaburger/reliaburger/issues/2607)). We were measuring a small install on a 1 GiB VM, one node, and ran `relish upgrade start --binary`. The new Bun booted, adopted its workloads, answered `/v1/version`, and sixty seconds later put the old binary back. Every time. It was waiting for a peer to acknowledge it, and a one-node cluster has no peer. So the quickstart's `--nodes 1`, or a single box in a home lab, could never upgrade itself.

Why didn't a test catch it? Because one did, and it said the revert was correct. The node suite (`make test-upgrade-node`) runs one real Bun, and most of its tests run it standalone, without `--cluster`. A standalone node has no gossip, so its replacement skips the rejoin check altogether. The one test that started the node with `--cluster` was there to prove the opposite of what we wanted: called `isolated_replacement_reverts_without_restarting_its_workload`, it started a cluster-mode node with no seed and asserted that its upgrade *reverted*. To that test, a node with nobody to talk to was a node cut off from its cluster. A one-node cluster is exactly such a node, so the test enshrined the bug. The cluster suite (`make test-upgrade-cluster`) never started fewer than three nodes. Each suite was right about what it checked. Nobody had asked about a cluster of one.

The two cases look the same from inside the new process: no peer answers. What tells them apart is history. A node that had peers when its upgrade started and hears from none afterwards has lost them, and committing would be committing blind. A node that had none to begin with can't expect any. So the decision has to be taken *before* the swap, by the old binary, and carried across the `exec` in the marker:

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MembershipAtStart {
    #[default]
    HadPeers,
    SoleMember,
}
```

The agent fills it in as it starts an upgrade or a rollback, from gossip's live members, which include the node itself and count a *suspect* peer as live. A doubt about a peer never relaxes the check. The replacement reads the field, never its own view after boot, because after boot a partitioned node sees an empty cluster too.

`#[serde(default)]` on the new field matters more than it looks. The marker is the one file where two releases talk to each other: the old binary writes it and the new one reads it. A marker written by a release that doesn't know the field must still parse, and `default` makes the missing field `HadPeers`, the stricter answer. Without it, serde would refuse the whole marker, and Bun archives a marker it can't read as stale and boots normally. That would turn "can't tell" into "commit without checking". It also means a marker from 0.3.4 or earlier reads as `HadPeers`, because that old binary records nothing, so a one-node cluster upgrading from it would still revert. We'd rather that than guess. In practice no 0.3.4 cluster gets that far: 0.3.5 changes the cluster formats (#2611), so its leader refuses the upgrade before any marker is written, and every 0.3.4 cluster, one node or more, is reinstalled to get 0.3.5. A one-node cluster upgrades itself from 0.3.5 to a later release with the same formats.

What does a sole member prove instead? Not just that its API answers; the API answering is what the clocks wait for before they even start. It proves it leads its own council: openraft's metrics report `current_leader == Some(id)`. A one-voter council elects itself as soon as its election timer fires, so a healthy one-node cluster passes well inside the deadline. A worker that was cut off at the start, so it looked alone, leads nothing and still reverts, and a voter in a bigger council can't win an election without a quorum of peers. The evidence became an enum, so the three cases can't be mixed up:

```rust
pub enum RejoinEvidence {
    Standalone,
    PeerAck(watch::Receiver<bool>),
    PeerAckOrOwnLeadership {
        peer_ack: watch::Receiver<bool>,
        metrics: MetricsReceiver,
    },
}
```

A sole member still accepts a peer's acknowledgement. Gossip can be empty for a moment after a restart, before it has heard from anyone, and a follower of a larger council caught in that moment would otherwise revert for no reason. The waiting is a `tokio::select!`, which polls both futures and finishes with whichever completes first, dropping the other. In Go you'd write a `select` over two channels. The difference is that Rust's version cancels the loser by dropping it, with no goroutine left behind.

The first draft didn't compile, and the reason is worth a paragraph. `watch::Receiver::wait_for` returns a `watch::Ref`, a guard holding the channel's read lock, so the caller can look at the value without copying it. The draft kept that guard in a variable and then awaited `std::future::pending()` when the channel had closed. The compiler refused to `tokio::spawn` the result: a `Ref` isn't `Send`, so a future holding one across an `.await` can't move between threads. That refusal also caught a real bug. A read lock held across an await is how two of our tasks once deadlocked ([#1273](https://github.com/reliaburger/reliaburger/issues/1273)). The fix is to keep only a `bool` from the statement, `wait_for(...).await.is_ok()`, so the guard is dropped at the semicolon.

The tests now pin both sides. The node suite's cluster-mode test is `a_one_node_cluster_commits_its_upgrade`, and it checks that the workload kept its pid. The cluster suite gained `a_one_node_cluster_upgrade_commits`, the issue's own scenario through `/v1/upgrade/start`, and `a_node_whose_peers_vanish_after_the_swap_reverts`. That one sends a directive straight to the second node of a two-node cluster, stops the first the moment the directive is accepted, and expects a revert. The marker said "had peers", so silence after the swap means revert.

### The leader goes last — in place

The original design called for the leader to *transfer* leadership to an already-upgraded member, then upgrade as a follower. We built that, and it failed the integration test in an instructive way. openraft 0.9 has no `transfer_leader`; the closest primitive is `Raft::trigger().elect()`, "call an election on yourself". So the old leader asked an upgraded member to campaign — and it never won. Raft has an *anti-disruption* rule (leader-stickiness): a follower that's recently heard the leader's heartbeat refuses to vote for a challenger, precisely so a flaky node can't unseat a healthy leader. A live leader replicating happily is unseatable this way by design.

(Amusingly, an earlier version of this test *passed*, because at that point nothing else wrote to Raft, so once the workers and council were done the log went quiet, the heartbeats were the only traffic, and the challenger squeaked through. The moment the cluster grew background writers (a scheduler, an autoscaler), the log stayed busy and the transfer wedged forever. A test that passes for a reason you didn't intend is a landmine.)

The honest fix is to stop fighting Raft: **the leader upgrades in place, last.** It execs itself like any other node. Exec is sub-second; a council of three or more keeps quorum through the bounce (losing one voter of three still leaves two, a majority); and when the node comes back (reclaiming leadership, or yielding to whoever the followers elected in the interim), the current leader's orchestrator does what it always does, polls reality, sees the former leader now healthy on the target version, and marks the run complete. No special path, just the poll-first idempotency from earlier doing its job. `TransferringLeadership` survives as a one-tick pass-through to `UpgradingLeader` (and a place to hang this explanation); `/v1/cluster/elect` survives as a manual admin tool for moving leadership before planned maintenance. (It only became reliable in 0.2.1: the old leader now holds its own elections while the new voter campaigns, or it tends to win straight back. Chapter 2 tells that story.) The whitepaper's "transfers leadership and upgrades last" became "upgrades last, in place": same guarantee (the leader is the last thing to move, and quorum never drops), simpler mechanism.

The lesson is worth more than the feature: when a distributed primitive resists you, check whether you're working *against* a safety property. Leader-stickiness wasn't in our way by accident: it's the same rule that stops a partitioned node from disrupting a healthy cluster. The design that respects it is shorter than the one that fought it.

### What the API gained

`POST /v1/upgrade/start` (admin, leader): the plan — target version, hashes and signatures, `parallel`, the registry address nodes should fetch from, and the node list. The client names *which* nodes to upgrade, but it does **not** get to say what those nodes are. The leader rebuilds each node's role (from the Raft voter set and current leader) and address (from gossip membership) server-side and validates the request against its own view. Why bother? Because the roles decide the rolling order, and the leader-last invariant is load-bearing: a caller who could label a live leader "worker" (or a worker "leader") could make the real leader upgrade first-and-disruptively, or point directives at another host entirely. So a spoofed address, or any claim that crosses the leader boundary, is rejected; a harmless worker↔council relabel among non-leaders is quietly corrected to the authoritative role. Either way the plan the orchestrator walks is built from the leader's truth, never the client's claim. `GET /v1/upgrade/cluster` reads the replicated state from any node. `resume` and `cluster-rollback` do what they say: rollback runs the same walk with `direct_rollback` directives and no distribution step, since every node still has the previous binary on disk (§14.3's retention earning its keep).

There's a catch in "the leader's truth", and a CI run found it for us. The rollback test upgrades a four-node cluster, then immediately asks the leader to roll it back. It got a 400: `address for node "n1" is "127.0.0.1:36685" but the cluster sees "127.0.0.1:45611"`. Port 45611 appeared nowhere in the logs. n1 had listened on 36685 before and after its upgrade. So where did 45611 come from?

From arithmetic. The leader upgrades last, so it had just restarted, and a restarted node learns its peers in two steps. First, some member sends it a membership sync, which says "n1 is alive at gossip port 57888". Later, n1's own gossip arrives, stamped with the API address n1 advertises. Between the two, the membership table fills the gap by shifting the gossip port by the leader's *own* gossip-to-API offset: 57888 + (41165 − 53442) = 45611. That guess is right on a production fleet, where every node uses the same ports, and wrong on any host running several nodes with independently picked ports. The validation compared the client's correct address with the guess and called the client a liar.

The fix keeps the guess where it's harmless and stops it being treated as an identity. `NodeMembershipInfo` now says whether its address was advertised, and the authoritative view carries `address: Option<String>`, built with `member.api_advertised.then(|| member.address.to_string())`. `derive_upgrade_nodes` refuses a node whose address it doesn't know yet with `PlanError::AddressNotAdvertised`, and `PlanError::is_transient` maps that to a 503 ("retry shortly") rather than a 400, because the request isn't wrong, only early. `/v1/cluster/nodes` stopped publishing guesses too, so relish reports "no advertised API endpoint" instead of quietly building a plan around one. Would accepting the client's address when we have nothing better have been simpler? Yes, and it would also undo the whole point of UPG2.

`cargo test --lib upgrade::orchestrator`. Next: the operator's steering wheel, `relish upgrade`.

## 14.10 Driving it from relish

Everything so far is machinery an operator never touches directly. The interface is six subcommands, and the design goal for all of them is the same: an upgrade is a scary operation, so the CLI should make the state of the world *legible* at every step.

```
relish upgrade check                   # anything newer than what I'm running?
relish upgrade plan v0.2.0             # what would happen, in what order?
relish upgrade start v0.2.0            # do it (network)
relish upgrade start --binary ./bun-v0.2.0   # do it (air-gapped)
relish upgrade status                  # where are we?
relish upgrade rollback v0.1.0         # undo it
relish upgrade resume                  # carry on after a pause
```

`check` fetches the **release metadata**: a static JSON file listing versions and per-platform artefacts (`{os}-{arch}` keys from `std::env::consts`, so the binary knows its own platform). The metadata is served over HTTPS but deliberately *not* signed: it can at worst advertise versions that don't exist, because nothing executes without the per-binary dual signatures from §14.2. Signing the metadata (TUF-style freshness guarantees) is real hardening we consciously deferred; the trust anchor is the binary signature, full stop.

`start` has two personalities. The network flow downloads the artefact, checks its hash against the metadata, and takes the signatures from the metadata entry. (As first written it also picked the artefact by relish's own platform, took the operator's signature from metadata that never carries one, and read any error as "single node". "The headline command that couldn't", at the end of this chapter, fixes all three.) The air-gapped flow reads a local file and its `.sig` envelope. Either way relish then asks the connected node a question that shapes everything after: *are you a cluster?* (`GET /v1/upgrade/cluster` answers 503 on a single node.) Single node → build a `LocalFile` directive and POST it straight to §14.6's node-level endpoint. Cluster → push the binary as a content-addressed blob to the leader's Pickle registry (a plain monolithic Distribution-API upload; the same registry that serves container images happily serves *our own* binary, which has a pleasing circularity), then POST the plan to `/v1/upgrade/start` and let the orchestrator walk.

Notice what relish deliberately does **not** do: verify the signatures itself. It could (it embeds the same release keys), but the nodes *must* verify regardless (relish is outside their trust boundary), and a relish-side check would give integration tests signed with throwaway keys a false failure. One verification, in the place that matters.

relish still assembles a node list for the start request, but it's no longer the source of truth. The leader rebuilds each node's API address from its own gossip membership table (the address each node advertised over gossip, never a port-offset guess) and its role from the Raft voter set, then validates relish's list against that. So a stale or hand-edited list can't upgrade a node under a false identity: the leader corrects what it safely can and rejects what it can't (see "What the API gained"). relish's job shrinks to *which* nodes and *how many workers at once*; the leader owns *what those nodes are*.

`plan` and `status` are the legibility half. Both are pure functions from data to a string, which makes them perfect **snapshot test** material: `insta::assert_snapshot!(render_plan("v0.2.0", 5, 2, 1, 2))` stores the rendered output in a `.snap` file under version control, and any change to the wording shows up as a reviewable diff instead of a broken `assert_eq` on a multi-line string literal. (First time we've used insta in this book: the workflow is run the test, eyeball the generated `.snap.new`, accept it. The eyeballing is the point: an earlier draft's single-node plan promised a "leadership transfer" with nobody to transfer to, and the snapshot diff caught it.)

```
$ relish upgrade plan v0.2.0 --cluster-size 8 --parallel 2
upgrade plan to v0.2.0 (8 node(s))
  1. workers: 5 node(s) in 3 batch(es) of up to 2
  2. council members: 2 node(s), strictly one at a time
  3. the leader, in place (last)
estimated duration: ~5 min (assuming 45s per node)
workloads keep running throughout (adoption across exec)
```

Without `--cluster-size`, `plan` asks the connected node for the cluster, and its first version had the same flaw `start` once had: any error read as "single node". Point it at a cluster behind a firewall and it printed a calm one-node plan, "the leader, in place (last)", for a fleet of eight it had never seen. That's worse than an error, because it looks like an answer, and an agent reading it has no reason to doubt it. Since #1568 `plan_roles` goes through the same `topology` function as `start`, `status` and `rollback`: only the explicit "no council on this node" 503 means one node, and anything else becomes `UnseenCluster`, which carries the error that hid the cluster and names `--cluster-size` as the way to plan offline. `UnseenCluster(Box<RelishError>)` holds a `RelishError` inside a `RelishError`, and the `Box` is what makes that legal. A Rust enum is stored inline, so an enum that contained itself directly would need infinite size; a `Box` is a pointer to the heap, a fixed eight bytes, and the compiler is happy. In Go every interface value is already a pointer of sorts, so the question never comes up.

`check` gained `-o json` in the same change. The text it printed was built up line by line in a function returning a `String`, so a script had to grep for "upgrade available". Now `check_report` returns a `CheckReport` struct with a `verdict` enum (`up_to_date`, `available`, `needs_fresh_cluster` and so on, through `#[serde(rename_all = "snake_case")]`), the human text is its `Display`, and `-o json` is `serde_json` on the same value. One source of truth, two renderings.

`rollback` mirrors `start`'s cluster/single-node split, with one asymmetry worth explaining: on a single node the version is optional (the node knows its own previous version; §14.6 defaults to the newest installed version older than the running one), but a *cluster* rollback demands an explicit version, because the leader has no single answer to "previous" across a fleet that may have been paused mid-upgrade. Forcing the operator to name the target is friction in exactly the place friction belongs.

Tests: the render functions and address/role derivation under `cargo test --lib relish::upgrade`, metadata parsing under `upgrade::metadata`. Next, the dress rehearsal: a real multi-node cluster upgrading itself end to end.

## 14.11 The four-node dress rehearsal

`tests/self_upgrade_cluster.rs` is §14.7's harness scaled up: four real bun processes, each under its own supervisor loop, forming a real gossip+Raft cluster on localhost. Node 0 bootstraps, the rest join, the council reconciler promotes voters, a leader emerges. Nothing is mocked below the HTTP API; the tests drive exactly the endpoints relish drives.

One honesty note up front. For a long time this harness had no real worker. With four nodes and the original council cap of seven, *every* node should become a Raft voter, and a genuine non-voter would have needed an eight-node harness. So the milestone test labelled one voter "worker" in its start request, and the leader's server-side derivation *corrected* that to `Council`. The walk still went council, council, council, leader, and the test's "worker first" assertion was really checking which council member came first. That's a relabelled voter, not a worker, and #1056 called it out. Since 0.2.1 the council holds an odd number of voters, so four nodes now give three voters and one node that sits out. The milestone test starts four and reads the topology from Raft (more on that below).

"Should become" is doing some work in that paragraph, because for a long time it didn't. The harness picked every port at random, so each node's Raft port sat a different distance above its gossip port. Bun doesn't gossip Raft addresses: it works out a peer's Raft address from the peer's gossip port plus its *own* offset, which is right on a real fleet where every node uses the same ports. On the harness that sum pointed at the wrong port, the leader never reached a node it tried to add, and the council stayed at the one voter that bootstrapped it. The tests still passed, because a walk over learners and a lone leader looks the same from `/v1/upgrade/cluster`. Nobody noticed until #373 pointed out that one test's comment admitted to "a one-voter council" while the module header promised four voters. Now the harness gives every node the same Raft offset, and its start-up waits until the leader's `/v1/cluster/nodes` marks all four as council members. Only then does a rolling upgrade take real voters down, one at a time, against a real quorum. A real council had one side effect: two refusal tests that started two nodes now met a two-voter council, which the leader refuses to roll at all (see "Two voters, no way through" below), before the refusal they were written to check. They start three nodes now. (Since 0.2.1 every other cluster test here starts three: the council holds an odd number of voters, and the harness waits for the full three-voter council.)

**`rolling_upgrade_walks_workers_council_then_leader`** is the milestone test, and the one that starts four nodes. Before it plans anything it asks the leader's `/v1/cluster/council` which members have the `voter` flag set, expects exactly three, and checks that the leader's gossip view marks the same three as council. The fourth node is the worker, and the test also asks *that* node what it thinks it is: `worker` or `learner`, never a voter. Nothing assumes `n3` is the odd one out; the cluster says which node it is.

Then the test lies on purpose. Its start request calls the real worker "Council" and one voter "Worker". Both roles go before the leader, so the leader doesn't refuse the claim, but it records the roles Raft gives the nodes, not the ones the client sent. The test checks the recorded plan says exactly that, so the role correction from the old three-voter fixture is still covered, now in both directions. Push the signed blob to the leader's Pickle, POST the plan, and then just *watch* `/v1/upgrade/cluster` (any node can serve it, it's replicated), recording when each node first reports `Healthy`. The assertions read like the design doc: the worker first; then the two council voters, one at a time; the old leader last; the cluster still has a leader at the end; and all four nodes report v0.2.0.

What it doesn't assert is workload survival. Unlike the single-node case (§14.7), a cluster's scheduler may legitimately reschedule an app while its host node bounces, so pid-identity is the wrong thing to demand here. The single-node suite proves the same-pid guarantee deterministically; this test owns the order.

The milestone test caught its own subtle bug, in the *observer* rather than the machinery: the driver used to write `UpgradeClear` the moment a step returned `Completed`, without persisting that final step first. The archived history therefore showed a stale mid-walk snapshot in which the old leader never reached `Healthy`, and the test's ordering assertion rightly refused to believe the leader had finished. (The bun logs said otherwise, which is how we knew where to look.) The fix (persist the final state, *then* clear) is one of those changes that's obviously correct in hindsight and invisible until a test insists on reading history back.

**`upgrade_failure_pauses_cluster_and_reverts_node`** poisons only the worker's staged binary with the fail-boot sidecar. The worker crash-loops and reverts itself (§14.4); the leader notices and pauses; the other three nodes are asserted untouched. Then the test cures the binary, POSTs `resume`, and the run completes. Writing this test flushed out the best bug of the phase — a genuine distributed-systems livelock:

The worker's crash loop is *fast* (a couple of seconds); the leader polls every three. So the leader often never observes the upgrade in flight: from its chair, the node is `Directed` and silent. When the reverted node comes back, the leader's lost-directive retry helpfully re-sends the directive... and the node, whose marker was cleaned up by the completed revert, *accepts it again*. Crash loop, revert, re-send, forever. Two idempotency mechanisms, each locally correct, composing into a perpetual-motion machine.

The fix has three interlocking parts, and the pattern is worth keeping: **make failure a fact, not an inference.** Nodes remember the upgrade ids they've reverted (it's already in the history file) and refuse to re-attempt them: the loop is now impossible by construction. They advertise those ids in `/v1/version`, so the leader learns "I tried, it failed" as reported truth rather than guessing from version numbers. And `resume` renames the run (`up-…-retry`), because a retry the operator asked for must not look like the re-delivery the node is now rightly refusing. Unit tests pin each part; the integration test proves the composition.

**`cluster_rollback_returns_every_node_to_previous_version`** completes a full upgrade, then walks the whole fleet back to v0.1.0 through the same machinery in `Rollback` direction: no downloads, no distribution, just §14.3's retained binaries earning their keep at cluster scale.

These are the slowest tests in the repository (a couple of minutes each, serialised for the same starvation reasons as §14.7), and the cheapest confidence per line in the whole phase. When someone asks whether the cluster can really upgrade itself, the answer is a test name.

One operational note. These tests used to run only on a real machine, because on a 2-core CI runner "the council never forms". That diagnosis blamed the cores. The port offsets above are the likelier culprit: a council that can't add learners never forms anywhere. CI's acceptance job now runs `make test-upgrade-cluster` on every pull request into `main` that touches code, and the cluster mechanics are also exercised deterministically by the mock-driven `step` unit tests (§14.9).

What remains is bookkeeping: progress ticked, READMEs updated, and this chapter closed out with the lessons that only showed up in the doing.

## 14.12 Lessons learned

**The kernel does the hard part, if you let it.** The headline feature (workloads surviving the upgrade) is mostly a property of `exec()` we chose not to break. Children survive; memory doesn't. Everything we built (records, adoption, file-backed logs) exists to reconstruct *knowledge*, not to keep processes alive. Knowing precisely what a syscall preserves turned a scary feature into a bookkeeping exercise.

**Attach state to artefacts, not processes.** The chapter's recurring trap, in three costumes: the env-var version override (env survives exec, so the wrong version is reported), piped logs (pipes die with their reader, and SIGPIPE kills the workload), and in-memory upgrade state (memory dies at exec, so no revert is possible). The fix was the same every time: put it in a file next to the thing it describes. In a system where processes replace themselves, the filesystem is the only memory you can trust.

**Decide, then act.** The two scariest pieces (the startup rollback decision and the rolling-walk step) are (nearly) pure functions returning data, with thin imperative shells around the unrunnable parts (`execv`, real HTTP). Twenty-six unit tests cover logic that would otherwise need a crashed process or a live cluster per assertion. The shells stayed dumb enough that the eight real-binary integration tests could carry them.

**Idempotency by observation beats bookkeeping by memory.** The orchestrator re-polls reality (`/v1/version`) before every decision, so leader crashes, lost directives, and resumes all collapse into the same code path: look, then act. And where two idempotency mechanisms composed into a livelock (§14.11's revert/re-send loop), the cure was making failure a *reported fact* (nodes advertising "I tried that id and reverted it") rather than something the leader infers from version numbers.

**Wire formats are one-way doors.** Half the design decisions in this phase (D5, D6, the don't-rename-`RaftRequest`-variants rule) were dictated by how each format evolves: the index-positional binary gossip datagrams and the Raft log's name-tagged JSON impose *different* rules, but both bind precisely at the moment old and new binaries must talk. Those constraints were laid down long before upgrades existed. If your system will ever upgrade itself, mixed-version compatibility is a constraint on your *first* release, not your second.

**What we'd do differently.** A self-describing wire format for membership would have let version info ride along in gossip for free (instead of the per-node `/v1/version` poll), and the boot-attempt budget plus grace timers are wall-clock heuristics that a supervisor-integration API (sd_notify-style readiness) would make crisp. Both deferred with eyes open: each would have doubled the phase for a marginal improvement to a path that now has a wall of end-to-end tests standing on it.

The milestone holds: `relish upgrade start v0.2.0` rolls a live cluster onto a new binary: signatures checked twice, workloads never blinking, leadership handed over mid-flight, and a poisoned release walking itself back without a human in the loop. The cluster changes its own tyres at full speed.

Next, Phase 15: teaching Reliaburger to test, benchmark, and diagnose itself with `relish test`, `relish bench`, and the long-promised `relish wtf`.


## Release integration: one metadata document per executable

The upgrade reader already understands a version, a platform and a signed
binary. We keep that schema. `metadata.json` contains Bun, and
`cli-metadata.json` contains Relish. If both appeared in the same platform map,
an older Bun could select the wrong executable. Separate documents make that
mistake impossible without changing the existing reader.

The release workflow builds each platform natively, checks the complete set of
artefacts, and signs their raw bytes with the existing Ed25519 release identity.
It refuses to publish if the supplied private key doesn't match a trusted
public key in the source. Checksums help detect incomplete downloads; signatures
prove who approved the bytes. The distinction matters when metadata and binaries
travel through the same hosting service.

The packaging tests generate temporary keys, validate a real signature, corrupt
the binary, and check that verification then fails. They also reject missing
platforms and an untrusted key. The public release key stays out of the test
fixture. See [the release procedure](../releasing.md) for the operator steps and
remaining candidate-qualification gates.

### Shipping 0.1.0

A tag and a lockfile don't identify the compiler, so release builds pin Rust 1.98.0 and CI separately checks that the declared minimum, 1.97, builds every target with and without default features. Running the whole suite again on 1.97 would repeat the stable run, so we don't. Changing either is a reviewed build-policy change, followed by a new candidate with its own checksum. We never swap the bytes behind an existing tag.

The first release also needed a new signing identity: the development key's private half was gone. That was only possible because 0.1.0 starts with fresh clusters. After a supported release, swapping the public key would strand every installed node, which would reject our next binary. That's why `EMBEDDED_RELEASE_KEYS` is a slice rather than a single key: a future rotation ships a release trusting both old and new keys, then switches the signer, then drops the retired key a release later.

Adoption itself got stricter on the way. The original startup loop treated anything other than "yes, it's running" as a dead workload. If the runtime merely failed to answer, Bun deleted the instance record and swept its identity files while the process kept running. Adoption now returns `Result<usize, BunError>`: the count of adopted instances on success, and an error that stops startup before the API listener opens. Only an explicit "not running" from the runtime allows cleanup, and each runtime call has a ten-second deadline. Reading records follows the same rule: a missing directory is an empty inventory, but a malformed file, a symlink or a FIFO named `.json` is an error. Ten other journals and checkpoints had grown their own copies of that careful read, each with slightly different gaps, so they now all share one function in `src/durable.rs`:

```rust
let record: OwnerRecord = durable::read_json(&path, RECORD_LIMIT, Access::Regular)?;
```

Its signature is `read_json<T: DeserializeOwned>(...) -> io::Result<T>`. `DeserializeOwned` is serde's trait for types that can be built from bytes without borrowing from them, and the compiler picks `T` from the type annotation on the left: the same call returns an `OwnerRecord` here and a checkpoint somewhere else. `Access` says how private the file has to be. Startup also refuses records whose stored instance ID doesn't match their app, namespace and replica fields, rather than inventing a second name for a running workload and later failing to find it.

Finally, the upgrade test suite runs all of this with real binaries and real runc. It signs a copied Bun with a throwaway test key, upgrades and rolls back through the real API, and requires the workload to keep its instance ID, PID and host port through both execs, with its main command running exactly once. A poisoned candidate must revert on its own. A three-node variant upgrades each node, leader last, rolls them all back, and checks that every node still sees the service afterwards. The throwaway key and the failure trigger are test-only; release binaries contain neither.


## Two addresses and one version number

Planning the 0.1.0 soak test meant reading `relish upgrade start` as an operator would, from a laptop, against a quickstart cluster. Two things didn't survive the read.

### Where relish pushes isn't where nodes fetch

The cluster flow used to take one registry address, `{api host}:5050`, and use it twice: relish pushed the binary there, and the same string went into the start request as the place every node should download from. On a quickstart cluster the API host from the Mac is `127.0.0.1`, so relish pushed to `127.0.0.1:5050`. Nothing listens there. The registry forward sits on host port 15050. Pass `--registry 127.0.0.1:15050` and the push works, but now every node is told to fetch from *its own* loopback port 15050, which is empty. The same bug bit anyone running relish on a node against `https://127.0.0.1:9117`: four nodes, each fetching from itself, three of them finding nothing.

It's one address doing two jobs for two audiences. relish stands wherever the operator is; the nodes stand on the cluster network. So `start` now resolves a `RegistryRoute` with two fields:

```rust
pub struct RegistryRoute {
    /// Origin relish pushes to, `scheme://host:port`.
    pub push_origin: String,
    /// `host:port` the nodes fetch from.
    pub fetch_address: String,
}
```

The fetch address comes from the node relish is connected to. relish asks it for its capability report, *as the node reports it* (a managed connection normally swaps in its host forwards, so there's a new `capabilities_as_reported` that doesn't), which gives the node's id and its real registry listener, typically `https://0.0.0.0:5050`. A wildcard listener says nothing about how peers reach it, so relish looks the node up in cluster membership and pairs its gossip IP with the listener's port. The push origin is the connection's declared registry forward when there is one (quickstart writes `https://127.0.0.1:15050` into the local context), and otherwise the API host with that same port. `--registry` still names one address for both jobs, for anyone who wants to decide.

`resolve_registry_route` is a pure function from those facts to a route, so the unit tests read like a map of where relish might be standing: on the Mac through forwards, on a node through loopback, on a remote machine, and against a listener bound to a specific IPv6 address. The cluster suite adds `relish_pushes_through_a_forward_while_nodes_fetch_from_the_cluster_address`. It drives the real `relish::upgrade::start` through a one-shot TCP forward that closes after the push, so a node that tried to fetch through the forward would fail its download, and the walk would never complete.

### An upgrade that swaps nothing

The second gap is quieter. The orchestrator marks a node `Healthy` when `/v1/version` reports the target version, and the node's binary store names files by version. Now build a new bun without bumping the version and `relish upgrade start --binary` it. Every node already reports the target, so the walk marks them all `Healthy` on the first poll and reports success. Nothing was swapped. On a single node it was worse: `prepare` staged the new bytes over `bun-v0.1.0`, the very file the node was running and would revert to.

The fix works at three layers, because each one can be reached without the others:

- **The binary store** refuses to put different bytes under an existing version (`VersionContentConflict`). Identical bytes are accepted and left alone.
- **Nodes report what they run.** `/v1/version` gains `binary_sha256`. Hashing a whole bun is CPU work, so the manager does it once, off the async workers, and caches it in a `tokio::sync::OnceCell`. `OnceCell::get_or_try_init` takes an async closure; the first caller runs it and everyone else awaits the same result. If the closure fails, the cell stays empty and the next caller tries again, which is what you want for an I/O error.

  Doing it on the first request turned out to be a mistake. A debug bun is over 500 MB, and on a loaded host the first `/v1/version` took longer than the 10 s a joining `relish` allows for its compatibility check, so `relish join` failed with "failed to reach cluster member" against an API that was up ([#765](https://github.com/reliaburger/reliaburger/issues/765)). Bun now calls `spawn_running_binary_hash` at boot, which `tokio::spawn`s a task that fills the same cell, and the hash reads the file in 1 MiB chunks instead of loading it whole. The `OnceCell` makes the change small: a request that arrives while the boot task is still hashing awaits that attempt instead of starting a second one.

  Hashing at boot had a catch of its own ([#816](https://github.com/reliaburger/reliaburger/issues/816)). The hash first ran under `tokio::task::spawn_blocking`, Tokio's pool for work that would otherwise stall an async worker. When `main` returns, it drops the runtime, and dropping a runtime waits for every blocking-pool task to finish. Async tasks get cancelled at their next `.await`; a thread halfway through a `read` loop has no `.await` to cancel at. So a start-up error raised after the hash began, say the refusal to change durable ownership mode, sat silent until the whole binary was hashed: 2.5 s on an idle VM, about 17 s under load. Bun didn't even print the error until then, because `main` prints it after `block_on` returns and the runtime is gone.

  The fix hands the hash to a plain `std::thread` that nothing joins and sends the digest back on a `tokio::sync::oneshot` channel:

  ```rust
  let (digest_tx, digest_rx) = tokio::sync::oneshot::channel();
  std::thread::Builder::new()
      .name("binary-hash".to_string())
      .spawn(move || {
          let _ = digest_tx.send(hash_running_binary(&stored));
      })
      .ok()?;
  digest_rx.await.ok().flatten()
  ```

  In C you'd call this a detached pthread; in Go it's what every goroutine already is. Rust's `spawn` returns a `JoinHandle`, and dropping that handle detaches the thread rather than killing or joining it. When `main` returns, the process exits and takes the thread with it, which is exactly what you want for a cache nobody will ever read. The `move` closure takes ownership of `stored` and the sender, so the thread holds nothing borrowed from the caller and can outlive it. The `?` after `.ok()` is the escape hatch: if the OS won't give us a thread, there's no digest, the same as an unreadable file, and the next caller tries again.

  The test needed a hash that's slow on demand, not on a slow machine. A FIFO does it. The test puts a named pipe where the stored binary should be, so the hash blocks in `read` until the test closes the write end. One test drops a runtime while the hash is blocked and fails if the drop takes more than 5 s; another starts the real `bun` with a FIFO nobody writes to and a refused data directory, and fails if it hasn't exited within 30 s. Before the fix both hung.

  Hashing at boot moved the work earlier, but it didn't take the join off the hash ([#884](https://github.com/reliaburger/reliaburger/issues/884)). `/v1/version` still awaits the cell, and the boot task is one thread competing for the CPU with everything else. With 48 busy loops and six copies of the first-run test on a 10-core Mac, the hash of a 593 MB debug bun hadn't finished in any failing run, even 10 s after the join asked for it. On the same Mac at a load average near 60 it took 2.2 s. The join reached `/v1/version` a few seconds after boot, waited its 10 s and failed, 28 times in 30. Every other request in those runs, the token mints and the status checks, answered in under half a second.

  The joiner never wanted the digest. It asks the member for its formats so that it refuses a mismatched cluster before the one-time token leaves the machine. The member's `/v1/cluster/ca` already reports those formats, the joiner already fetches it to learn the CA, and its handler reads the CA from the council's state without touching the hash. So `request_join` now asks the pinned member's `/v1/cluster/ca` instead. It still asks over the CA-pinned connection, so a man-in-the-middle can't lie about the formats, and the 10 s deadline is unchanged. `/v1/version` keeps waiting for the digest, for the reasons above: the upgrade gates need the real bytes, not "pending". The test that pins it serves a `/v1/version` that never answers and fails if the join takes more than 5 s.
- **One pure gate, `upgrade::plan::check_target`,** compares the target with what every node runs. Same version and different (or unknown) bytes: `SameVersionDifferentBinary`, which tells the operator to give the candidate a new version. Same version and identical bytes everywhere: `TargetCheck::AlreadyRunning`, and relish prints "nothing to do" and exits cleanly. The leader runs the gate in `/v1/upgrade/start` after probing every planned node, before anything goes into Raft. Each node runs it again in `prepare`. And the orchestrator re-checks the digest when a node reports the target version, so a node that changed underneath the walk fails the run instead of passing it.

The API handler maps "already running" to a 200 rather than an error, with a match arm that binds and filters at once:

```rust
Ok(Err(crate::bun::BunError::Upgrade(
    error @ crate::upgrade::UpgradeError::AlreadyRunning { .. },
))) => ...
```

`name @ pattern` is a Rust binding: it matches only if the value fits the pattern on the right, and then gives you the whole matched value under `name`. Go and C have nothing like it; you'd match the variant and then re-borrow the value. Here it lets us render `error` into the response body without destructuring its fields.

### Downgrades need asking for

Nothing used to refuse moving to an *older* version with `upgrade start`. That matters because semver sorts pre-releases before their release: `0.1.0-soak.1 < 0.1.0`. The soak's private build is a downgrade by that ordering, and so is any accidentally older binary. We decided a downgrade through `start` should be deliberate, so it now needs `--allow-downgrade`. The flag rides in the start request, into the replicated `ClusterUpgradeState`, and into every node's directive, because each node checks for itself. Both new fields are `#[serde(default)]`, so state recorded by an older leader still reads back.

`relish upgrade rollback VERSION` is unchanged and needs no flag. It returns to a binary that is already on every node's disk and was verified when it arrived, which is a different operation from installing a new one. So the soak runs `relish upgrade start --binary bun-v0.1.0-soak.1 --allow-downgrade` to move onto the soak build, and `relish upgrade rollback v0.1.0` to come back.

The real-binary suites grew two more tests. `same_version_upgrade_never_swaps_silently` posts both kinds of same-version directive to a live node and checks the running file's bytes afterwards. `start_refuses_same_version_other_bytes_and_unrequested_downgrades` does the same through relish against the four-node cluster and asserts that no upgrade was ever recorded.

### Scoped admins stay in their lane

While we were in these handlers, a separate review of token scopes found that every mutating `/v1/upgrade/*` route checked for the Admin *role* and stopped there. An Admin token scoped to one namespace (`relish token create --namespaces team-a`) could therefore start a cluster-wide upgrade, which replaces the binary under every tenant. The upgrade handlers, and `/v1/cluster/elect` for the same reason, now go through one helper:

```rust
fn authorize_cluster_admin(
    auth: Option<&crate::sesame::auth::AuthContext>,
) -> Result<(), Response> {
    crate::sesame::auth::authorize(auth, crate::sesame::types::ApiRole::Admin)?;
    crate::sesame::auth::require_unscoped(auth)
}
```

The `?` after the first call returns its error response early, so the function reads as the two rules it enforces, in order. The service token still passes, which matters: it's what the orchestrator presents when it directs each node. A unit test posts to all six routes with a scoped Admin and expects 403, another checks an unscoped Admin gets through, and a source-scanning test in `bun::authz` fails if any of those handlers stops calling the helper.

## A pause with no way out

The V02 soak found the next hole on its first night. The harness ran `relish upgrade start --binary …` against a cluster whose nodes had no `upgrades.external_signing_key`. The leader accepted the plan and recorded it in Raft. Then the first node refused its directive with a 409, "network upgrades require upgrades.external_signing_key in node.toml", and the run paused, exactly as §14.9 says it should.

It stayed paused for twelve hours. `resume` would only repeat the refusal. Every later `relish upgrade start` got "an upgrade is already in progress", and so did `relish upgrade rollback v0.1.0`, because both handlers refused to touch the active slot while anything sat in it. The pause that was meant to hand control back to the operator had taken it away. Nothing but hand-editing Raft state could clear it.

Two changes fix it, one on each side of the pause.

### Don't record a run the nodes will refuse

Every cluster directive fetches the binary from Pickle, so every node treats it as a network upgrade and demands the operator's external signature and a key to check it with. The leader can know that before it writes anything. `/v1/version` now reports `accepts_network_upgrades` (true when the node has an external key), the start handler reads it in the same probe that already fetches each node's version and digest, and a pure gate in `upgrade::plan` decides:

```rust
pub fn check_network_prerequisites(
    external_signature: Option<&str>,
    nodes: &[NetworkReadiness],
) -> Result<(), UpgradeError> {
    if external_signature.is_none_or(str::is_empty) {
        return Err(UpgradeError::ExternalSignatureRequired);
    }
    let unready: Vec<&str> = nodes
        .iter()
        .filter(|node| node.accepts_network_upgrades == Some(false))
        .map(|node| node.node.as_str())
        .collect();
    ...
}
```

`Option::is_none_or` is true for `None`, and otherwise asks the closure about the value inside, so one call covers "no signature" and "an empty one". `str::is_empty` is passed as a function rather than written as a closure: any function with the right signature works where a closure is expected. `accepts_network_upgrades` is a plain `bool`. Our first draft made it an `Option<bool>` so a node too old to report it wouldn't block a start, but there are no older nodes: every 0.1.0 binary reports the field, and we don't carry compatibility shims for development builds. So the probe reads a missing field as `false` (`value["accepts_network_upgrades"].as_bool().unwrap_or(false)`), and a node with no upgrade manager at all says `false` outright. A node that can't tell us it will accept is a node we don't record a run for.

The probe used to return one `Vec`. It now builds a pair per node and splits them with `Iterator::unzip`, which turns an iterator of `(A, B)` into an `(Vec<A>, Vec<B>)` in one pass. So a start that would have paused on its first node now fails straight away with "node n1 cannot accept a cluster upgrade: set upgrades.external_signing_key in node.toml on every node first", and nothing reaches Raft.

### A way out of a pause

A pre-check can't catch everything. A node can still refuse for its own reasons, or crash-loop and revert. So the pause needs exits, and there are now three:

- `relish upgrade resume` retries, as before.
- `relish upgrade abort` (new, `POST /v1/upgrade/abort`) ends the run and leaves every node where it is.
- `relish upgrade rollback <version>` now *replaces* a paused run instead of being refused by it.

Abort is only safe when no node moved. `orchestrator::abort` is another pure function over the replicated state. It refuses a run that isn't `Paused`, and it refuses one where any node is `Healthy` (on the target), `Directed` or `Verifying` (told to swap, and maybe still swapping). Dropping the plan then would leave those nodes on a different version with nothing tracking them. The refusal names them and points at `rollback`. Failed, rolled-back and never-directed nodes are all on their old binary, so for everything else, abort really is "as if we never started".

A rollback doesn't need that condition, because it walks every node to its own target, moved or not. Its handler now asks `orchestrator::supersede` whether the active run may be replaced (only a paused one may) and archives it before recording the rollback. The archive happens *after* the rollback plan has been validated, so a malformed request leaves the paused run where it was.

Both paths end the old run the same way. We added a phase:

```rust
pub enum ClusterUpgradePhase {
    // ...
    Paused { reason: String },
    Aborted { reason: String },
}
```

It goes last by convention. The Raft log is JSON, which tags a variant by its name, so inserting one in the middle wouldn't misread anything, but appending keeps the enum in the order the features arrived. The handler writes the run with its `Aborted` phase, then clears it into history, so `relish upgrade status` shows what happened to it instead of a bare "paused". Those are two Raft writes. If the leader dies between them, the orchestrator loop finds an `Aborted` run in the active slot and archives it on its next tick, the same recovery it already had for `Completed`.

Two small things changed on the way. The 409 for a start or rollback against a paused run now names the run and all three exits rather than "an upgrade is already in progress". And `abort` goes through `authorize_cluster_admin` like every other upgrade route, which the source-scanning test in `bun::authz` now checks too.

The tests follow the layers. `plan::tests` covers the gate (no signature, empty signature, nodes that refuse), and `orchestrator::tests` checks that a `/v1/version` without the field probes as "can't accept". The same module covers abort on a clean pause, refusal for each of the three "moved" phases, refusal when not paused, supersede over a node that did move, and a `step` that leaves an aborted run alone. The cluster suite gets two real-binary tests. `start_refuses_when_a_node_cannot_verify_network_upgrades` boots two nodes, one without an external key, and checks that `relish upgrade start` fails naming that node with nothing recorded. `paused_upgrade_can_be_aborted_or_replaced_by_a_rollback` poisons a worker's binary so the run pauses, aborts it through relish, starts again (accepted, now that the slot is free), lets it pause a second time, and replaces that one with `relish upgrade rollback v0.1.0`, which completes.

Running the whole upgrade suite twice in a row turned up a leak of our own. A single-node test deploys a workload on a fixed port, and workloads run under detached process owners precisely so they survive Bun's `exec`. They survived the test too. The next run found port 46071 already serving and its own instance never appeared. The harness now kills every process whose command line names its temporary directory, both in `shutdown` and in a `Drop` implementation. `Drop` is Rust's destructor: the compiler calls `drop(&mut self)` when a value goes out of scope, including while a panic unwinds the stack, so a failed assertion can't skip the cleanup the way it skips a `shutdown().await` at the end of the test.

## One blip is not a refusal

The V02 soak's next finding came from a chaos step, not a misconfiguration. Mid-walk, the harness SIGKILLed the leader's Bun. Node 3 had already upgraded. systemd brought the leader back three seconds later, and within the same second its orchestrator (the state lives in Raft, so the restart is just a resume) sent node 2 its directive. Node 2 asked the leader's Pickle registry for the binary. The registry wasn't listening yet: in the journal, "Pickle registry listening" comes eight lines *after* the pause. The fetch failed with "error sending request", node 2 answered 409 like any other refusal, and the orchestrator did what §14.9 told it to on a refusal. It paused. Ten minutes later the harness gave up and rolled back.

Nothing was wrong with the binary, the signatures or node 2. The registry was simply three seconds late. So the question is: which failures mean "no", and which mean "not right now"?

### Two kinds of failure, in the types

"No" is anything that will give the same answer next time: a hash or signature that doesn't verify, a missing external key, a version the policy refuses, a registry that answers 404 because it doesn't hold the blob. "Not right now" is anything about reachability: a connection refused or reset, a body cut off halfway, a 5xx, a 408 or a 429. One helper, `upgrade::is_transient_status`, draws that line for HTTP statuses, and both sides of the directive use it.

On the node, `fetch_binary` used to return `FetchFailed` for everything. It now has a sibling variant, `FetchUnavailable`, and `UpgradeError::is_transient()` is a one-line `matches!` over it. The node rides out an unavailable source itself for a short budget (10 s, backing off from 500 ms), because the fetch runs while the agent holds its command loop and the orchestrator is waiting on the HTTP answer. If the source is still down after that, the API answers **503** instead of 409.

Holding the command loop also means a registry that *accepts* the connection and then says nothing is worse than one that refuses it. reqwest has no timeout by default, so the first version of the retry would have waited on that registry forever, with the whole agent stuck behind it. Each attempt now runs under `tokio::time::timeout`: 5 s to connect and get the response headers, 60 s for the whole attempt, body included (plenty for a ~100 MB binary on a LAN), and 75 s for the whole fetch, retries and backoff included. `timeout` wraps any future and returns `Err(Elapsed)` if the deadline passes first, dropping the inner future. In Rust, dropping a future cancels it, so the half-read connection is closed as well. A timeout counts as `FetchUnavailable`, because a registry that hangs is still a "not right now". A guard on a match arm does it:

```rust
Ok(Err(crate::bun::BunError::Upgrade(error))) if error.is_transient() => (
    StatusCode::SERVICE_UNAVAILABLE,
    Json(serde_json::json!({ "error": error.to_string() })),
)
    .into_response(),
Ok(Err(e)) => (StatusCode::CONFLICT, /* … */).into_response(),
```

The `if` after the pattern is a *match guard*: the arm only matches when the pattern fits *and* the condition holds, otherwise matching falls through to the next arm. Order matters, so the more specific arm goes first.

On the leader, `NodeControl::direct_upgrade` used to return `Result<(), String>`. A `String` can't tell you whether to retry without someone parsing it, which is exactly the stringly-typed API the project guide warns about. It now returns a two-variant error:

```rust
pub enum DirectiveError {
    Transient(String),
    Refused(String),
}
```

A Go programmer would reach for a sentinel error and `errors.Is`. The Rust version is stronger in one specific way: the orchestrator `match`es on the result, and the compiler refuses to build it until both variants have an arm. Nobody can add a third kind of failure later and forget to decide what the walk does with it. A failure to reach the node at all is `Transient` too, since a node that is itself restarting looks just like that.

### Retrying without losing your place

A transient failure leaves the node `Pending` and fills in a new `directive_retry` field on its record: attempts so far, when the first one failed, when the last one did, and what it said. Because that record lives in Raft, a leader that changes mid-retry carries on with the same count and the same window rather than starting over. The orchestrator re-sends when the backoff has passed (3 s, doubling, capped at 30 s) and gives up after `DIRECTIVE_RETRY_WINDOW`, two minutes from the first failure. Only then does the node go `Failed`, with a reason that says how long it tried, and the run pauses as before. A refusal skips all of that and pauses on the spot.

The subtle part is the concurrency budget. A council member waiting out its backoff still *holds its slot*. If it didn't, the next tick would see a free slot and direct the next council member, and the walk would quietly reorder itself around a node that is owed its turn. So pass 2 takes the slot before it even looks at the backoff:

```rust
slots -= 1;
if record
    .directive_retry
    .as_ref()
    .is_some_and(|retry| !retry_due(retry, context.now))
{
    continue;
}
```

`as_ref()` turns an `&Option<DirectiveRetry>` into an `Option<&DirectiveRetry>`, so we can look inside without moving the value out of the record, and `is_some_and` is `false` for `None` and the closure's answer for `Some`. Writing this turned up an older bug in the same loop. A refused directive marked the node `Failed` but didn't use up its slot, so with `parallel = 2` the loop went on to direct the *next* worker in the same tick, past the failure that was about to pause the run. A refusal now ends pass 2, the same rule pass 1 already applied.

`set_phase` clears `directive_retry` on every transition out of `Pending`, and `resume` clears it too, so a resumed run gets a fresh two minutes. The new field changes what the Raft log stores, and the 503 changes what a directive can answer, so `compatibility::CURRENT` moved to protocol 27 and state 43.

### What we decided not to do

We thought about letting a node fetch the blob from *any* Pickle node rather than the one address in the directive. It would have dodged this particular outage. It isn't simple, though. `relish upgrade start` pushes the binary to one registry, and nothing guarantees the other nodes hold that raw blob by the time the walk reaches them. A node would also need a list of peer registries it doesn't have today. The retry fixes the failure we actually saw, a registry that is late, and a registry that is *gone* is still a pause the operator should see.

We also didn't make the orchestrator wait for its own registry after a restart. The registry in the directive needn't be the leader's, and a retry covers that case and every other kind of blip with one mechanism.

### Tests

`orchestrator::tests` scripts the mock node's answers. `transient_directive_failure_keeps_the_node_pending_and_retries` walks the clock through two transient failures, checks that no attempt happens inside a backoff and that the third one succeeds. `transient_failures_past_the_retry_window_pause_the_run` ticks every three seconds for two minutes (between four and ten attempts, never paused) and then checks the pause names the last error. `refused_directive_pauses_at_once_and_starts_no_sibling` pins the refusal path, including the sibling bug. `a_node_retrying_holds_its_place_in_the_rolling_order` checks the slot. Three more point the real `HttpNodeControl` at a canned 503, a canned 409 and a closed port.

In `manager::tests`, `flaky_registry` is a tiny TCP server that follows a script (hang up, answer a status, or serve the blob) and counts requests. `prepare_rides_out_a_registry_that_is_briefly_unavailable` gets a hang-up, then a 503, then the blob, and stages it on the third request. A 404 fails after exactly one request and isn't transient. A registry that never comes back is reported transient with nothing staged. So is one that accepts and never answers, or stalls halfway through the body, and `a_hanging_registry_is_a_transient_failure_within_the_ceiling` checks that it gives up within the ceiling instead of hanging. Finally, and bytes that don't verify aren't transient even though they came over the network. An API test checks the 503/409 split end to end.

The cluster suite gets `a_registry_outage_at_directive_time_does_not_pause_the_upgrade`. It puts a TCP proxy in front of the leader's registry that hangs up on everything, points the upgrade at the proxy, and keeps the proxy down until the run's state shows a directive that failed on it. Only then does it reopen the proxy. So the node has used up its own 10 s budget and answered 503, and the orchestrator has to re-send. The test requires the run to reach `Completed` with every node on v0.2.0, and requires that the outage actually turned fetches away. Otherwise the test would prove nothing.

The first version timed the outage instead: 25 seconds from when the proxy started. That flaked twice over (#908). On a loaded host, pushing the binary and starting the run took up to 45 seconds, so the outage was over before the first directive and the test failed with "proved nothing". And with the outage hit, three swaps of 45 to 55 seconds each brought the walk within seconds of the harness's 180 s watch, so CI once timed out with the leader, which goes last, still on v0.1.0. Ending the outage on an event, not a clock, fixes the first. For the second, `watch_upgrade` now fails after 180 s *without progress*: any change to the run's phase, a node's phase or a node's retry count restarts the clock. A walk that stops moving still fails, but a slow one no longer does.

## A binary nobody tracks

The registry blob from the last two sections has another enemy besides a late registry: the registry's own garbage collector (#2419). `relish upgrade start` pushes the binary once, as a bare blob in the `reliaburger-bun` repository, with no manifest and no tag. Chapter 5's GC treats any blob no manifest tracks as an orphan, and deletes it once the file is an hour old. A blob is a perfectly good orphan for that hour: it covers a push whose manifest hasn't arrived yet. An upgrade lasts longer. Workers go one at a time, a node may spend five minutes on its step, and a paused run waits for the operator with no limit at all. Pause at 10:20, resume at 11:40, and somewhere in between node A's hourly sweep nominated the binary, the arbiter approved it ("not tracked, nothing to lose"), and every node still to go got a 404.

The fix reads state the cluster already has. While `active_upgrade` is set, paused included, its binaries are in use, so the Raft arbiter strips their digests out of every GC report before it approves anything:

```rust
let kept = self
    .state
    .active_upgrade
    .as_ref()
    .map(crate::upgrade::types::ClusterUpgradeState::binary_digests)
    .unwrap_or_default();
```

`Option::map` takes a function, and a method path like `ClusterUpgradeState::binary_digests` is one: it takes `&ClusterUpgradeState`, which is exactly what `as_ref()` leaves inside the `Option`, so no closure is needed. `unwrap_or_default()` turns "no upgrade" into an empty set. The arbiter decides for every node, so that alone is enough. Each node's GC loop also reads the same set from its replica into `GcConfig::pinned_digests` and doesn't nominate those blobs, which saves a round trip on a council member. Nothing has to release the pin: when the upgrade completes or is aborted, `active_upgrade` is cleared, the binary is an ordinary orphan again, and the next sweep after the grace period collects it.

`gc_arbitration_refuses_the_binary_of_an_active_upgrade` puts a paused upgrade in the state machine, sends a GC report naming its binary and another orphan, and checks that only the other orphan is approved. It then clears the upgrade and checks that the binary is approved too, so the pin can't leak storage. `gc_keeps_the_binary_of_an_upgrade_that_is_still_running` does the same for nomination.

## Asking the wrong node

The next soak killed the leader, waited for a new one, and ran the same
`relish upgrade start` it always runs, on node 1. Node 1 was a follower now:

```text
error: API error (status 409): {"error":"could not record the upgrade
(are we the leader?): not leader, leader is node Some(5870141345109727948)"}
```

Two things are wrong with that. The first is that it failed at all. `relish
apply`, `stop` and `delete` have forwarded to the leader from a follower for a
long time (openraft doesn't forward client writes, so every node's API has to),
and so does node decommissioning. The upgrade handlers were written for the
leader and never got the same treatment, so the operator had to go and find
the leader first. After a leader kill, that's exactly when you don't know
which node it is.

Now `start`, `resume`, `abort` and the cluster `rollback` all begin with the
same question, before they parse anything:

```rust
if let Some(forwarded) = forward_upgrade_to_leader(
    &state,
    council,
    directory.as_deref(),
    "/v1/upgrade/start",
    &headers,
    &body,
)
.await
{
    return forwarded;
}
```

`forward_upgrade_to_leader` returns `None` when this node leads, and the
handler carries on as before. Otherwise it returns the leader's reply, status
and body, which the handler passes straight back. The call keeps the caller's
own `Authorization` header, like a forwarded `apply`, so the leader checks
*your* permissions. The follower checks them first as well, so a read-only
token is refused without a network hop. A forwarded request carries an
`x-reliaburger-upgrade-forwarded` header, and a node that receives one without
being the leader answers 503 instead of passing it on: two nodes with
different ideas about who leads can't bounce a request between them. Only the
control call moves. The binary was already pushed to the registry named by
`--registry` (or the connected node's), and every node fetches it from there,
whoever records the run.

Where is the leader? A Raft follower knows from its own metrics. A worker
outside Raft doesn't, but the gossip directory carries a leader hint to every
node, and the registry's forwarder already used it. That lookup now lives in
one place, `cluster::directory::leader_api_address`, and the API gets the
directory as an axum `Extension`, the same trick `KnownMembers` uses. The
handler asks for it as `directory: Option<axum::Extension<LeaderDirectory>>`,
so a router built without it (most tests) still works and resolves through
Raft alone. `Extension` implements `Deref`, so `as_deref()` turns the
`Option<Extension<LeaderDirectory>>` into the `Option<&LeaderDirectory>` the
function wants. Inside, a closure takes the tuple struct apart right in its
parameter list:

```rust
let advertised = directory.and_then(|LeaderDirectory(directory)| {
    let metrics = council.metrics();
    let metrics = metrics.borrow();
    crate::cluster::directory::leader_api_address(&metrics, &directory.borrow())
});
```

`|LeaderDirectory(directory)|` is a pattern, not just a name, so `directory`
is the `watch::Receiver` inside. Both `borrow()` guards live only inside the
closure, which matters: a `watch::Ref` holds a read lock and isn't `Send`, so
keeping one across the `.await` that follows wouldn't compile in a spawned
task.

The second problem is the message. `Some(5870141345109727948)` is the leader's
Raft id, a hash of its name, printed with `{:?}`. Nobody can act on it. The
error now carries the leader's *name*, which openraft hands back alongside the
id, and says so in words:

```rust
#[error("not the leader{}", match leader {
    Some(name) => format!(" (the leader is {name})"),
    None => ", and no leader is known".to_string(),
})]
ForwardToLeader { leader: Option<String> },
```

thiserror's `#[error(...)]` takes format arguments after the string like
`format!` does, and an argument can be any expression, a whole `match`
included. Inside the attribute, the variant's fields are in scope by name.

### Tests

`bun::api` builds a three-node in-memory council and replaces the leader's
API with a fake that records every request. Through a real follower router,
`a_follower_forwards_upgrade_control_calls_to_the_leader_with_the_callers_token`
sends all four calls and checks that each one arrived at the leader with the
same path, body and bearer token, marked as forwarded, and that the leader's
reply came back. Before the change, the follower answered `start` itself with a
400. `a_follower_checks_upgrade_authority_and_never_forwards_twice` sends a
read-only token (403, nothing forwarded) and an already-forwarded request (503,
nothing forwarded). `a_worker_outside_raft_forwards_upgrade_calls_to_the_leader_gossip_names`
gives an uninitialised council node a directory hint and checks the call
reaches the leader it names; without the directory it gets a 503. In
`council::node`, `write_on_follower_returns_forward_error` now checks the
message names `node-N`.

The cluster suite first got its own walk for this,
`upgrade_start_sent_to_a_node_that_is_not_the_leader_reaches_the_leader`,
which sent the start to a node other than the leader and waited for the run
to finish. Before the change the node refused it with its own, leaderless
view of the plan. That was a whole extra cluster walk to prove one hop, and
the milestone walk already did everything else it did. So since #1055 the
milestone test, `rolling_upgrade_walks_workers_council_then_leader`, sends
its start through a council follower. It checks that the node it picked
says it's a `follower` and isn't the leader, both before and after the call,
and the separate walk is gone. The follower forwards to the leader Raft
names. The worker outside Raft, which finds the leader through the
directory, is the API test's job.

One gap is left, and the manual says so. relish builds the `start` and
`rollback` plans from the connected node's `/v1/cluster/nodes`, and a worker
outside Raft doesn't know which node leads, so its plan names none and the
leader refuses it. Forwarding gets the call to the right place; it can't fix
a plan built from a node that doesn't know the answer.

## Same pid, new process

Self-upgrade ends in `execv`, and `exec` keeps the pid. That's the point:
systemd never sees Bun exit, so it doesn't restart it or count a restart. It
also fooled our own soak harness, which is how we found out how much the
harness leaned on the pid.

The soak's leak check samples Bun's resident memory (RSS) every few minutes.
When the pid changes it starts a one-hour warm-up, takes the first sample
after that as the process's "warm" size, and fails if RSS ever goes more than
25% above it. On the candidate-9 run, node 2's Bun kept pid 670 for almost two
hours. Halfway through, an upgrade walk exec'd it into the soak build and
straight back, and RSS fell from 594 MB to 242 MB: a brand-new image with an
empty heap, under the old pid. The pid was already more than an hour old, so
the checker took its warm sample ten minutes after the exec, at 480 MB, while
the new image was still filling its working set. Forty minutes later the
leader was killed, node 2 absorbed the burst of reconnections and catch-up,
and it settled at 657 MB. That's 31% over "warm", so the check failed.

It wasn't a leak. Line the samples up per image and they all look alike: a
climb to 450-550 MB (750-870 MB on the leader) in the first five to fifteen
minutes, then a step up after a peer's restart that doesn't come back down,
because glibc keeps freed memory in its arenas for the next burst. File
descriptors rose in every burst and fell straight back to about 55.

So the harness needs to know when the image changes, not just the pid. How
do you tell from outside? The start time in `/proc/<pid>/stat` doesn't move
on `exec`, and after a rollback the binary is the same file as before, so
neither its path nor its inode helps. What does change is the auxiliary
vector. At every `exec` the kernel writes a fresh one for the new image
(entry point, program headers, the address of 16 random bytes for the stack
protector), and with ASLR those addresses differ each time. The guest report
now prints a checksum of it:

```sh
echo "bun_image $(cksum < /proc/"$pid"/auxv | cut -d' ' -f1)"
```

and the checker treats a new pid *or* a new image as a new process, with its
own warm-up. We checked on a Linux container that a shell which `exec`s
itself keeps its pid and start time and gets a different checksum.

### Replaying old soaks

Fixing one false alarm is easy. Did we also blind the check to real leaks?
We still had the evidence of seventeen soak runs on disk, three of them with
a leak we'd since fixed: the Mayo collector keeping `/proc` stat files open
(#220), an earlier candidate that climbed the same way, and a guest agent that never
closed forwarded sockets (#257). Replaying the checker over them, with image
boundaries taken from each run's upgrade events, answered it, and not in the
way we hoped. With the pid-only key the RSS check reproduced every recorded
finding. With the image key it kept one of them, on #220's node 3. The #257
leader finding went too: it had compared a post-exec image against a warm
sample from before the exec, so it caught a real leak by accident.

The runs said what did work. In every leaking run the file descriptors gave
it away within the hour: 206, 254, 399, 531 on e8c9653's leader, 770 to 1,902
on #220's. The fd check should have fired, but it wanted the hourly minimum
to rise six hours in a row, and with a Bun kill or an upgrade walk every hour
or two, no image in any run lived six hours. It never ran.

`fd_findings` now works per image, like the RSS check. After a ten-minute
warm-up it takes each ten-minute window's floor, its lowest sample, which
ignores the bursts every settle causes. It fails when the last four floors
each rise by at least ten descriptors and end at least 25% above where they
started. A peer's restart lifts the floor once; a leak lifts it every time.
Replayed, it flags all three leaking runs, on seven images between them, and
nothing on the fourteen clean ones, including candidate 9.

### Tests

`an_upgrade_exec_restarts_the_rss_warm_up` replays node 2's numbers: same
pid, a new `bun_image`, the sample that became the old warm one, and the
626 MB that failed. Without the image in the key it fails exactly as the soak
did. `inventories_without_an_image_line_still_track_the_pid` keeps evidence
from older harnesses working. `file_descriptors_rising_every_ten_minutes_for_half_an_hour_fail`
uses e8c9653's floors, and `bounded_file_descriptors_pass` covers the settle
spikes, a slow creep (59 to 72, which the replay would otherwise have
flagged), a single step and a dip.

What didn't we do? We tried trend rules for RSS too. Ten-minute windows
flagged healthy post-restart climbs in the candidate-9 run, and fifteen-minute
ones missed #220. RSS in this soak mixes three things (a working set that
grows with history, allocator high-water marks, leaks) and a two-hour image
can't tell them apart. Descriptors don't have the first two problems, so
they carry the leak signal and RSS keeps its coarse 25% ceiling.


## Which build is this?

Issue #241 was a three-node Ubuntu cluster whose Bun crash-looped after a
restart, with an error a fix from the week before had removed. The likely
answer was that two nodes still ran an older build. Proving it was harder
than it should have been, because every build said the same thing:

```text
$ bun --version
bun 0.1.0
```

That was true and useless. Every release candidate, and every local build,
was 0.1.0, and nothing on the node said which one it had. The way to check
was to hash the binary and compare it with each candidate's published
checksums. `/v1/version` reports that same `binary_sha256`, which identifies
the bytes exactly, but a SHA-256 doesn't tell a human which code it holds. A
commit does.

The release workflow already knew it. `build.yml` sets
`RELIABURGER_GIT_SHA` to the commit it builds, and the capabilities report
(the build fingerprint in `/v1/capabilities`) already read it with `option_env!`.
That macro is `env!`'s forgiving sibling: it reads an environment variable
*at compile time* and gives you `Option<&'static str>`, `None` if it wasn't
set, instead of failing the build. Nothing printed it, though, and a build
from a checkout didn't have it at all.

So there are two changes. `build.rs` fills the gap for local builds: when the
variable isn't set, it runs `git rev-parse HEAD` and hands the result to
rustc with `cargo:rustc-env=RELIABURGER_GIT_SHA=...`, which makes it visible
to `option_env!` exactly as if the workflow had set it. A tree with no git, or
one git refuses to read, just goes without; that's `None`, not an error. The
script also has to tell Cargo when to run again, or the first commit it saw
would be baked in forever. It watches `HEAD`, the branch file `HEAD` points
to and `packed-refs`, each through `git rev-parse --git-path` so a worktree
(which keeps its own `HEAD` but shares refs with the main checkout) gets the
right files. A path that doesn't exist isn't watched, because Cargo treats a
missing watched path as changed and would rerun the script on every build.

The other change is one place that formats a version for people:

```rust
pub fn describe(version: &dyn fmt::Display, commit: Option<&str>) -> String {
    match commit {
        Some(commit) => {
            let short = commit.get(..SHORT_COMMIT_LEN).unwrap_or(commit);
            format!("{version} ({short})")
        }
        None => version.to_string(),
    }
}
```

`&dyn fmt::Display` is a *trait object*: a reference to any value that
implements `Display`, with the method looked up at run time through a small
table (like an interface value in Go). It lets the same function take the
Cargo version string and a `BinaryVersion`, which displays with a leading
`v`. `commit.get(..7)` is the non-panicking way to slice a string: indexing
with `&commit[..7]` panics if the string is shorter, while `get` returns an
`Option`.

clap's `--version` wants a `&'static str`, a string that lives for the whole
program. A `format!` result doesn't, so the version line lives in a
`LazyLock`:

```rust
pub static VERSION_LINE: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| describe(&env!("CARGO_PKG_VERSION"), build_commit()));
```

`LazyLock` runs its closure the first time anyone reads it and keeps the
answer. Because the lock itself is a `static`, borrowing the `String` inside
it borrows for `'static`, so `VERSION_LINE.as_str()` is exactly what
`#[command(version = ...)]` needs. Now both binaries say:

```text
$ bun --version
bun 0.1.0 (3fcb1fd)
```

Bun's startup line goes through `describe` too, as does the line it writes
into its own log store, and `/v1/version` gains a `commit` field with the
full SHA (or `null`). The field is additive: the orchestrator and the soak
harness read `version` and `binary_sha256` as before and ignore it.

The tests don't insist that a commit exists, because a CI container that
mounts the tree as another user can make git refuse it, and that build must
still pass. `describe_adds_the_short_commit_when_known` pins the formatting,
`version_line_carries_the_build_commit` checks the line and, when there is a
commit, that it looks like one. `relish_cli`'s `--version` test runs the real
binary and expects `relish 0.1.0 (<commit>)` whenever the build knew the
commit, and `version_endpoint_reports_the_build_commit` does the same for
the API.

## Adopted, and already done

A self-upgrade is supposed to be invisible to workloads: the new binary
adopts every running instance and carries on. The V02 soak found a gap
between "adopted" and "done". Its timeline is in chapter 7 ("One volume, one
writer"): node 2 lost power mid-walk, the old binary came back and started
the writer, and four seconds later the upgrade exec'd the new one. The
placement reconciler records an assignment `Pending` before it deploys and
`Applied` only once the deploy has finished, so the exec landed between the
two. The new binary adopted the running writer, found its placement still
pending, and deployed it again. The app already had an instance, so that was
a rolling redeploy of a workload that was running exactly as placed.

Chapter 7's fix stops that redeploy from overlapping two writers. This one
stops it happening. Adoption reads each instance's record, and the record
carries the spec the instance was launched from, so the new agent remembers,
per app, which instances it adopted and from what:

```rust
pub(super) struct AdoptedApp {
    /// The spec every adopted instance was launched from, or `None` when
    /// their records disagree or don't say.
    spec: Option<AppSpec>,
    instances: HashSet<InstanceId>,
}
```

Before the reconciler deploys anything, it asks the agent a yes-or-no
question over the command channel: do your adopted instances already run
this? The agent says yes only when the app's live instances are exactly the
adopted ones, all `Running`, as many as the placement asks for, and launched
from the placement's spec. Two small wrinkles. A signature check pins
`web:v1` to `web@sha256:...` before launch, so a pinned launch matches its
tag. And an instance's record can be rewritten later (a restart persists it
again with whatever spec the agent holds by then), so the record's image has
to agree with the instance's own recorded image before the spec counts as
evidence. If the answer is yes, the reconciler writes `Applied` with the
placement's fingerprint and moves on. If the agent doesn't answer in time,
it deploys as before; a spurious redeploy is the old behaviour, not a new
failure.

The evidence is forgotten the moment this agent deploys the app itself.
From then on the reconciler's own bookkeeping is the truth again, and
adoption is ancient history.

`AdoptedApp::spec` is an `Option` for a reason worth spelling out. When two
adopted replicas' records disagree (one says port 8080, one says 9999),
there's no single spec to compare against, so the field becomes `None` and
the answer is always no. The type makes "we don't know" a distinct value
instead of letting the first record win.

### Tests

`adopted_instances_that_run_their_placement_are_recognised` deploys two
replicas with records on, starts a second agent over the same records, and
checks the answer: yes for the same spec; no for a new image, a third
replica, an unknown app or an instance that has turned unhealthy; and no
again once the new agent has deployed the app itself. The first agent, which
deployed the instances rather than adopting them, always says no.
`adopted_instances_with_disagreeing_records_are_not_converged` covers the
`None` case. On the reconciler's side,
`pending_placement_run_by_adopted_instances_is_recorded_without_a_redeploy`
starts from a checkpoint with the writer `Pending`, answers the question
with yes, and checks that no deploy was sent and the checkpoint says
`Applied`. Before the change it deployed.

## Refused before it's recorded

"A pause with no way out" moved one refusal from the first node to the leader. The 0.1.1 release found two more that still arrived late.

The first was the format boundary. 0.1.1 moved the state format from 44 to 46, so a 0.1.0 cluster can't run it, and every node knows that: it asks each candidate for `bun --compatibility` before staging it. But in a cluster that question came *after* the leader had recorded the run. `relish upgrade start v0.1.1` answered "started", the first node refused, and the run paused until someone typed `relish upgrade abort`. Safe, but it's a strange way to say no.

The second showed up in the 0.1.1 soak on 30 September. On a cluster running a release candidate, `relish upgrade rollback v0.1.0` answered "cluster rollback to v0.1.0 started". Then node 2 came back with `409 Conflict: version v0.1.0 is not installed in the binary store`, and that run paused too. The nodes had never run 0.1.0, so they had nothing to go back to.

Can you see the pattern? Both refusals are facts the leader could have found out before writing anything to Raft.

### Asking the candidate on the leader

The leader already has everything a node uses to check a candidate: its own upgrade manager, the release keys, the operator's external key and the registry the binary was pushed to. So the start handler builds the exact directive the orchestrator will send (`orchestrator::build_directive`, now public) and hands it to the leader's manager. `UpgradeManager::prepare` used to fetch, verify and query inline; that sequence is now a method of its own:

```rust
async fn fetch_verified(
    &self,
    directive: &UpgradeDirective,
) -> Result<(Vec<u8>, SignatureEnvelope), UpgradeError> {
    let bytes = self.fetch_binary(directive).await?;
    // ... build the envelope, verify both signatures ...
    super::compatibility::check_binary(bytes.clone(), /* binary dir */).await?;
    Ok((bytes, envelope))
}
```

`prepare` keeps both halves of the tuple and stages them. The new `check_candidate` throws them away:

```rust
pub async fn check_candidate(&self, directive: &UpgradeDirective) -> Result<(), UpgradeError> {
    self.fetch_verified(directive).await.map(|_| ())
}
```

`Result::map` changes the success value and leaves an error alone, so `.map(|_| ())` means "I only care whether this worked". Sharing the function keeps the order that matters: signatures first, and only then execute the bytes. The leader never runs a binary a node wouldn't run.

The refusal itself got a proper variant. `check_binary` used to flatten a format mismatch into `IncompatibleBinary(String)`. Now it returns the two pairs:

```rust
IncompatibleFormats {
    found: crate::compatibility::Compatibility,
    expected: crate::compatibility::Compatibility,
},
```

and its message leads with them, like every other compatibility refusal in §14.8: `incompatible binary: found protocol 51, state 68; this cluster (reliaburger v0.1.6 (…)) needs protocol 46, state 63` (a 0.1.6 cluster offered 0.2.0), followed by the remedy and the policy link. Keeping the pairs typed rather than baked into a string lets a test match on `found` and `expected` directly instead of grepping prose.

The check runs last among the start gates, after the cheap probes, because it's the expensive one: a fetch, a hash and a process spawn. It sits under a twenty-second `tokio::time::timeout`, since a follower that forwarded the call gives up after thirty.

Only a definite answer refuses: other formats, a bad signature, a blob the registry doesn't have. Those are 409s and nothing reaches Raft. Our first draft also refused when the registry was unavailable, and the cluster suite caught it straight away: `a_registry_outage_at_directive_time_does_not_pause_the_upgrade` points the nodes at a registry that drops every connection, and the start itself now waited out the node-side retry budget and timed out. An outage says nothing about the candidate, and "One blip is not a refusal" already taught the nodes to ride one out. So the leader asks once (a small `Fetch::Retrying` / `Fetch::Once` enum threaded through `fetch_binary`, rather than a bare `bool` nobody can read at the call site), logs that it couldn't check, and records the run. The nodes still check every candidate themselves.

### Asking the nodes what they hold

A rollback never downloads anything. Each node execs a binary already sitting in its binary directory, so the question is simply "which versions do you have?" `/v1/version` now answers it with `installed_versions`, read off the async runtime:

```rust
pub async fn installed_versions(&self) -> Option<Vec<BinaryVersion>> {
    let store = self.store.clone();
    tokio::task::spawn_blocking(move || store.installed_versions().ok())
        .await
        .ok()
        .flatten()
}
```

`spawn_blocking` runs the closure on a thread that's allowed to block, but that thread may outlive the call, so the closure has to own everything it touches (the `'static` bound). A reference to `self.store` would be a borrow of `self`, and the compiler won't let a borrow escape to another thread. Cloning the store (a directory path and a file stem) and `move`-ing the clone in is the usual answer. The two `Option`s at the end, one for "the task panicked" and one for "the directory couldn't be read", collapse into one with `flatten`.

The rollback handler probes every planned node with the same concurrent, time-boxed probe the start handler uses, and a pure gate decides:

```rust
let missing: Vec<&str> = nodes
    .iter()
    .filter(|node| node.running != *target)
    .filter(|node| {
        node.installed
            .as_ref()
            .is_some_and(|installed| !installed.contains(target))
    })
    .map(|node| node.node.as_str())
    .collect();
```

A node already on the target has nothing to exec, so it can't be missing it. A node that doesn't report its store (`None`) isn't blamed: the node-side check still stands behind the gate. `as_ref` turns an `&Option<Vec<_>>` into an `Option<&Vec<_>>` so `is_some_and` can look inside without taking the vector away from `node`. Everything else is named, all at once: `cannot roll back to v0.1.0: it is not installed in the binary store on node n2, node n3`. That's better than the old path even when it did pause, which only ever told you about the first node it tried.

The probe reads the field leniently, the way it reads `failed_upgrade_ids`:

```rust
let installed_versions = value["installed_versions"].as_array().map(|versions| {
    versions
        .iter()
        .filter_map(|version| version.as_str()?.parse().ok())
        .collect()
});
```

The `?` inside the closure is worth a second look. In a function returning `Option`, `?` on a `None` returns `None` from that function, and here the function is the closure. So an entry that isn't a string is skipped by `filter_map` rather than failing the whole probe.

### The laptop cluster says which versions

The third late refusal was the quickstart's. Rerun a newer installer over a laptop cluster from an older release and it refused with "existing cluster parameters differ; resume with the original parameters". True, but which parameter? The saved record names the release that set the cluster up, and the installer can only install its own, so there are no "original parameters" to resume with. `spec_mismatch` now treats a version change separately:

```text
cluster "laptop" was set up with v0.1.0, and this installer is v0.1.1. Before 1.0, a release that changes the cluster's protocol or state format can't take over an older cluster: run `relish local destroy --yes` and set it up again, then re-apply your apps. …
```

It adds `--name` when the cluster isn't the default `laptop`, so the command can be pasted as is. Any other change lists each field with its saved and requested value (`nodes: saved 3, requested 1`).

### What we decided not to do

We didn't read the candidate's formats on the client. relish has the bytes, but it may be a Mac talking to Linux nodes, and it can't execute their binary. The leader shares the nodes' platform and already runs the same check for its own upgrade.

We didn't treat an unreachable node as missing the rollback target either. The start gates leave unreachable nodes to the orchestrator, which re-probes each one as the walk reaches it, and the rollback gate does the same. A rollback is often what you reach for when something's already broken, and a gate that refused because one node was down would get in the way exactly then.

### Tests

`plan::tests` covers the rollback gate: a version missing from two of three stores names both nodes, and a node already on the target or not reporting its store passes. `manager::tests` covers the candidate check through the leader's manager: a signed script that prints `{"protocol":1,"state":1}` is refused as `IncompatibleFormats` with both pairs in the message and nothing staged; a candidate with a bad external signature is refused before it runs (the script would `touch` a file, and the file must not exist); a compatible one passes and still stages nothing. `installed_versions_lists_the_binary_store` and `a_probe_reads_the_binary_store_a_node_reports` cover the new field from both ends. The quickstart tests check the version message, the `--name` form and the per-field list. The cluster suite gets two real-binary tests: `start_refuses_a_candidate_with_other_formats_before_recording_a_run` pushes a signed incompatible candidate through `relish upgrade start` and checks for the refusal with nothing recorded and no node moved, and `rollback_to_a_version_the_nodes_lack_is_refused_before_recording_a_run` asks for a rollback to a version no node holds and checks for a 409 naming every node.

## Two voters, no way through

The appliance work (#259) found the next late refusal on a pair of thin clients. Two machines formed a cluster, the council reconciler promoted the second one, and the council had two voters. `relish upgrade start` answered "starting", the run reached `UpgradingCouncil`, and it stayed there. `relish upgrade status` gave no reason. `relish upgrade abort` refused, because only a paused run can be aborted, and this one wasn't paused. It was waiting.

Waiting for what? The quorum check from §14.9. With two voters, quorum is two, so taking either one down for its swap leaves one, short of a majority. `live_quorum_headroom_ok(2, 2)` is `false`, and its unit tests pin exactly that. The orchestrator did the right thing on every tick: it refused to break quorum. It just had no way to say that the wait would never end.

Is two special? Work it through. A council of `n` voters needs `n / 2 + 1` for quorum (`/` on integers truncates in Rust, as in C and Go), and one voter down leaves `n - 1`:

| Voters | Quorum | One down leaves |
|--------|--------|-----------------|
| 1 | 1 | nobody, but there's no quorum to keep: the leader execs in place |
| 2 | 2 | 1 |
| 3 | 2 | 2 |
| 4 | 3 | 3 |
| 5 | 3 | 4 |

Two is the only size that can never take a step. So it's a fact the leader can check before recording anything, like the format and rollback checks above, and it's another pure function in `upgrade::plan`:

```rust
pub fn check_council_can_roll(configured_voters: usize) -> Result<(), UpgradeError> {
    if configured_voters <= 1 {
        return Ok(());
    }
    let quorum = configured_voters / 2 + 1;
    let remaining = configured_voters - 1;
    if remaining >= quorum {
        Ok(())
    } else {
        Err(UpgradeError::CouncilTooSmallToRoll {
            voters: configured_voters,
            remaining,
            quorum,
        })
    }
}
```

The early return covers more than the table's first row. `configured_voters - 1` on a `usize` of zero would underflow, which panics in a debug build and silently wraps to an enormous number in a release one. Unsigned arithmetic makes you deal with the edge instead of handing you a count of minus one.

The handlers read the configured voter set from Raft's metrics and turn the error into a 409:

```rust
let configured_voters = council
    .metrics()
    .borrow()
    .membership_config
    .membership()
    .voter_ids()
    .count();
```

`metrics()` is a `tokio::sync::watch::Receiver`, and `borrow()` hands back a read guard on its latest value. The guard is a temporary, so it's dropped at the end of the statement. That's what we want: a guard held across an `.await` would stop the Raft task from publishing the next value. `start` and a cluster `rollback` both run the check after their cheap gates and before anything is written. In `start` it goes before the candidate check, because counting voters costs nothing and fetching a binary doesn't. The message says what to do about it: `a council of 2 voters can't upgrade one voter at a time: taking one down leaves 1, short of the 2 needed for quorum. Add a node so the council has at least three voters, then start again`.

The gate counts configured voters, not live ones, and that's deliberate. A three-voter council with one voter down can't take a step either, but that wait ends: bring the voter back and the run carries on. So the orchestrator still waits there, and now it says so, once, when the wait begins:

```rust
let mut hold_logged: Option<String> = None;
// ... on each tick ...
if quorum_ok || !voter_phase {
    hold_logged = None;
} else if hold_logged.as_deref() != Some(upgrade.upgrade_id.as_str()) {
    eprintln!("bun: cluster upgrade {} waiting: {live_voters} of {configured_voters} voters alive, ...");
    hold_logged = Some(upgrade.upgrade_id.clone());
}
```

`as_deref` turns an `&Option<String>` into an `Option<&str>` without cloning, so it compares directly with `Some(upgrade.upgrade_id.as_str())`. Remembering the run's id rather than a plain `bool` gives a new run that starts waiting its own line, and clearing it when quorum returns does the same for a second wait in the same run.

### What we decided not to do

We didn't let `abort` end a waiting run. A run waiting on quorum may already have moved its workers, and `abort` refuses once a node has moved for a good reason: it would leave the cluster on two versions. Refusing the run up front removes the one case with no exit, without loosening the rule for the cases that have one.

### Two machines, one voter

The table above has a second lesson in it, and 0.2.1 took it (D12, #694). A two-voter council can't survive losing either voter, and it can't upgrade, so why did the reconciler ever build one? It promoted every eligible node up to seven, and nothing kept the count odd. Now the council holds the largest odd number of voters the live nodes allow (chapter 2, "Odd numbers only"), so the pair of thin clients forms a one-voter council: the voter execs in place, the other machine upgrades as a worker, and the refusal never fires. The check stays anyway. A council an older release left at two voters, or one a decommission shrank to two, still has no way through, and the reconciler needs a tick or two to put it back to one. A guard that costs one comparison is cheap insurance for that window.

We didn't upgrade the leader first on a two-voter council either. The leader execs in place in under a second, so in principle the pair would survive it. In practice that's a second upgrade order with its own failure modes, written for a cluster size that can't survive losing a machine anyway. Three is the smallest council that tolerates a failure, so it's the smallest one we roll.

### Tests

`plan::tests` pins the arithmetic: `a_two_voter_council_is_refused_before_the_run_is_recorded` checks the variant's fields and that the message asks for three voters, and `one_voter_or_three_and_more_can_roll` walks the sizes that pass, zero included. `bun::api`'s `a_two_voter_council_refuses_to_roll_and_three_voters_can` checks the wiring: it forms an in-memory Raft council of two voters and one of three, and the handlers' check reads each one's configured voters, refusing the pair with a 409 that asks for a third node and letting the trio through.

We first wrote that as a real-binary test in the cluster upgrade suite, and it timed out waiting for the second node to vote. Three minutes in, the council still had one voter. The suite's own forwarding test says why in a comment: its harness keeps a one-voter council, so it can't build a two-voter one at all. We kept the in-memory version rather than teach the harness to grow its council for one assertion.


## The headline command that couldn't

`relish upgrade start v0.2.0` is the command the whole chapter builds up to, and the 0.2.0 audit ([#687](https://github.com/reliaburger/reliaburger/issues/687)) found that it had never worked against a published release. Three things were wrong, and each one alone was enough.

The first was the signature. A network upgrade needs two: the release's and the operator's (§14.2). `package.py` writes the release one into `metadata.json` and, quite properly, `null` for the operator's, because only the operator holds that key. The version form copied that `null` straight into the directive, and `--sig` only worked with `--binary`. Every node then refused with `ExternalKeyRequired` or `ExternalSignatureInvalid`. The only working path was to download the binary by hand, countersign it, and roll it with `--binary`.

The second was the platform. relish chose the artefact with `platform_key()`, which is `std::env::consts::OS` and `ARCH` of the machine relish runs on. From a Mac that's `macos-aarch64`, and there is no bun for macOS in the metadata, so the command found nothing. From an x86_64 admin box upgrading arm64 nodes it found something worse: the wrong architecture, which then failed the `--compatibility` probe on every node.

The third was the fallback. relish decides between a cluster and a single node by asking `GET /v1/upgrade/cluster`, and it treated *any* error as "no council here". A timeout or a 502 in a real cluster turned a rolling upgrade into a single-node one, aimed at whichever node relish happened to be connected to. Possibly the leader. No ordering, no quorum check, no run record, and in the network form a directive pointing at a temp file that existed only on the laptop.

### Asking the nodes

The fix for the platform is to ask the right machine. `/v1/version` now carries `platform`, and relish asks every live node through the connected node's relay (the same one `relish wtf` uses), so it works from a laptop that can't reach the guests directly. Then it picks one artefact per platform present:

```rust
let mut chosen = BTreeMap::new();
for node in nodes {
    let (platform, artifact) = release
        .platforms
        .get_key_value(&node.platform)
        .ok_or_else(|| /* names the node and its platform */)?;
    chosen.insert(platform.as_str(), artifact);
}
Ok(chosen.into_iter().collect())
```

`get_key_value` returns the map's own copy of the key as well as the value, both borrowed from `release`. That matters for the return type, `Vec<(&'a str, &'a PlatformArtifact)>`: the `'a` says both halves live as long as the metadata does, which the node's own `String` wouldn't. A `BTreeMap` rather than a `HashMap` gives a sorted, deterministic order, so the download log and the tests don't depend on hashing.

One artefact per platform means the cluster run has to carry several builds, and each node has to get its own. `ClusterUpgradeState` used to hold one `binary_sha256` and one pair of signatures. It now holds `binaries: Vec<PlatformBinary>`, and every `NodeUpgradeRecord` remembers its node's `platform`, filled in from the probes the leader already makes at start, or from the orchestrator's first poll. The choice itself is strict:

```rust
match platform {
    Some(platform) => binaries.iter().find(|binary| binary.platform == platform),
    None => match binaries {
        [only] => Some(only),
        _ => None,
    },
}
```

`[only]` is a *slice pattern*: it matches a slice of exactly one element and binds it. A node whose platform we know gets exactly its own build or nothing; one we haven't heard from yet gets the only build if there is just one. "Nothing" becomes a refused directive that pauses the run with `the upgrade carries no v0.2.0 build for platform linux-aarch64`, which beats handing it an x86_64 binary. The leader checks the same thing before it records the run, so in practice that refusal comes back to relish as a 409.

The orchestrator change ran into the borrow checker in a way worth showing. The walk loops over `state.nodes.iter_mut()` and, inside the loop, needs to build a directive from the rest of `state`. Rust won't let you hold a mutable borrow of one field while also borrowing the whole struct. Cloning `state` every tick would work but copies the node list, which can be thousands long. Instead:

```rust
let nodes = std::mem::take(&mut state.nodes);
let binaries = state.clone();
state.nodes = nodes;
```

`std::mem::take` moves the vector out and leaves an empty one in its place, so the clone copies everything but the nodes. Then the vector goes back. Three lines, no `unsafe`, and the compiler is satisfied that nobody can see the node list half-moved.

### The operator's signature

The version form now takes `--external-key`: relish downloads each build, checks its hash against the metadata, and countersigns it with the operator's key, using the same `signing::countersign` that `relish dev countersign-binary` uses. Or the operator countersigns beforehand and passes the envelope with `--sig`, as long as every node shares one platform (one envelope signs one binary). If neither is given, and the metadata comes from a public host that has no operator signature, relish stops before downloading anything and says which flag to pass. Better one clear refusal on the laptop than a 409 from every node.

### Only "no council" means single node

The fallback now reads the answer as a type, not a hope:

```rust
pub fn topology(answer: Result<serde_json::Value, RelishError>) -> Result<Topology, RelishError> {
    match answer {
        Ok(state) => Ok(Topology::Cluster(state)),
        Err(RelishError::ApiError { status: 503, ref body }) if says_no_council(body) => {
            Ok(Topology::SingleNode)
        }
        Err(error) => Err(error),
    }
}
```

The middle arm combines three things. It destructures the error variant and matches the literal `503` in its `status` field at the same time. `ref body` borrows the field instead of moving it out, because the guard (`if says_no_council(body)`) runs before Rust knows the arm is taken, and if the guard fails the last arm still needs the whole `error`. And the guard compares the body's `error` with `crate::upgrade::NO_COUNCIL`, the same constant the bun handlers answer with, so the two sides can't drift apart. `start`, `status` and `rollback` all go through `topology`, and every other failure surfaces as itself.

### Staging that cleans up after itself

On a single node the downloaded binary has to land somewhere the local bun can read. It used to go to `$TMPDIR/reliaburger-upgrade-<sha>` with `std::fs::write`, a predictable name that follows a symlink someone planted there, and it was never removed. Now `StagedBinary` holds a `tempfile::TempDir`, created owner-only with a random name, and writes the file with `create_new`, which refuses anything already at the path. `TempDir` deletes the directory in its `Drop` implementation, so the staged copy disappears as soon as the `StagedBinary` goes out of scope, after the node has answered (it reads the file before it does). That's RAII (resource acquisition is initialisation): the value owns the resource, so the cleanup can't be forgotten on an early `return` or a `?`.

### Same format only, until 1.0

Fixing all of that still leaves an honest problem. Every release from 0.1.0 to 0.2.0 changed the cluster protocol or the state format, and nodes refuse a binary with another pair. So no published release has ever rolled onto another, and none could. The maintainer's decision (D31 in [#674](https://github.com/reliaburger/reliaburger/issues/674)) was to say so plainly: until 1.0, self-upgrade works between builds of the same format, and a format change needs a fresh cluster. Shipping a patch release that keeps its predecessor's pair, and qualifying a real published-to-published walk on it, is a goal rather than a 0.2.0 gate.

Two changes make that rule visible before anyone hits a refusal. `package.py` now publishes each release's `compatibility` pair in `metadata.json`, read from `CURRENT` in `src/compatibility.rs`, and `relish upgrade check` compares it with what the cluster speaks. A 0.1.6 operator asking about 0.2.0 gets `v0.2.0 changes the cluster formats (protocol 46 -> 51, state 63 -> 68), so it needs a fresh cluster`, not a command the cluster will refuse. `start` refuses the same release before it downloads anything. The [release guide](../releasing.md#upgrading-from-016) has the recreate procedure and the list of what doesn't survive it.

The other change is the version number. Builds from main said `0.1.6` while speaking 51/68, so a tip `relish setup --quickstart` downloaded released 0.1.6 nodes that refused it, its refusals named "reliaburger v0.1.6" next to the new pair, and a dev `bun-v0.1.6` collided in the binary store with the real one. Main is now `0.2.0-dev`. `BinaryVersion::is_pre_release` asks semver whether the version has a pre-release part, and quickstart refuses a pre-release without `--development-binaries` or a candidate mirror, because there is nothing correct to download for it.

### Tests

`relish::upgrade::tests` covers each finding. `version_form_carries_the_countersigned_external_signature` checks that both `--external-key` and a countersigned `--sig` produce a signature `verify_binary` accepts with the operator's key, and that neither, an envelope for other bytes, or one never countersigned is refused. `artefact_is_chosen_per_node_platform_not_cli_host` gives an arm64 cluster, a mixed one and a node on a platform the release lacks. `a_cluster_timeout_does_not_fall_back_to_single_node` and `only_no_council_answer_selects_the_single_node_path` pin `topology`. `check_reports_a_format_change_as_needing_a_fresh_cluster` renders `check` for both pairs, and `network_download_is_staged_privately_and_removed` checks the directory's mode and that dropping the value removes it.

On the bun side, `upgrade::orchestrator`'s `each_node_is_directed_to_the_build_for_its_own_platform` and `a_node_whose_platform_has_no_build_fails_instead_of_taking_another` drive the walk with mock nodes on two platforms, and `upgrade::plan`'s `each_node_is_compared_with_the_build_for_its_platform` does the same for the start-time checks. `metadata_json_carries_the_compatibility_pair` in `scripts/release/test_package.py` packages a release and compares the pair with the source. Quickstart's `a_dev_version_without_development_binaries_is_refused` pins the new refusal.

The gated cluster suite gained `version_form_rolls_the_nodes_platform_build_countersigned_by_relish`. It serves release metadata from a local HTTP server, with the real build under the nodes' platform and a decoy under another, and runs `relish upgrade start v0.2.0 --external-key` against four real nodes. A copy of the metadata one protocol generation on is refused with "fresh cluster" before anything is recorded; the real one completes. Every node in that harness runs on the test host's platform, so it can't show a mixed cluster; the unit tests do that.

### What we decided not to do

We didn't make the leader download the release. It would know every node's platform without asking, but it would need outbound internet access that air-gapped clusters don't have, and the operator's key would have to live on the cluster. Keeping download and countersigning on the operator's machine keeps that key off every node.

We didn't let `--binary` cover a mixed cluster. One file is one architecture's build. Taking a `--binary` per platform would be possible, but the version form already does that job with less to get wrong.

And we didn't sign the metadata. It's still a list of things that exist, and the binary signatures are still the trust anchor. The new `compatibility` field can at worst make `check` give wrong advice; the nodes' own `--compatibility` probe is what actually refuses.


## A swap that deposed the leader

The cluster suite's `paused_upgrade_can_be_aborted_or_replaced_by_a_rollback` poisons one node's v0.2.0, lets the run pause, aborts it and starts another one that should pause on the same node ([#783](https://github.com/reliaburger/reliaburger/issues/783)). On a second laptop it failed three times in a row. Twice the second run didn't pause first: it upgraded other nodes, then paused on the poisoned one, and the test timed out waiting for every node to be back on v0.1.0.

The test plans each run from the current leader: the leader goes last, and the first other node in its list goes first. That's the node it poisoned. So if leadership moved between the two runs, the poisoned node was no longer first in the walk. Both bad version maps fit exactly that. Why would leadership move, though? Nothing in the test kills the leader.

So we watched it. A task in the test polled every node's `/v1/cluster/council` every 100 ms and printed the leader and term whenever they changed, and the upgrade manager printed a timestamp at each step of `prepare`. Five of six voter swaps took leadership away from a healthy leader, on a Mac where the test still passed:

```text
fetch-end    776345
verified     782992    6.6 s of signature checks
probe-end    787097
n1: down     787683    n1's API stops answering
stage-end    796895    9.8 s of staging
exec         796929
n0: leader=null term=2   797114
```

The node being upgraded (n1) did seconds of synchronous work inside an `async fn`. `verify_binary` hashes the whole binary with SHA-256 and checks two Ed25519 signatures over it, and `stage` reads the copy already on disk, hashes both, writes and syncs. On a 590 MB debug build that's the better part of 16 s. A Tokio worker that's busy in plain code can't run anything else, and tasks queued behind it on that worker wait too. The council's Raft core was one of them. It missed the leader's heartbeats, so when staging finished its election timer had long expired, and it called an election at term 2 just before it exec'd. The leader saw the higher term and stepped down. The cluster elected someone again about two seconds later, usually the old leader. Sometimes not.

The rollback path already did this right: `prepare_rollback` reads and verifies the stored binary inside `tokio::task::spawn_blocking`. The upgrade path now does the same. Here's the signature check:

```rust
let release_keys = self.release_keys.clone();
let external_key = self.external_key;
let checked = envelope.clone();
let (bytes, verified) = tokio::task::spawn_blocking(move || {
    let verified = signing::verify_binary(
        &bytes,
        &checked,
        &release_keys,
        external_key.as_ref(),
        is_network,
    );
    (bytes, verified)
})
.await
.map_err(std::io::Error::other)?;
verified?;
```

`spawn_blocking` runs the closure on Tokio's separate pool of threads that are allowed to block, so the workers stay free for heartbeats and API calls. The closure must be `'static`: it can outlive the function that started it, so it can't borrow anything from it. The `move` keyword moves the 590 MB `Vec<u8>` into the closure, which costs nothing (a `Vec` is a pointer, a length and a capacity). Then we need the bytes back for the compatibility probe and for staging, so the closure returns them in a tuple next to the result. That's the usual way to lend owned data to another thread in Rust: hand it over and get it back, instead of sharing it behind a lock. `external_key` is an `Option<[u8; 32]>`, which is `Copy`, so assigning it copies it and there's nothing to clone.

The `.await` gives a `Result<(Vec<u8>, Result<(), UpgradeError>), JoinError>`: the outer error means the closure panicked. `std::io::Error::other` turns that into an I/O error, and `UpgradeError`'s `#[from] std::io::Error` lets `?` convert it the rest of the way. The inner result is the verification itself, checked with `verified?` once we have the bytes back.

Staging does the same with the store. `BinaryStore` is a directory path and a file name stem, so cloning it is cheap, and the clone moves into the closure with the bytes and the envelope. The first-upgrade bootstrap that copies the running executable into the store when it isn't there yet went in with it. It used to be a method on the manager, and a closure that called it would have had to borrow `self`, which a `'static` closure can't. Now it's a free function that takes the store and the running version, so the closure can own what it needs.

### Tests

`upgrade::manager`'s `preparing_a_large_binary_leaves_the_runtime_free` runs `prepare` on a single-threaded runtime with a 96 MB candidate (a shell script that answers `--compatibility`, exits, and then carries 96 MB of padding it never reads). Beside it, a ticker task sleeps 5 ms at a time and records the longest gap between wake-ups. With one runtime thread, any work done in place stops the ticker for exactly as long as it takes. Before the change the longest gap was 489 ms of a 1.36 s `prepare`; the test allows 250 ms, a quarter of Raft's shortest election timeout.

The cluster test's assertions stay as they were. (Its harness began stripping local symbols as well as debug ones from the candidate it pushes: on the Mac the build had grown to 540 MB with debug symbols gone, past the registry's 512 MiB upload cap, and the suite couldn't start. In December the 0.4.0 train's Linux build reached 575 MB even so, because about half of an unoptimised binary is its symbol table, so the harness now strips every symbol: the fixture only has to run, and nobody reads a backtrace from it.) Its plan depends on who leads, and that dependence is what caught a bug that would otherwise only have shown up as a leader election per upgraded node in production logs. With the change, the leader-and-term poller showed term 1 and the same leader through all four voter swaps of two runs.

### What we decided not to do

We didn't stop a node from campaigning while it prepares a swap. Switching its elections off (`raft.runtime_config().elect(false)`) would hide this symptom, but the cause was a starved runtime, and a starved runtime also delays the node's API answers and gossip. Moving the blocking work off the workers fixes all three.

We didn't lengthen the election timeout either. One to two seconds is what lets the cluster notice a dead leader quickly, and a node that blocks its own workers for ten seconds would still outlast any sensible value.

### The stalls the first fix left behind

The new test then failed in CI, twice, but only in the coverage run: "prepare held the runtime for 291 ms of its 3.28 s" ([#794](https://github.com/reliaburger/reliaburger/issues/794)). Coverage instrumentation makes everything slower, so it's tempting to call that noise and raise the bound. But the ticker doesn't measure how slow `prepare` is. It measures how long the worker went without running anything else, and the hashing and staging were already elsewhere. So something else was still on the worker.

We reproduced it on a Mac by running the test 200 times under `cargo llvm-cov nextest --stress-count 200` while two loops wrote and synced 512 MB files and four more spun the CPU, with other agents' builds running beside them (load average 55 to 70 on 12 cores). Four runs failed, with stalls of 251 to 416 ms. Recording a timestamp at each step and lining the timestamps up against the ticker's gaps found three culprits, none of them hashing:

- **The marker's syncs.** `UpgradeMarker::store` writes the `Staged` marker, syncs it, renames it and syncs the directory. That's a few hundred bytes, but a sync waits for the disk, and on a disk that has just taken 96 MB of staged binary it waited up to 516 ms.
- **The probe's delete.** The compatibility probe runs a private copy of the candidate. That copy is a `tempfile::TempPath`, which deletes its file when it's dropped, and it was dropped at the end of `check_binary`, on the worker. Deleting a 96 MB file frees every page of it: up to 230 ms.
- **The copy of the bytes.** `check_binary` took its own `Vec<u8>`, so `fetch_verified` called `bytes.clone()` on the worker, a 96 MB allocation and copy.

The second one is worth a moment, because it's the Rust one. `Drop` is Rust's destructor: a type can implement it, and the compiler calls it wherever a value goes out of scope, with nothing in the source to mark the spot. That's what makes `TempPath` tidy (you can't forget to delete the file), and it's also why blocking work can hide behind a closing brace. In async code, ask where the drop happens, not just where the work starts.

The fix moves each of the three to the blocking pool. The verification closure now writes the probe's copy too, from the bytes it has just checked, so there's no second copy at all:

```rust
let (bytes, probe) = tokio::task::spawn_blocking(move || {
    let probe = signing::verify_binary(
        &bytes,
        &checked,
        &release_keys,
        external_key.as_ref(),
        is_network,
    )
    .and_then(|()| super::compatibility::write_probe(&bytes, &probe_directory));
    (bytes, probe)
})
.await
.map_err(std::io::Error::other)?;
```

`Result::and_then` runs its closure only when the result is `Ok`, so a candidate that fails its signature check is never written anywhere executable. The closure's parameter is `()`, the unit value an `Ok(())` carries, written as a pattern. `write_probe` returns a `Probe`, a newtype around the `TempPath`, and `query_probe` takes it by value, launches it, and hands it to the blocking pool to be deleted:

```rust
let answer = query(&probe.0).await;
let _ = tokio::task::spawn_blocking(move || probe.0.close()).await;
answer
```

Taking `Probe` by value means the caller can't keep it, so the delete can only happen in one place. `close()` is `TempPath`'s explicit delete. It returns the I/O error that `Drop` would have swallowed, and we ignore it the same way: the answer is what the caller needs, and a stray temporary file doesn't change it. Staging got the marker. The manager builds the `UpgradeMarker` first, moves it into the staging closure, and the closure stores it after the binary and hands it back, as the verification closure hands back the bytes. The rollback path had the same delete and the same syncs on its worker, so it got the same treatment.

How we measured mattered too. The first timestamps went out with `eprintln!`, and on the loaded Mac a line to the log file sometimes took 270 ms by itself, which looked like yet another stall. The fixture's own `upgrade-fixture phase=...` lines do the same under `--no-capture`. Pushing the timestamps onto an in-memory list and printing it once at the end gave clean readings. (CI captures each test's output through a pipe, so it doesn't pay this; the timestamps did.) Two control tests, a ticker beside a bare two-second sleep and a ticker beside a blocking-pool hash of 96 MB, never saw more than 25 ms on the same loaded machine. So the bound wasn't too tight for the machine, and it stayed at 250 ms. After the fix the same 200-run loop, under the same load, passed 200 times out of 200.

### The probe's launch

One more step sat in the same timeline without causing the election: about 4 s between `verified` and `probe-end` ([#793](https://github.com/reliaburger/reliaburger/issues/793)). Most of that is the launch. `tokio::process::Command::spawn` looks async because it lives in `tokio`, but it's a plain function: no `.await`, and it returns only once the kernel has exec'd the new program. On macOS the first exec of a new file waits while the host assesses it, and the probe's private copy is always new. So the worker sat in `spawn` for seconds, exactly as it had sat in the hashing.

The launch now goes to the blocking pool, with the same hand-over-and-hand-back as the bytes:

```rust
let launched = tokio::task::spawn_blocking(move || {
    let launched = command.spawn();
    (command, launched)
})
.await
.map_err(std::io::Error::other)?;
```

The command comes back because a launch that fails with `ETXTBSY` is retried. Blocking-pool threads carry the runtime's context, so the child is still one the runtime can wait on, and if the upgrade is cancelled mid-launch, the child is dropped when the launch finishes and `kill_on_drop` stops it. We had two other patterns to hand. The managed-status check pays the assessment ahead of time by running the binary once early, but here the probe *is* that first run, so there's nothing earlier to move it to. The boot-time hash runs on a detached `std::thread` so that a start-up error doesn't wait for it, but the probe's answer is the very next thing the upgrade needs, and a plain thread has no runtime to register the child with. `spawn_blocking` is the simplest of the three.

### When the ticker blamed the wrong thread

In October the runtime-free test failed again, on a Mac running several agents' builds at once (load average about 100): "prepare held the runtime for 352 ms" ([#1078](https://github.com/reliaburger/reliaburger/issues/1078)). It passed alone. We'd been here before, so we didn't touch the bound; we asked what the worker was doing during the gap.

This time we timed every poll of the `prepare` future (wrapping it in `std::future::poll_fn`, which calls our closure each time the runtime polls), sampled the runtime thread's CPU time and run state from another thread every 2 ms (macOS's `thread_info`), and ran a second one-thread runtime with the same ticker on a fresh thread beside it. Two failures in 160 runs at load average 70 to 297, and 21 gaps over 100 ms. All of them looked the same:

- They came in the first 600 ms, and no poll of `prepare` inside them took more than 20 ms.
- The runtime thread used under 0.3 ms of CPU across a 378 ms gap, and every sample said it was runnable.
- The control ticker never saw 50 ms.

So the thread was ready to run and nothing ran it. `prepare` wasn't holding the worker; the scheduler was. The difference between the two threads was the test's own setup. It built the 96 MB candidate and signed it twice on the runtime's thread, seconds of CPU, right before it started measuring. macOS, like most timesharing schedulers, ranks a thread that has just used a lot of CPU below fresher ones for a while, and with hundreds of runnable threads on twelve cores "a while" was long enough to miss a few hundred milliseconds of turns.

The fix is in the test. The setup runs on a thread of its own, with `std::thread::scope`, so it can borrow the fixture and the bytes instead of moving them (a scoped thread is guaranteed to finish before the scope ends, so the compiler lets it borrow). The test also yields once before calling `prepare`, the trick from the probe test below, so the ticker sees `prepare`'s first poll too. After that, 100 instrumented runs at load average 107 to 254 saw a longest gap of 44 ms and a longest poll of 10 ms, and the plain test then held the bound in 150 runs at load average 254 to 580 (one of them failed anyway, when the shared disk filled up). The bound is still 250 ms.

In November it failed a third way: it didn't finish. Inside a `make ci` on a Mac Studio at load average 26 it ran out of nextest's 60 s ([#2021](https://github.com/reliaburger/reliaburger/issues/2021)). The test copies, hashes and stages 96 MB and execs a fresh file, and each of those waits on a disk and a first-run scan that other builds keep busy. It took 22 s beside twelve processes writing and `F_FULLFSYNC`ing 8 MiB files, against about 3 s alone. The 250 ms bound is on the ticker's longest gap, not on `prepare`'s total, so we didn't shrink the candidate that makes a stall visible. `.config/nextest.toml` gives the test 180 s instead, as a hang guard.

`upgrade::compatibility`'s `a_slow_probe_launch_leaves_the_runtime_free` is the same ticker test, around a launch made slow on purpose. It can't rely on Gatekeeper being slow (CI's Linux has no Gatekeeper at all), and a script that sleeps doesn't help: `spawn` returns as soon as exec succeeds, before the script's first line runs. Instead the test gives the command a `pre_exec` hook, which runs in the forked child just before exec, that sleeps for a second. The parent's `spawn` waits that second on any host. Before the change the ticker saw a 1.0 s gap; now it sees milliseconds. The first draft of the test passed against the old code, though. On a one-thread runtime the ticker doesn't start until the test yields, and the old launch blocked before its first `.await`, so the ticker missed it entirely. A `tokio::task::yield_now().await` before the launch lets it take its first reading.

### Measuring the work, not the gap

In December a sweep of tests that bet on wall-clock speed ([#2801](https://github.com/reliaburger/reliaburger/issues/2801)) listed both ticker tests again, as tests a busy enough host can fail with nothing wrong. The October measurements had already shown why: across a 378 ms gap, the runtime thread used under 0.3 ms of CPU. A ticker measures how long the thread went without running, and a loaded host can make that long without `prepare` doing anything. So we stopped asking the clock.

On a one-thread runtime, the test's own thread is the runtime's only worker, so the work `prepare` does in place is CPU time spent by that thread. `clock_gettime(CLOCK_THREAD_CPUTIME_ID)` reads a thread's CPU time on Linux and macOS, and unlike the wall clock it doesn't grow while the thread waits for a core:

```rust
fn thread_cpu_time() -> std::time::Duration {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `CLOCK_THREAD_CPUTIME_ID` is a valid clock on Linux and
    // macOS, and `time` is a valid, exclusively borrowed out-pointer
    // for the duration of the call.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    assert_eq!(status, 0, "clock_gettime failed");
    std::time::Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}
```

`clock_gettime` is a C function, so calling it is `unsafe`: it writes through a pointer, and the compiler can't check what's at the other end. `&mut time` coerces to the `*mut timespec` the binding asks for, and the `// SAFETY:` comment is our side of the bargain.

The runtime's timer and I/O driver, and the ticker beside `prepare`, run on that thread too, so the test counts only the time spent inside `prepare`'s own polls. It wraps the future in `std::future::poll_fn`, whose closure runs each time the runtime polls, and reads the clock either side of each `poll`:

```rust
let mut on_runtime = Duration::ZERO;
let prepared = std::future::poll_fn(|context| {
    let before = thread_cpu_time();
    let poll = preparing.as_mut().poll(context);
    on_runtime += thread_cpu_time().saturating_sub(before);
    poll
})
.await;
```

`preparing` is the `prepare` future pinned with `std::pin::pin!`. A future that refers to itself mustn't move once polled, so `poll` takes it as `Pin<&mut Self>`, and `as_mut()` re-borrows the pin for each call. Before that, the test times one SHA-256 pass over the 96 MB candidate on the same thread, and it asserts that `prepare`'s polls used less than half of that. On the MacBook the polls came to about 3 ms against a pass of 45 to 85 ms, and a hash of 96 MB added in place, as a deliberate regression, failed the check. Hashing the bytes, checking a signature over them or copying them in place costs at least one such pass on any host, loaded or not, and coverage instrumentation slows the pass and `prepare` alike. The ticker stays, with a one-second bound, to catch waits that cost no CPU, such as an `fsync` made in place.

The probe test lost its clock altogether. Its `pre_exec` hook no longer sleeps. It writes a byte to one end of a Unix socket pair, then waits up to 30 seconds for a byte back, and a task on the runtime reads the first byte and answers. A launch made off the runtime gets its answer at once. A launch made on the runtime's thread would leave that thread inside `spawn`, waiting for an exec that waits for an answer only that thread could send, so the child gives up and the query fails. `write` and `poll` are async-signal-safe, so the forked child may call them. The verdict now depends on which thread can run, not on how fast it runs.

## A binary too big to hold

The 0.2.0 soak upgraded a three-node cluster of 2 GiB Lima VMs to a 114 MB signed build. Seven seconds after `relish upgrade start`, the kernel killed Bun on node 1: `Out of memory: Killed process 141380 (bun) ... anon-rss:1084604kB` ([#892](https://github.com/reliaburger/reliaburger/issues/892)). The harness had run `relish` on node 1, so the binary went into node 1's registry, and node 1 was the first node the leader told to upgrade. Then it fetched the binary from itself.

Count the copies. The registry's blob `GET` read the whole file into a `Vec<u8>` before it answered. The upgrade manager's `fetch_once` collected the response with `response.bytes()` and turned that into a `Vec` with `to_vec()`, a second copy while the first was still alive. The leader's start-time check had just done the same against node 1's registry, which cost node 1 another read of the blob. So a node that already used 600 MB (more on that in [chapter 3](03-talking-to-each-other.md#the-buffer-every-connection-kept-020-soak-fix)) needed several hundred more for a few seconds, on a machine with 2 GiB and no swap.

We wrote the test before touching the code. `tests/upgrade_memory.rs` is its own test binary with a counting global allocator, like `tests/mayo_memory.rs`: every heap allocation in the process goes through it, so it can say exactly how much heap a call had live at its peak. Each test writes a 64 MiB candidate to disk, signs it, drops the bytes, and only then starts counting. Before the fix:

| Path | Peak heap above the start |
|------|---------------------------|
| `prepare` from a registry | 193 MB |
| the leader's `check_candidate` | 193 MB |
| `prepare` from a local file | 67 MB |
| `prepare_rollback` | 67 MB |

Three times the binary for a registry fetch, once for everything else. After the fix the four peaks are 388 KB, 518 KB, 3 KB and 3 KB, and the tests allow 4 MiB whatever the binary's size.

### The candidate lives on disk

The fix is a new type, `upgrade::candidate::Candidate`, a newtype around `tempfile::TempPath`: a private file, created owner-only under an unpredictable name in the binary directory, deleted when the value is dropped. A registry fetch writes each piece of the body to it as it arrives:

```rust
let (candidate, mut file) = Candidate::create(&self.candidate_directory()?).await?;
while let Some(piece) = response
    .chunk()
    .await
    .map_err(|e| unavailable(e.to_string()))?
{
    file.write_all(&piece).await?;
}
file.flush().await?;
drop(file);
Ok(candidate)
```

`response.chunk()` returns `Option<Bytes>`: the next piece of the body, or `None` at the end. `while let` loops for as long as the pattern matches, so the loop ends on `None`. A body cut off before its declared length comes back as an error, which the `map_err` turns into the same transient `FetchUnavailable` a dropped connection gives. The `flush` isn't decoration. A `tokio::fs::File` does its writes on the blocking pool, and `write_all` can return before the last one has landed. We also drop the handle on purpose, because Linux refuses to `exec` a file that something still holds open for writing (`ETXTBSY`), and the compatibility probe is about to run this very file.

Every exit from that function that isn't `Ok` drops `candidate`, and its `Drop` deletes the file. So does a retry's timeout, which drops the whole `fetch_once` future mid-flight. A half-downloaded binary can't be mistaken for a whole one, and it can't pile up. A local-file upgrade (`relish upgrade start --binary` on a single node, or a download relish staged) goes through `Candidate::copy_from`, which copies the operator's file into a candidate with `std::io::copy`. On Linux that moves the bytes inside the kernel. The copy is the point: the operator's path can change after we read it, and the copy can't.

### Verifying bytes you don't hold

Hashing a file in pieces is easy. The signatures are the problem. Ed25519 signs the whole message, and `ring` checks a signature over one contiguous `&[u8]`. There's no streaming API to feed it pieces. We could have changed what gets signed (a signature over the SHA-256, say), but every release in the wild is signed over its raw bytes, so that would have been a new signing scheme to solve a memory problem.

A read-only memory map gives `ring` its slice without putting the bytes on the heap:

```rust
let file = std::fs::File::open(&self.0)?;
if file.metadata()?.len() == 0 {
    return signing::verify_binary(&[], envelope, release_keys, external_key, network);
}
// SAFETY: the map is undefined behaviour only if the file changes
// while it is mapped. This file is a private copy that this process
// created owner-only, under an unpredictable name in the binary
// directory, and has finished writing; nothing else writes it, and
// the map is dropped before this function returns.
let map = unsafe { memmap2::Mmap::map(&file)? };
signing::verify_binary(&map, envelope, release_keys, external_key, network)
```

That `unsafe` block is worth reading slowly. `unsafe` doesn't switch off the borrow checker. It lets you call a function whose safety the compiler can't prove, and in exchange you write down why it holds. `Mmap::map` is `unsafe` because a `&[u8]` promises the bytes behind it won't change while it's alive, and the kernel makes no such promise about a file someone else can write (or truncate, which turns a read into a `SIGBUS`). Here nobody else can: we made the file, we stopped writing it, and nothing else knows its name. `Mmap` derefs to `&[u8]`, so `&map` passes straight to the existing `verify_binary`, and the old in-memory function is still the only place that decides whether a binary is trusted.

Why is this better than reading the file? The mapped pages come from the page cache. They count as file-backed memory rather than anonymous memory, and under pressure the kernel can drop them and read them back later. The OOM killer's arithmetic in the journal (`anon-rss`) never sees them.

The checked candidate then becomes the compatibility probe (`Candidate::into_probe` sets it to `0700`), and when the probe answers, `BinaryStore::stage_file` fsyncs it, makes it `0755` and renames it into place as `bun-v0.2.0`. The binary directory is on one filesystem, so that's a `rename(2)`, not a copy. There's a nice side effect: the bytes that run as the new Bun are the same file the signatures and the probe checked, not a second copy written from memory. The leader's `check_candidate` deletes its probe instead, on the blocking pool as before.

A file Bun writes into the binary directory and then never removes is a new way to leak, this time on disk. A Bun killed mid-download can't run its `Drop`. So `startup_action` sweeps `.candidate-*` and `.staging-*` files left in the directory, but only ones nobody has touched for ten minutes: several local nodes can share one build directory, and one of them may be downloading right now.

### The rest of the path

Two more places held the whole binary. The registry's blob `GET` now opens the file and streams it with `tokio_util::io::ReaderStream` in 64 KiB pieces, with the length from the file's metadata. An open file stays readable even if garbage collection unlinks the blob halfway through, so the stream can't be cut short by GC. `pickle::api`'s `blob_get_streams_a_large_blob_in_bounded_pieces` reads a 3 MiB blob back and checks that no piece is bigger than the read buffer. Before, it arrived as one 3 MiB piece.

And `relish` itself. It often runs on a node (the soak's harness does), and it read the operator's `--binary` into memory, then pushed `bytes.to_vec()`: two copies in a process on the same 2 GiB machine. Now it hashes the file in pieces, and `push_blob` streams it with `reqwest::Body::wrap_stream` and a declared `Content-Length`. The registry checks the digest, so a file that changed between the hash and the push is refused, not stored. A downloaded release still arrives in memory, because countersigning it with `--external-key` needs the bytes, but relish writes it to a private file straight after and frees them.

The behaviour tests sit beside the memory ones in `upgrade::manager`. A registry that sends half the binary and closes the connection gets a transient refusal and leaves no file behind, and a retry after it stages the whole binary, not the first half with the second appended. A tampered binary is still a `HashMismatch`, now read from the file, and is deleted. A passed leader check leaves nothing in the binary directory.

### The test that copied itself

A node's first upgrade has nothing to roll back to: a plain install has a `bun` file, not a `bun-v0.1.0`. So staging adopts the running executable into the store first. It copies it, hashes the copy and syncs it, a piece at a time like everything else here. In `first_upgrade_adopts_unversioned_binary_into_store` the running executable is the library's test binary, and that is 837 MB of debug build.

On 17 October the test timed out under `make test` on a laptop busy with other agents' builds ([#993](https://github.com/reliaburger/reliaburger/issues/993)). Its last line was `phase=stage-begin`, 51 ms in, and then nothing for 60 s. Nothing at all for that long looks like a blocked runtime or a lock. It wasn't. On an idle laptop, staging took 3.2 s. Under twelve spinning CPU loops and three writers that synced 1.5 GB files, with the sibling builds beside them, it took 7 to 18 s in a row of 20 runs, and 12 to 20 s in three lanes of 10 at load average 30 to 180. It got slower as the load climbed, and it always finished. macOS's `sample` caught the runtime thread parked in `kevent`, which is Tokio waiting with nothing to run, and the blocking-pool thread inside `Candidate::sha256`. The work was on the right thread. There was just 837 MB of it, and a 60 s budget held about three times the worst run we saw.

So the fix is in the test. `UpgradeManager` gained a private `adopt_from: Option<PathBuf>`, which `bun` leaves as `None`, meaning "the executable this process runs". The test points it at an 18-byte file, then checks that exactly those bytes landed as `bun-v0.1.0` and that the stub envelope holds their digest. That's a stronger check than before, which only asked whether the file existed. `adoption_copies_the_executable_this_process_runs_by_default` keeps the default honest without copying anything. Under the same load the staging step now takes 80 to 900 ms, and 50 of 50 runs passed.

### What we decided not to do

We didn't add a size limit to the download. The registry already refuses uploads over 512 MiB, and each attempt has a timeout, so a misbehaving registry can't stream into the file forever.

We didn't stream the hash. `fetch_once` could feed SHA-256 as the pieces arrive and refuse a wrong hash before the signature check reads the file again. But `verify_binary` checks the hash first anyway, from the page cache, and one check in one place is easier to trust than two.

We didn't raise the adoption test's timeout either. A longer budget would have hidden the 837 MB, and it would have stretched again as the test binary grew.

## A replacement that never answered

On 21 October the version-form walk stopped dead in CI ([#1273](https://github.com/reliaburger/reliaburger/issues/1273)). n2 upgraded and committed. Then n1 exec'd into v0.2.0, printed its start-up lines down to `Pickle registry listening`, and went quiet. For three minutes it didn't answer `/v1/version` and didn't gossip, and the leader waited with "2 of 3 voters alive". Oddest of all, n1 never reached a verdict on its own upgrade. The verification from [section 14.9](#the-replacement-must-prove-rejoin-locally-too) always ends within one hash wait and one rejoin period, 20 s with the test's settings: the node either commits or writes `RevertPending` and exits. n1 did neither. A process whose timers don't fire isn't slow. It's stuck.

The clue was a line the log didn't have. A restarted voter prints `council: no peer advertises a newer recovery epoch … serving raft` when its start-up probe ends (the recovery fence from [chapter 2](02-finding-friends.md#when-the-epoch-wasnt-enough)). n2 printed it and n1 never did. So we read the probe, `supervise_recovery_fence` in `src/cluster/recovery_fence.rs`. While the fence probed, it did this:

```rust
let directory = directory_rx.borrow_and_update();
// ...
let peers = peers(); // reads openraft's metrics channel
```

`borrow_and_update()` returns a `watch::Ref`, a guard that holds the channel's read lock until it's dropped. `peers()` borrows a second channel, openraft's metrics, while that guard is still alive. And the leader-target maintainer in `src/cluster/runtime.rs` takes the same two locks the other way round: metrics first, then the directory.

Two readers taking two locks in opposite orders sounds harmless, because readers share. But a Tokio `watch` channel sits on `parking_lot`'s `RwLock`, and that lock is fair to writers: once a writer is waiting, a new reader waits behind it. On a restarting node both channels have busy writers. Openraft publishes metrics as it loads its log, and gossip publishes the directory as peers answer. So four tasks can line up like this:

1. The fence supervisor holds the directory and waits to read the metrics, behind openraft's queued write.
2. Openraft waits to write the metrics until the leader-target maintainer lets go of them.
3. The maintainer holds the metrics and waits to read the directory, behind gossip's queued write.
4. Gossip waits to write the directory until the supervisor lets go of it.

Nobody lets go. These aren't `.await`s, where a task yields its thread; they're synchronous locks, so each one parks the worker thread it runs on. A GitHub runner has four cores, so Tokio gave Bun four workers, and there were four parked threads. Nothing was left to drive the timers or the sockets, so the verification never finished, the API never answered and gossip went silent. On a ten-core laptop the same knot parks four workers out of ten. Gossip and Raft die, but the verification timer still fires and the node reverts, so the walk pauses instead of hanging. That's part of why it took a CI runner, and a race at the right moment, to see it.

Rust's borrow checker doesn't catch this one. A `watch::Ref` isn't `Send`, so the compiler refuses to hold one across an `.await` in a spawned task, which rules out the commonest way to deadlock on it. Two guards held side by side in one synchronous block are perfectly legal, though. Lock order is still the programmer's job.

The fix keeps one order everywhere. Every other place that holds both borrows takes the metrics first, so the supervisor now copies the claims it needs out of the directory and drops the guard in the same statement:

```rust
let claims = directory_rx.borrow_and_update().recovery_claims.clone();
```

The `Ref` is a temporary there, and Rust drops a temporary at the end of the statement that made it. By the time `peers()` runs, the supervisor holds nothing. `probe_complete` takes the copied claims map instead of the whole directory, so the copy is one entry per node, not the directory.

### Tests

`the_probe_reads_the_membership_without_holding_the_gossip_directory` hands the supervisor a `peers` closure that, on its first call, starts a thread to write the directory and waits up to two seconds for it. Before the fix the write waited for the supervisor's guard and the test failed. Now it lands at once. The test pins the rule (no directory borrow during the membership read) rather than the four-way race. The race needs four threads lined up just so, and a test of it would pass nearly every time whether or not the bug was there.

### What we decided not to do

We didn't turn on `parking_lot`'s deadlock detector. It's a compile-time feature with a background thread, and it reports a deadlock after the fact. The node would still be wedged.

We didn't clone every `watch` value out of its channel by habit. The directory carries an entry for every node, and the leader-target maintainer reads it on every change. We meant to take the borrows in one order instead, and that turned out to be harder to keep than it sounds.

### One order wasn't enough

"Every other place takes the metrics first" was wrong. A week later a review of the 0.2.4 train found Pickle doing it the other way round ([#1433](https://github.com/reliaburger/reliaburger/issues/1433)). When a follower forwards a registry write or an ownership query to the leader, `RegistryForwarder::send_request` in `src/pickle/authority.rs` looked up the leader's address like this:

```rust
let directory = self.directory.borrow();
if let Some(council) = council {
    let metrics = council.metrics();
    let metrics = metrics.borrow();
    leader_api_address(&metrics, &directory)
}
```

That's the directory first, then the metrics: the fence supervisor's knot again, reached through the image registry. Nothing in the type system says which order is the right one, and the code that broke the rule was written long before the rule existed. Seven places in the tree took both borrows, each by hand. A rule that every caller has to remember will be broken again by the eighth.

So now nobody takes both. The two functions that combine the channels, `resolve_leader` and `leader_api_address` in `src/cluster/directory.rs`, take the receivers instead of borrowed values, and they borrow each channel in turn:

```rust
let raft = metrics.map(|metrics| raft_leader(&metrics.borrow()));
let directory = directory.borrow();
```

`raft_leader` copies out the three things resolution needs from the metrics: the leader's name, its Raft address and the term. The `Ref` from `metrics.borrow()` is a temporary, so Rust drops it when that statement ends, before the directory borrow starts. Copying a name, an address and a number costs nothing next to cloning the metrics, which carry the whole membership. Every caller (the leader-target maintainer, the placement poll, the producer release, workload signing, the upgrade and GitOps forwarding, and Pickle) now goes through those two functions, so the order lives in one place. `metrics` is an `Option` because a worker outside the council has no Raft metrics and resolves the leader from the gossip hint alone.

The project's async rules gained a line too: never hold two `watch` borrows at once. Two more places broke it with other pairs of gossip channels: the council reconciler's membership filter in `src/cluster/recovery_fence.rs` held the membership and the directory, and Bun's roster refresher held the directory and the roster. Neither had a partner taking the pair the other way round yet, but neither should wait for one. Each now borrows one channel per statement.

`directory_write_waits_for_metrics_read` in the same file is the test fixture. It holds a metrics borrow, as the maintainer does, and queues an openraft write behind it. Then it runs the code under test on its own thread, which blocks on the metrics behind that queued writer, and checks whether a gossip write can still land. Three tests use it: one each for `resolve_leader` and `leader_api_address`, and `forwarding_reads_the_metrics_without_holding_the_gossip_directory` for Pickle's forwarder. With the directory borrowed first, all three fail with "a gossip directory write waited for the metrics read". Every wait in the fixture has a timeout, so a regression fails the test instead of hanging it.

## One node that never answers

The leader's walk polls every node in the group it's working on, every 3 seconds. Pass 1 of `poll_and_drive_group` calls `control.probe(address)` for each one, and `HttpNodeControl::probe` is two plain reqwest calls, `GET /v1/version` and `GET /v1/health`. Neither had a timeout. Nor did the cluster's HTTP client: `crate::http_client::builder()` sets HTTP/1 and the bundled roots, and its doc comment says the caller adds timeouts. The orchestrator's caller didn't (#2416).

Now picture a node that accepts the connection and then says nothing. Its bun is deadlocked, or `SIGSTOP`ped, or the box lost power and the leader's pooled connection went half-open. The kernel still finishes the handshake from the listen backlog. `send()` writes the request and waits for headers that never come. `step()` never returns, so `check_timeout` never runs for the node that's actually stuck, nothing reaches Raft, and the run neither moves nor pauses. `relish upgrade abort` and `resume` both answer that the run isn't paused. The 300 s stuck-node timeout we built for exactly this case sits behind the call that hangs.

The fix bounds every call in `step` itself, not just in `HttpNodeControl`, so every `NodeControl` gets it, the test mock included:

- A probe gets `PROBE_TIMEOUT`, 5 s, the bound the start handler already gave its own probe. A probe that runs out counts as unreachable, the same as a refused connection, so the stuck-node timeout runs as before.
- A directive gets `DIRECTIVE_TIMEOUT`, 150 s. A node answers `/v1/upgrade/apply` only once it has fetched the binary (75 s at most) and asked it for its formats (60 s at most), so 5 s would turn every slow fetch into a retry storm. A directive with no answer by then is `DirectiveError::Transient`, retried with the usual backoff.
- The group's probes run side by side with `futures_util::future::join_all`, then the results are applied in node order. Done one after another, 200 silent workers would cost 200 × 5 s a tick.

`tokio::time::timeout(duration, future)` wraps any future and returns `Err(Elapsed)` if it hasn't finished in time. Dropping the inner future cancels it. For a reqwest call that closes the connection, so nothing is left waiting behind it.

Both cluster clients, plaintext and mTLS, also got a 5 s `connect_timeout`, so no peer call anywhere waits out the kernel's two-minute SYN timeout. They didn't get an overall `.timeout()`. The same client carries streaming calls (the log fan-out, build transfers) that legitimately run for minutes.

### Tests

`a_node_that_never_answers_its_probe_does_not_stall_the_step` gives `MockControl` a silent node whose probe is `std::future::pending()`, a future that never finishes, beside a node that's been `Directed` for longer than `NODE_TIMEOUT`. Before the fix `step` never returned and the test's outer 30 s timeout fired. Now the silent node stays `Healthy` and the stuck one fails and pauses the run. `a_groups_probes_run_concurrently` checks that three silent nodes cost one probe bound, and `a_directive_that_never_answers_is_a_transient_failure` that a silent directive leaves the node `Pending` with a retry booked. All three run with `#[tokio::test(start_paused = true)]`. With the clock paused, Tokio jumps straight to the next timer whenever every task is waiting, so a 150 s bound takes no real time. That's safe here because nothing in the test calls `tokio::spawn`.

### A tick that writes nothing new

The same loop had a quieter cost (#2422). Pass 1 re-polls nodes it already marked `Healthy`, on purpose, to catch one that reverts after a lucky poll. When the node was still healthy, it called `set_phase(record, Healthy, now)`, and `set_phase` always stamped `record.since = Some(now)`. The driver writes the run to Raft whenever `step` returns something different, and the derived `PartialEq` on `NodeUpgradeRecord` compares `since` too. So from the first healthy node until its group finished, every 3 s tick committed a full copy of the run (every node record and every platform's signatures) that differed only in a timestamp. On a 200-worker roll at `--parallel 1` that's about 1,200 Raft entries carrying nothing.

`set_phase` now returns early when the node is already in that phase. `since` means what its doc says, when the node entered its current phase, which is also what `relish upgrade status` wants to show. `a_tick_that_changes_nothing_leaves_the_run_equal` steps a cluster whose nodes are all where they were and asserts the result equals the input.

## A version label is not a version

Both signatures cover a binary's bytes, and nothing else. The version the gates compare (same version? a downgrade?) was a label: the file name for `--binary`, or a key in the unsigned release metadata for the network form. So a genuine, signed v0.3.1 copied onto a USB stick as `bun-v0.3.3` passed everything. Its signature verified, 0.3.3 is newer than the running 0.3.2 so no `--allow-downgrade` was asked for, and the formats matched. Worse, whoever controls a metadata mirror could list an old, vulnerable release under a new number, and `--external-key` would countersign it (#2403).

After the swap it got stranger. The process that came up was 0.3.1, and the marker said `0.3.2 -> 0.3.3`. `decide_startup` had no arm for "a version the marker never mentions", so the catch-all archived the marker as stale and booted normally: no verification, no boot counting, no revert.

The fix asks the bytes. `bun --compatibility` now prints `{protocol, state, version}`, a `CompatibilityAnswer` in `src/upgrade/compatibility.rs`, and the version comes from the code compiled into the binary, which no one can change without breaking its signature. Before staging, `check_reported_version` compares it with the directive's `target_version` and refuses a mismatch with `UpgradeError::VersionMismatch`, naming both. A release from before 0.3.4 prints no version, so it can only be an older release: it's accepted only with `allow_downgrade`.

The answer is a new struct, not a new field on `Compatibility`. `Compatibility` has `#[serde(deny_unknown_fields)]` and release metadata stores it too, so growing it would change what every metadata reader accepts. The new field is `Option<BinaryVersion>` with `#[serde(default)]`, which is how serde reads an answer that leaves it out: as `None`, not an error.

The debug builds the upgrade tests use need one more step. A test gives one compiled binary several versions with `.version` sidecars beside the store's files (§14.1), but the candidate is queried as a private copy, which has no sidecar, so it answers with the compiled version. `development_version_override` reads the sidecar beside the store's file for the target version instead, the same file the swapped-in binary will read. Release builds compile that branch out.

`decide_startup` also splits its catch-all. `Executed` or `Verifying` with a version that's neither side of the upgrade now returns `RevertAndExecPrevious`: the swap happened and something unexpected runs. Only a `Staged` marker, or a revert that landed on an unexpected version, is still archived, the second so that a mislabelled *previous* binary can't loop the node.

### Tests

`a_candidate_whose_own_version_differs_from_the_directive_is_refused_before_staging` signs a candidate that says it's v0.1.5 and labels it v0.2.0: `prepare` refuses it, and no marker or candidate file is left. `a_candidate_that_does_not_say_its_version_needs_allow_downgrade` plays a pre-0.3.4 release. In `src/upgrade/marker.rs`, `a_swapped_in_binary_of_an_unexpected_version_reverts` replaces the old test that pinned the archive.

### What we decided not to do

We didn't sign a statement `{version, platform, sha256}` instead of bare bytes, or sign `metadata.json`. Either would bind the label to the bytes cryptographically, and it may still come. The version compiled into the binary already does that job: it's covered by the signature, so it can't be relabelled.

## Complete, except for the node that was off

`relish upgrade start` builds the run's node list from the membership listing, and that listing shows dead members too, so it drops every node gossip calls `dead` or `left`. That part is right: a dead node has no address and can't fetch a binary. What was wrong is that it did it silently (#2417). The leader checks each node it's given and calls the run `Completed` when every listed node is `Healthy`. So a node that was powered off when you typed `start` came back on the old version, rejoined (the formats match, so nothing refused it), and you'd been told the cluster upgrade was complete. For a security release, that's an unpatched node nobody mentioned.

Now relish says so, at every step that could mislead. `left_out_nodes` picks the down members out of the listing. `start` prints them before it pushes anything (`not upgrading 1 node that is down: node-5 (dead); it will still run its current version when it returns`) and returns them as `left_out` in its JSON. `plan` lists them under their own heading. `status` compares the run's node list with the membership, so it also catches a node that joined while the run was going, and a finished run reads "on 7 of 8 nodes".

### What we decided not to do

We didn't record the skipped nodes in the run itself, as a `NodeUpgradePhase::Skipped` the history would keep. The run lives in Raft, so that's a durable-state change, and it's only worth making for the history: status can work the same answer out from the membership. Nor does the orchestrator chase a node that reappears. That would keep a run open for as long as a node might stay off, which could be for ever.

### Tests

`the_nodes_left_out_of_an_upgrade_are_named`, `start_says_which_down_nodes_it_leaves_out`, `plan_lists_the_nodes_it_leaves_out` and `cluster_status_names_the_members_a_finished_run_left_out` in `src/relish/upgrade.rs`. `build_node_list_leaves_out_dead_members` stays as it was: leaving the node out is still right.

## Carrying the configuration across

Everything above rolls a cluster forward in place, and until 1.0 it can't
whenever a release bumps `protocol` or `state`. Most releases do. Then you
build a fresh cluster and apply your apps again, and anything you'd applied
by hand, from a file nobody kept, is gone. An in-place upgrade had worked
twice by 0.3.5. So 0.3.6 adds a way across that doesn't need one (#2108):
`relish cluster export DIR` writes the cluster's configuration as the TOML
`relish apply` takes, and `relish cluster import DIR` applies it to another
cluster.

It's a logical export, not a migration. Nothing in it is Raft state: no
snapshot, no log entries, no `DesiredState` serialised as JSON. It's the
files a person would have written, so a new release reads them with the same
parser it reads any manifest with, whatever its own formats became. That's
why `manifest.toml` carries a version of its own, `format = 1`, that has
nothing to do with `CURRENT` in `src/compatibility.rs`. 0.3.6 bumps the
state format from 78 to 79, and an export written by 0.3.6 still imports
into 0.4.0. The import checks that one number and refuses one it doesn't
know, naming both, and that's all the compatibility code there is.

### What goes in, and what's said to be left out

The export holds apps, scheduled jobs, namespaces with their quotas,
permissions, policies and, from 0.4.0, failover addresses (`[address.NAME]`,
without who holds them, which is the new cluster's to decide). Apps are grouped by namespace, one directory each,
because two namespaces may both have a `web`, and one TOML file can only hold
one `[app.web]`. Jobs get a file of their own because `relish apply` refuses
a manifest with both policies and jobs. Each app is written as it was
*declared*, from `declared_apps`, not as the cluster filled it in: on the new
cluster the policies add their defaults and the image tags bind to digests
again, against its own registry.

The rest is state, and the export says so rather than leaving you to find
out. `LeftOutKind` is an enum in `src/bun/cluster_export.rs` with one variant
per kind of thing that doesn't cross, and `reason()` gives each a line:

```rust
pub enum LeftOutKind {
    Secret,
    UnreadableSecret,
    OneShotJob,
    HookJob,
    // ...
    Tokens,
    DeployHistory,
    VolumeData,
    // ...
}
```

Some kinds carry items: the secrets dropped (`app prod/api
env.DB_PASSWORD`), the one-shot jobs (applying one would run it again), the
deploy hooks. A hook loses its `run_before` list when the job catalogue
stores it, so the export can't write it back, and says so. Others, such as
tokens and volume data, are listed in every export, because they never
cross. The command prints the list, and `manifest.toml` keeps it beside the
files.

One check deserves a look. A scheduled job definition goes in only if a
`[job.X]` table can say exactly what it holds:

```rust
fn expressible(definition: &JobDefinition) -> bool {
    let mut again = JobDefinition::from_spec(definition.to_spec());
    again.declared_image = definition.declared_image.clone();
    again == *definition
}
```

A definition made from TOML survives the trip out and back in. A scheduled
task array of eight doesn't, because a `[job]` table has no task count, so
it's named as left out instead of being quietly shrunk to one task.

### Two passes, and where the plaintext lives

Secrets were the open question. The old cluster's namespace keys don't exist
on the new one, so a sealed `ENC[AGE:…]` value can't just be copied. The
maintainer chose (6 December 2026) to seal them to a key the operator holds:
`relish cluster export --seal-to age1…`, then `relish cluster import --key
FILE`. The old cluster's master key never leaves it, and the export is safe
to keep in git.

It's an age X25519 key pair, from the `age` crate the cluster already seals
secrets with, so there's no new crate and no new primitive. A passphrase
would have needed a KDF on top. `relish secret keygen` writes one, in the
same format as `age-keygen`.

The server builds the export in two pure functions. `collect_export(&DesiredState)`
copies the configuration out, with every secret still sealed to the cluster.
It runs inside `council.read_desired`, which hands the closure a borrow of the
state under its lock, so it must be quick and mustn't await. `seal_secrets`
then opens each value with its namespace's keys and seals it to the
operator's, in `spawn_blocking`, because X25519 and the key unwrapping are
CPU work that shouldn't sit on a runtime thread. Plaintext exists only inside
that call. Without a key, the same function drops every secret and names it.

The import does the mirror image in `relish`: open each value with the
operator's private key, seal it to the new cluster's (the namespace's own
key, when it has one), apply. Before it applies anything it checks that the
key file's public half is the one `manifest.toml` names, and that every value
opens with it. A wrong key fails with `wrong key: … is the private key of
age1…, but this export's secrets are sealed to age1…`, and the new cluster
stays empty.

One ordering problem hides in there. A namespace with `secret_key = true`
gets its key from the leader a few seconds after it's applied, and the leader
re-seals the namespace's values when it does. If the import sealed an app's
secret to the cluster key just before that, the value would be stranded under
a key the namespace no longer reads. So the import applies `cluster.toml`
first and waits until every such namespace has its key before it seals
anything to it.

### The closure that couldn't return a borrow

`relish` walks every sealed value in a config, in apps, init containers,
sidecars and jobs, and hands back mutable references so it can replace each
one in place. The first version used a closure:

```rust
let sealed = |env: &mut BTreeMap<String, EnvValue>| {
    env.iter_mut()
        .filter(|(_, value)| value.is_encrypted())
        .map(|(key, value)| (key.clone(), value))
        .collect::<Vec<_>>()
};
```

The compiler refused it: "lifetime may not live long enough". A closure's
signature is inferred, and Rust doesn't infer that the references it returns
borrow from its argument. It gives the input and the output two unrelated
lifetimes. A plain `fn` gets the elision rule instead: one reference in, so
the references out borrow from it. Moving the same body into a nested
`fn sealed(env: &mut BTreeMap<String, EnvValue>) -> Vec<(String, &mut EnvValue)>`
fixed it without a single lifetime annotation. In C you'd return the pointers
and hope; in Go the garbage collector would keep the map alive. Rust wants
to know which borrow the result came from, and a `fn` tells it.

### Tests

`src/bun/cluster_export.rs` tests the server's passes: every kind goes in
with apps grouped by namespace, the declared spec wins over the stored one,
one-shot jobs and hooks are named, a scheduled task array is named rather
than squeezed, every secret is dropped and named without a key, sealed to it
with one (in apps, init containers, sidecars and jobs), an unreadable one is
named, and the JSON answer never holds the plaintext. `src/relish/cluster_export.rs`
tests the files: the layout, that every file but the manifest is one `relish
apply` takes, the manifest's format and left-out list, an unknown format and
a missing manifest refused, a wrong key refused, and `keygen`'s file readable
by its owner only.

`tests/suite/cluster_export.rs` runs the round trip on two real councils,
each behind the real API on a loopback port with its own wrapping key. It
fills the first with two namespaces (one with a quota and its own secret
key), an app called `web` in each with a sealed secret, a permission, a
policy and a scheduled job; exports it with and without a key; tries the
wrong key on the second cluster and checks nothing landed; imports; checks
the second cluster opens each secret with its own keys; and exports again.
Without secrets the two exports are equal byte for byte. With them they're
equal value for value once opened, since age seals at random, and no file of
either holds the plaintext.

### What we decided not to do

We didn't make it a migration. A tool that reads an old state format and
writes a new one is exactly the compatibility code the pre-1.0 rule rules
out, and it would have to know every format we ever shipped.

We didn't test it across a real format bump yet. That needs an old build
with `relish cluster export`, and the first one is 0.3.6 itself. 0.4.0's
gate is the first that can export on the release before and import on the
candidate.

We didn't let `relish apply DIR` read the directory. A sealed export's
values open with the operator's key, not a cluster's, so applying them as
they are would deploy apps that fail at launch. The files do apply one by
one, and each one with sealed values says at its top to use the import.

### Doing it cold

Then we did it the way a reader of the manual would: a key, an export, a
wiped cluster, an import, on a one-node process-runtime cluster on a Mac. It
worked first time, and the secret came back as the app's environment. The
friction was all in the gaps between the steps.

The first gap nearly hurt. `relish` talks to the cluster its saved context
names, and on the laptop we used, that was a real lab cluster, not the one
we'd just started. `relish cluster import` would have applied a test stack
to it. The manual said "point relish at it" and stopped there, so now it
says how, and puts `relish status` right before the import.

The others were smaller. `--seal-to export.key` is the obvious thing to type,
and the error only said the file's path wasn't an age key; now it says
that's the private half and where the public one is. An export without
`--seal-to` said "secrets: none written", true but not much help when there
were secrets; now it counts them and says how to carry them. `keygen` printed
a public key and nothing about where each half goes. A standalone node
refused the export with "this node is standalone" and no next step.

And one we only saw by running the import twice: every app with a secret
rolled again. age seals with a fresh random key each time, so the second
import's ciphertext differs from the first, and a different `env` value is a
changed spec. The manual says so now. Comparing plaintexts instead would
mean the import reading the cluster's secrets back, which is exactly what it
shouldn't be able to do.

## Writing down every format

From 1.0.0 a cluster upgrades in place, so each release has to read what
the one before it wrote. That's a promise about bytes, and you can't keep a
promise about bytes you haven't listed. How many formats does Reliaburger
have? Before this section, nobody could say
([#3403](https://github.com/reliaburger/reliaburger/issues/3403)).

We knew the big ones: the Raft log, gossip, reports. The
[plan](../plans/2026-12-31-plan-upgrades-across-formats.md) named nine
families. The list we ended with has 28 that are stored or sent, because
the small ones hide well. A fence file is a few hand-written little-endian
integers. A receipt is a JSON file one function writes and another
reads a day later. Nothing about either says "format" until the release that
can't read it.

### The list is code

`src/formats.rs` holds `FAMILIES`, a constant slice of `Family` values. A
`const` in Rust is fixed at compile time, and `&'static [Family]` is a
borrowed slice that lives as long as the program, so the list costs nothing
and can't be changed at run time:

```rust
pub(crate) struct Family {
    pub(crate) name: &'static str,
    pub(crate) what: &'static str,
    pub(crate) encoding: &'static str,
    pub(crate) guard: &'static str,
    pub(crate) kind: Kind,
    pub(crate) sources: &'static [(&'static str, usize)],
}
```

`kind` says who reads the bytes. `Wire` goes between nodes, `Stored` goes to
disk or an object store, `Surface` is what a person or a client reads (the
HTTP API, JSON output, config files), and `Neither` is somebody else's
format, such as a DNS packet. `guard` is the number that protects the
family today. For eleven of the 28 it starts with "none", which is the work
list for [#3407](https://github.com/reliaburger/reliaburger/issues/3407).

### A list that can't go stale

A list in a document is out of date by the next pull request. So a test
checks this one against the code, the way `ROUTE_MATRIX` is checked against
the router. It parses every file under `src/` with `syn`, skips test code,
and counts the calls that turn a value into bytes or back:

- `postcard::`, `serde_json::` and `toml::` functions named `to_…` or
  `from_…`;
- `.to_le_bytes()`, `.to_be_bytes()` and their `from_` twins, which is how
  the hand-written binary formats are built;
- `.json(..)` on an HTTP client.

`serde_json::to_value` isn't counted. It converts in memory and makes no
bytes.

Every file with such a call has to be in a family. For a `Wire` or
`Stored` family the entry also carries the file's number of calls:

```rust
sources: &[("src/moves/fence.rs", 1), ("src/moves/tombstones.rs", 1)],
```

Add a second `serde_json::to_vec` to `fence.rs` and `make test` fails with
"has 2 encoding call(s), and the list says 1: is the new one a format we
already list?". The count is a blunt tool, and that's the point. It can't
tell you whether the new call is a new format. It makes somebody look.

The visitor is the same shape as the blocking rule's in chapter 15: a
struct that implements `syn::visit::Visit` and overrides the methods for the
nodes it cares about.

```rust
fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
    if let syn::Expr::Path(function) = &*node.func
        && is_codec_function(&path_text(&function.path))
    {
        self.count += 1;
    }
    syn::visit::visit_expr_call(self, node);
}
```

`node.func` is a `Box<Expr>`, a pointer to an expression on the heap, so
`&*node.func` dereferences the box and borrows what's inside. The `if let …
&& …` is a let chain: the pattern has to match and the condition has to
hold. The last line carries on into the call's arguments, since a call can
sit inside another.

### The record the check missed

The first version skipped test code with the blocking rule's own helper,
which treats any `cfg` that names `test` as test-only. A survey of the
stored records then found one the list didn't have: the egress owners'
checkpoint. Its writer is marked

```rust
#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
```

`any` means the function is compiled for tests or for a Linux build with
eBPF on, and the second is what we ship. For the blocking rule, skipping it
costs little. For a list of formats it hides a file on disk. So this check
has its own rule: a `cfg` is test-only when it names `test` and has no
`any`. Forty-two items in the crate carry `cfg(any(test, …))`, and the
stricter rule found two files with encoding calls among them.

### What the list showed us

Three things we hadn't counted as formats.

**Digests.** A spec's fingerprint, a job's digest and a proposal's revision
are SHA-256 over a value's JSON. Add a field to the value and every digest
changes, on a cluster where half the nodes still compute the old one. Worse,
`cluster/orchestrate.rs` reads a node's fingerprint back as an `AppSpec`:
the fingerprint is the spec's JSON text.

**A helper that outlives Bun.** The process owner keeps running while Bun
restarts for an upgrade. The new Bun then talks to an owner the old release
started. That's a wire format between two releases
on one machine, and no number guards it.

**Pinned kernel maps.** The eBPF maps stay pinned across a Bun restart, with
keys and values in the old layout.

### Tests

The scanner's tests run it on source held in a string: the calls it counts,
the in-memory conversions it doesn't, test code it skips, code under
`cfg(any(test, …))` that it doesn't skip, and a call inside `format!`. Then the rule: a made-up ledger file that stores a type fails
until it's listed, a new call in a listed file fails until the count is
raised, a file a person reads needs no count, and a listed file with no
call left is reported, so the list shrinks when the code does.
`every_file_that_encodes_bytes_is_in_a_family` runs the rule on the crate.

### What we decided not to do

We didn't list types. A type-level list would catch a new variant of
`RaftRequest`, which the call count can't see. But `syn` reads syntax, not
types: it can't tell what flows into `serde_json::to_vec(&value)` without
doing the compiler's job. The fixtures of
[#3408](https://github.com/reliaburger/reliaburger/issues/3408) catch that
case instead, by reading bytes a real release wrote.

We didn't count calls for the API and `relish`'s output. Those files change
every week, every route is already in `ROUTE_MATRIX`, and a count that
changes weekly teaches people to bump it without looking.

And we didn't make the list a document. The families table in the plan was
written by hand the same week, and it had nine rows.

## One number, and the range around it

Go back to "The rule that can brick a cluster". Every check there asks one question: *are your two numbers the same as mine?* That's the right question before 1.0, when a format change means a fresh cluster. It's the wrong one for a rolling upgrade, which is two releases running side by side for as long as the upgrade takes. If the formats differ and every check wants them equal, the first upgraded node refuses all its peers.

And this can't wait for the release that first changes a format. A 1.0 node will one day sit beside a 1.1 node. If 1.0 ships asking for equality, nothing we write in 1.1 can make it say yes. The old release decides, so the rule has to be in it ([#3404](https://github.com/reliaburger/reliaburger/issues/3404)).

The design is in [the upgrade plan](../plans/2026-12-31-plan-upgrades-across-formats.md). In short:

- **One number, the format level,** where there were two. Nobody has ever needed to raise `protocol` without thinking about `state`.
- **Each binary speaks a range of levels:** its own, and at most the one before. 1.0 speaks level 1. The next release to change a format speaks 1 and 2.
- **The council stores the active level,** the one the whole cluster writes at. An upgrade replaces every binary first and raises the active level last, in one Raft entry.

This section builds only the core: the types and the rules, as pure functions, in `src/compatibility/level.rs`. Nothing calls them yet. The pair still guards every channel, and the checks move over one at a time.

### A level, and a range you can't build wrong

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct FormatLevel(u32);

impl FormatLevel {
    pub const fn new(level: u32) -> Self {
        Self(level)
    }
}
```

It's a newtype, like `NodeId`: a `u32` the compiler won't let you mix up with a port or a count. `PartialOrd` and `Ord` in the derive list are new for us here. They give the type `<`, `>` and `max`, comparing the number inside, which is what "is this level in the range?" needs. The `const` before `fn` means the compiler can run the function itself, so `FormatLevel::new(1)` can initialise a `const`. In C you'd reach for a macro.

The range is where the type system earns its keep:

```rust
pub struct FormatRange {
    oldest: FormatLevel,
    newest: FormatLevel,
}

impl FormatRange {
    pub const MAX_LEVELS: u32 = 2;

    pub fn new(oldest: FormatLevel, newest: FormatLevel) -> Result<Self, FormatRangeError> {
        if oldest > newest {
            return Err(FormatRangeError::Backwards { oldest, newest });
        }
        if newest.get() - oldest.get() >= Self::MAX_LEVELS {
            return Err(FormatRangeError::TooWide { oldest, newest });
        }
        Ok(Self { oldest, newest })
    }
}
```

The fields have no `pub`, so code outside the module can't write `FormatRange { oldest, newest }`. The only ways in are `new`, which refuses a backwards range and one wider than two levels, and `only`, for a single level. So every `FormatRange` that exists is one this binary may claim, and the functions that take one never check again. In Go you'd write a constructor and hope nobody builds the struct literal; in Python you'd validate in `__init__` and hope nobody assigns to the attribute afterwards. Here the compiler does the hoping.

Why two levels and never three? Because an upgrade goes one release at a time. A binary reads what the release before it wrote, and nothing older. Every extra level is another copy of every format to keep, test and carry.

### Our range, and the one somebody else states

That limit is a promise about *this* binary. The first version of this module used `FormatRange` for the other side's range too, and a reviewer caught what that meant. Say a later release decides to read three levels back, and tells a 1.0 node "I speak 1 to 3". The 1.0 node tries to build a `FormatRange` from that, gets `TooWide`, and refuses a peer that speaks the cluster's level perfectly well. Nothing in the later release can fix it, because the refusing is done by the old binary. It's the same trap as asking for equality, one step along.

So what another side says it speaks is a type of its own:

```rust
pub struct StatedRange {
    oldest: FormatLevel,
    newest: FormatLevel,
}

impl StatedRange {
    pub fn new(oldest: FormatLevel, newest: FormatLevel) -> Result<Self, FormatRangeError> {
        if oldest > newest {
            return Err(FormatRangeError::Backwards { oldest, newest });
        }
        Ok(Self { oldest, newest })
    }
}

impl From<FormatRange> for StatedRange {
    fn from(range: FormatRange) -> Self {
        Self { oldest: range.oldest, newest: range.newest }
    }
}
```

`StatedRange::new` refuses one thing: a range that runs backwards, which no honest binary sends. Any width is fine. The rule only ever asks whether a level is *in* the range, never how many levels there are.

Why two types, and not one type with two constructors? Because a constructor's name is gone once the value exists. A `FormatRange` built by `new_stated` looks exactly like one built by `new`, and the next function to take one can't tell which promise it carries. With two types, the compiler keeps them apart. `accept_peer` takes a `FormatRange` for us and a `StatedRange` for them, and swapping the arguments doesn't compile.

`From` is the standard library's trait for a conversion that can't fail. Implementing it gives us `StatedRange::from(ours)` and `ours.into()`, which is how a node states its own range to somebody else. There's no `From` the other way, on purpose: a stated range might be wider than two levels, so it can't become ours without a check.

The order of the two `if`s matters. The subtraction can't go below zero, because the line before it has returned for `oldest > newest`. Get it the other way round and `1 - 2` on a `u32` panics in a debug build and wraps to four billion in a release build. A property test feeds `new` any two `u32`s to hold us to that.

### Three rules

```rust
pub fn accept_peer(
    ours: FormatRange,
    theirs: StatedRange,
    active: Option<FormatLevel>,
) -> Result<(), FormatRefusal> {
    match active {
        Some(active) if ours.contains(active) && theirs.contains(active) => Ok(()),
        Some(active) => Err(FormatRefusal::OutsideActive { ours, theirs, active }),
        None if ours.overlaps(theirs) => Ok(()),
        None => Err(FormatRefusal::NoLevelInCommon { ours, theirs }),
    }
}
```

**Both ranges contain the active level.** That's the level both sides write, so both have to read it. A node that speaks 1 and 2 and a node that speaks only 1 work together while the cluster is at 1. Once it's at 2, the second one is out.

Width doesn't come into it. A node that speaks only 1 accepts a peer that states 1 to 3 while the cluster is at 1, and refuses it at 3, when the one that's out is itself.

**Before the active level is known, a level in common is enough.** A wide stated range just has more levels to share. A joining node hasn't seen the council's state yet, so it can't know the active level. That's the `Option`: `None` means "not known yet", and the compiler makes every caller say which case it's in. A sentinel like level 0 would work until somebody forgot to check for it.

The `if` after a pattern is a *match guard*: the arm is taken only when the pattern matches and the condition holds. Otherwise `match` tries the next arm, which is how the second `Some(active)` catches what the first let through.

Why not always ask for a level in common? Take a node that speaks 1 and 2 and one that speaks 2 and 3, in a cluster at level 1. They share level 2. But the cluster writes level 1, and the second node can't read it. Overlap tells you two binaries *could* talk. Only the active level tells you whether they can talk *here*.

**A stamp opens inside the range.** `accept_stamp(ours, found)` is the data directory's version of the same question, and `accept_backup` a council backup's. The stamp will mean "the highest level anything in this directory may have been written at". A node raises it before it writes the first byte at a new level, and never lowers it. A crash between the two leaves a stamp that's too high, which costs nothing. The other order would leave data the stamp doesn't admit to.

None of the three functions knows what *this binary's* range is. They take it as an argument. The alternative was a global, like `CURRENT`, and a way for tests to override it. But the tests we need run a node that speaks level 1 beside a node that speaks 1 and 2, in one process, and one global can't be both. And a switch that changes what a binary claims to speak is a switch somebody can leave on in a release. So `main` will own the value and pass it down.

### A refusal names both sides

The old refusals said `found protocol 26, state 43; this binary (...) needs protocol 27, state 44`. "Needs" was honest: only one answer was acceptable. With ranges there are three facts, and the fix depends on which side is out:

```text
incompatible format levels: the other side speaks level 1, this binary speaks levels 1 to 2, and the cluster is at level 2: upgrade the other side to a release that speaks level 2. See https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#compatibility-before-100
```

The order is the one "A refusal you can act on" settled on: what was found, what this binary speaks, then what to do, then the link. Both range types print themselves as `level 1` or `levels 1 to 2`, through `fmt::Display`, so every message says it the same way. A side that's behind is told to upgrade. A side that's ahead of the active level skipped a release, and is told to go one release at a time. With no level in common, the message says which side is too far behind.

### Tests

The unit tests are the issue's cases, by name: `a_node_that_speaks_1_to_2_and_one_that_speaks_1_accept_each_other_at_active_1`, `at_active_2_a_node_that_speaks_only_1_is_refused`, a stamp inside the range and one outside, and each message word for word. The reviewer's case is there too: `a_peer_that_states_three_levels_is_accepted_at_an_active_level_both_speak`.

The rules are small enough to state as laws, so `proptest` checks them. Our side is any range of one or two levels. The other side, in every law but the first two, is a stated range of up to six:

- **Acceptance is symmetric,** between two binaries that each keep to two levels. Both sides run the same rule on the same facts. If they could disagree, one node would keep sending to a peer that drops everything it says.
- **A range accepts itself.** Two nodes on one release always work together.
- **An active level outside either range refuses.** Always.
- **Knowing the active level never admits more.** A pair accepted at some active level was accepted at first contact too. So a node can't be let in by what it learns later.

```rust
fn any_level() -> impl Strategy<Value = FormatLevel> {
    prop_oneof![
        8 => 0u32..8,
        1 => (u32::MAX - 3)..=u32::MAX,
    ]
    .prop_map(FormatLevel::new)
}
```

`prop_oneof!` picks between strategies, and the numbers before `=>` are weights. Left to itself, `proptest` would draw levels from all of `u32`, and two random ranges would almost never touch: every case would be a refusal, and the properties would pass without testing anything. So eight draws in nine come from 0 to 7, where ranges collide all the time. The ninth comes from the top of `u32`, where arithmetic on a level could wrap.

### A test in place of a search

The issue's finish line reads: "`rg` finds no equality check on formats outside the module that owns them". That works on the day somebody runs `rg`. The week after, a new record gets a `schema` field and an `if record.schema != SCHEMA`, and nobody searches.

So the search is a test. `src/compatibility/checks.rs` parses `src/` with `syn`, the way the format list above does, and counts every `==` or `!=` that names a format number, every `require_current`, every `match` arm on a format constant, and the one `strip_prefix` that compares a report's header. Each file that has one today is in a list, with its count and whom the check concerns: the pair, a node's own files, files that cross releases on purpose, files the release tooling writes, or not a cluster format at all. A new check fails the test. So does a listed one that's gone, and that's what makes the list shrink as each channel moves over to the range.

The first list also held two checks that a search for the pair never finds, because they compare numbers of their own. A reviewer asked for the wider search: any number another node wrote. A node threw away a peer's capability report unless its `schema_version` was exactly 3. And the state machine validated a test lease's `schema_version` against the *binary's* constant when it applied the entry, so two releases would apply the same log entry differently, which is the thing a Raft state machine must never do. Both went into the list under "has to go before 1.0", next to the pair's, and a second test pins how many of those are left. It said 25 on the first day.

### Numbers of their own

Those two didn't need the format level to be wired in. They needed a different rule, and the first is the simpler one.

`GET /v1/capabilities` answers JSON, and JSON read by serde ignores fields it doesn't know unless you tell it not to. So a report from the next release, with a field added, decodes fine on this one. The collector then threw it away:

```rust
if report.schema_version != CAPABILITY_SCHEMA_VERSION {
    return unknown(format!("peer schema {} is incompatible with {}", ...));
}
```

During a rolling upgrade that's every peer on the other release reported `unknown`, in both directions, until the last node is done. `relish status` reads node versions from this very report, so the one screen you'd watch an upgrade on would go blank for it.

A range isn't the tool here. The format level guards things both sides must write the same way: Raft entries, gossip, files on disk. An API answer is different. Within 1.x it only ever *gains* fields, so a reader that ignores what it doesn't know can read every later version by rule. The number stops being a gate and becomes a label:

```rust
let stated = serde_json::from_slice::<StatedSchema>(bytes)
    .ok()
    .map(|stated| stated.schema_version);
if let Some(stated) = stated
    && stated < OLDEST_READABLE_CAPABILITY_SCHEMA
{
    return Err(format!("peer capability report has schema {stated}, older than ..."));
}
let report: ClusterCapabilities = serde_json::from_slice(bytes).map_err(|error| ...)?;
```

`StatedSchema` is a struct with one field, `schema_version`. Decoding the same bytes into it first is cheap, and it means a refusal can name the peer's number even when the full decode fails. The `if let ... && ...` is a *let chain*: the pattern has to match and the condition has to hold, with no nesting. Rust's 2024 edition allows it.

Is there a floor at all? Only if there's an older shape this binary can't use, and here there is: schemas 1 and 2 had no evidence list, and the evidence list is all that `state()` reads. Such a report wouldn't decode anyway, because the field is required. The floor exists for the message. "Schema 2, older than 3, upgrade that node" tells you what to do. "Missing field `capabilities` at line 1 column 2171" doesn't.

What's still refused, each with its reason in the `Unknown` entry: a schema below 3, a report that doesn't decode, a report from another node than the one asked, and stale evidence. A report doesn't decode when a field this binary needs is missing, or when a part it can name has a shape it can't read.

"Doesn't decode" hid a limit, and the first version of this change only pinned it with a test. A top-level field isn't the only thing a later release adds. It adds a *capability*. `Capability` is an enum, so a name this binary doesn't know is a decode failure, and one bad entry fails the whole report. The same goes for a new operation in the policy list, and for a new key inside `service_endpoints` or `test_policy`, which carry `#[serde(deny_unknown_fields)]`. So the day 1.1 adds a capability, every 1.0 node calls every 1.1 peer `unknown` again. That's the failure we'd just fixed, one level down.

What should a reader do with a name it doesn't have? For the evidence list the answer is easy. `state()` looks an entry up by name and answers `Unknown` when there isn't one, so skipping the entry says the truth: this binary knows nothing about that capability.

The policy needs more care. Ignoring an unknown field in a policy can be unsafe: if the field is a new restriction, a reader that drops it sees a policy more permissive than the one the peer wrote. So before deciding, we traced who uses a *peer's* policy. Nobody decides anything from it. `relish wtf`, the bench fingerprint and the quickstart's wait for Pickle read a peer's build, runtime, registry and placement evidence. What a caller may do is decided by the node that receives the request, from the `[testing]` table in its own config, every time. A 1.0 node that can't read a 1.1 peer's new rule can't be talked into anything by that: the 1.1 peer still enforces it.

What the drop can do is make the view lie by omission, so the collector says what it left out. The report is decoded twice over: first into a `serde_json::Value`, which is serde's "any JSON" tree, then into the real type.

```rust
let mut document: serde_json::Value = serde_json::from_slice(bytes).map_err(cannot_read)?;
let unread = set_aside_what_this_binary_cannot_name(&mut document);
let report: ClusterCapabilities = serde_json::from_value(document).map_err(cannot_read)?;
```

`set_aside_what_this_binary_cannot_name` removes four kinds of thing from the tree, all of them names, and returns what it removed: an evidence entry whose `capability` isn't one of ours, an operation that isn't one of ours (in `operations` and in `test_policy.allowed_operations`), and a key of `service_endpoints` or `test_policy` that isn't a field of the struct. The list goes out beside the report in the cluster view:

```json
{ "status": "evidence", "node_id": "node-2", "report": { ... },
  "unread": ["capability teleportation", "test_policy.forbidden_hours"] }
```

It's absent when it's empty, so two nodes on the same release write exactly what they wrote before.

The helper that filters a list is generic over the enum it checks names against:

```rust
fn retain_named<Name: serde::de::DeserializeOwned>(
    list: &mut serde_json::Value,
    name_field: Option<&str>,
    label: &str,
    unread: &mut Vec<String>,
) {
    // ...
    let known = Name::deserialize(serde_json::Value::from(name)).is_ok();
```

`<Name: DeserializeOwned>` is a *type parameter with a trait bound*: the function works for any type serde can decode, and the caller picks one with the turbofish, `retain_named::<Capability>(...)`. There's no list of capability names to keep in step with the enum. The enum's own decoder is the list. The field filter uses the same trick the other way round. It serialises the struct's `Default` value and keeps only the keys that come out, so the known fields can't drift from the struct either.

That trick has a trap in it. "The keys that come out" is only "the fields of the struct" while every field is always written. Serde lets you leave one out: `#[serde(skip_serializing_if = "Option::is_none")]` on `registry` would drop the key from the default value, where it's `None`. The filter would then stop knowing `registry`. A peer's registry address would be set aside as unread and disappear from the view, on nodes of the *same* release, and nothing would fail. So a test, `every_field_this_binary_knows_survives_the_set_aside`, writes both structs out with a value in every field and sends them through the filter, expecting nothing unread and nothing changed. It names every field and doesn't end in `..Default::default()`, the *struct update syntax* that fills the remaining fields from another value. Without that, a struct literal that misses a field is a compile error, so whoever adds a field has to add it to the test, and the test then tells them if the filter can't see it.

Three things this deliberately doesn't do. The attributes stay on the types: the same `ClusterTestPolicy` reads `[testing]` from a node's config, and there an unknown key is a typing mistake that must stay an error. Only names are set aside: an entry this binary *can* name but can't read (a state it doesn't know, a missing expiry, a `safety_class` that isn't one of ours) still fails the whole report, because that's a statement this binary would act on and has misread. And the collector wasn't the only reader, which is the next part of the story.

That first cut left `relish` alone. Its decode of the node it talks to stayed strict, on the reasoning that `relish` skips or refuses work from that answer, so a half-read policy could matter there. The reasoning was sound and the conclusion was wrong. Who runs an old `relish` against a new node? Everybody who upgrades a cluster, on day one: the nodes go first, and the laptop still has last month's binary. With a strict decode, `relish test`, `relish bench` and `relish gym run` would all have died with "failed to parse response". So would `relish wtf` and the quickstart's settle check, which read the cluster view: the node you ask puts its *own* report into that view exactly as it wrote it, so the collector's care with its peers never reached the one entry an old `relish` was sure to trip over. The tool you'd reach for to watch the upgrade couldn't read it.

So `relish` now reads both answers through the same set-aside, `read_report` for one node and `read_cluster_report` for the view. That settles the commands that only look. They use what they can read, and `wtf` doesn't warn about the rest: a list of unread names is what a healthy upgrade looks like from an older binary.

The commands that change things are where the old worry was right. `relish test` takes leases and deploys. `--chaos` kills nodes. `bench` can fill the cluster. Each one decides how far to go from `test_policy`, and a field it can't read might be the rule that says "not now". Here the four kinds of unread name stop being equal, so the set-aside returns them typed:

```rust
pub enum UnreadName {
    Capability(String),
    Operation(String),
    AllowedOperation(String),
    EndpointField(String),
    PolicyField(String),
}
```

An enum whose variants carry data is Rust's *tagged union*: each value is one variant, holding that variant's payload, and a `match` must deal with all of them. The strings served in `unread` come from its `Display` implementation, so the wire form didn't change. Internally, nobody has to take a string apart to learn what kind of thing went unread.

Work through what leaving each kind out does to a command that's about to break something. A capability it can't name has no evidence entry, and `state()` answers `Unknown`, which blocks a case that needs it. An operation it can't name is missing from `allowed_operations`, and a missing operation isn't granted. An endpoint is an address it would never have dialled. Each omission can only make the command do *less*. A policy field is the odd one out: its absence is the default, and the default might be more permissive than what the node wrote. So that kind, and only that kind, refuses:

```rust
pub async fn capabilities_for_change(&self) -> Result<ClusterCapabilities, RelishError> {
    let read = self.capabilities_read().await?;
    let fields = read.unread_policy_fields();
    if !fields.is_empty() {
        return Err(RelishError::UnreadTestPolicy(UnreadTestPolicy { ... }));
    }
    Ok(read.report)
}
```

There are two methods on purpose. `capabilities()` is for looking and never refuses over an unread name. `capabilities_for_change()` is for a caller about to change something, and the name is the reminder. `relish test` (with and without `--chaos`), `bench` and the gym call it first, before a lease or a deploy. So do the two places that read the policy *again*: a chaos case when its turn comes, and each bench suite. A node upgraded halfway through a run stops the cases that follow.

Does this guard anything the node doesn't? No. The node enforces its own policy on every request, whatever the client believes, and that's the guard that counts. This one is for the person at the keyboard. Without it an old `relish` would set off confidently, get refused by the server somewhere in the middle, and leave you reading a half-finished chaos run. With it you get one line that names the field and says to upgrade `relish`. At the start of a run that's before anything has moved. At a refresh in the middle, earlier cases have already run, so the line doesn't promise that nothing changed. It says `relish` went no further.

The tests serve a report with one new name of each kind, and a fallback route that records every request. For each command, the whole list of what the node saw is one line: `GET /v1/capabilities`. That's how "went no further" gets proved, not claimed.

Two files got the same rule in the same change, because they have the same readers: old binaries reading what new tooling wrote. `os-channel.json` names the newest OS release, and a node checked `schema != 1`. The quickstart's release metadata did the same. Both also had a second lock on the same door. `OsChannel` carried `#[serde(deny_unknown_fields)]`, so a new field was refused whatever the number said. That attribute is the right call for a request body, where a misspelt field should be an error. It's the wrong one for a file that a later release writes and an earlier one must read. The channel's signature is checked before a byte is parsed, so only a release key can add a field anyway. Now both read any schema from 1 up that decodes, and refuse a lower one by name.

There's a price, and it's better paid knowingly. Before, raising the number kept old readers out. Now it doesn't: every node and every `relish` from 1.0 on reads whatever a later release publishes under those two names, as long as it decodes. Raising `schema` protects nobody. So what does a later release do if it ever has to publish something an old reader must not act on? It publishes under a new file name. An old reader never asks for `os-channel-2.json`, and the old name goes on carrying a file old readers can use. Both floor constants say so in their comments, because that's where the next person to raise the number will look.

A `<` against a floor isn't an equality check, so the scanner doesn't count it. The three rows left the list.

### The same entry, the same state

The second check was the dangerous one. A test lease is a record in council state, and it's created by a Raft entry, `RaftRequest::TestLeaseCreate(lease)`. When the state machine applied that entry it called `lease.validate()`, and the first thing `validate` did was this:

```rust
if self.schema_version != TEST_LEASE_SCHEMA_VERSION {
    return Err(LeaseError::UnsupportedSchema { found: self.schema_version });
}
```

Look at where each side of that `!=` comes from. The left is in the log entry, the same bytes on every replica. The right is compiled into whichever binary is doing the applying. Now run an upgrade. A leader on the next release proposes a lease stamped 6. Its replicas on the new release store the lease. Its replicas on this one answer `Refused` and store nothing. Nobody hears about it, because only the leader's answer goes back to the caller; a follower's is thrown away. One log, two states, no error. Snapshots don't re-validate stored leases, so a restart doesn't heal it either.

That's the one thing a replicated state machine can't do. Raft promises that every replica applies the same entries in the same order. The *state* only matches if applying an entry is a pure function of the entry and the state before it. Anything else that leaks in, such as the clock, a random number or a constant that differs between releases, breaks it silently. We'd kept the clock out: a lease entry carries the time it was made, and apply never asks what time it is now. The constant got in because `validate` was written for a different caller.

It has three:

| Caller | What it's checking | Does the number belong? |
|---|---|---|
| The API handler, through `TestLease::new_scoped` | a lease the server just built, before proposing it | it stamps the number itself |
| The standalone node's `LocalLeaseStore` (`open`, `create`) | one node's own file | yes: the file is the node's own |
| The state machine (`TestLeaseCreate`, and `attach_registry_writer` for a registry writer) | a replicated entry | **no** |

So the number check moved out of `validate` and into the one caller that owns a number: the local store has a `check_local_schema` beside it. `validate` now judges only the lease, and its doc comment says why it must stay that way.

What guards the shape of the entry, then? The same thing that guards every other `RaftRequest`: the format level. A node only applies entries written at a level it speaks, and the decode is strict (`TestLease` denies unknown fields). A release that changes what a lease looks like raises the level. The schema number was a second, private version check inside an entry that already had one.

And what stops a client sending a bad lease? A client never sends a lease. `POST /v1/test/leases` takes a scope, a lifetime and maybe a namespace, in a body that denies unknown fields, so `"schema_version": 6` in a request is a 422. The server builds the record and stamps it. `a_client_s_malformed_lease_request_is_refused_before_it_is_proposed` pins each refusal, and checks nothing reached the council.

The test that was red first is `a_lease_with_another_schema_number_applies_like_any_other`. It applies the same lease to two fresh state machines, once with our number and once with another, and compares the answers and the state. Then it applies a later entry that changes the lease, because `attach_registry_writer` re-validates and would have refused the stored lease by the same check.

Nothing about the lease changed on the wire or in state, so this needed no bump. It ships with the level, which is what makes "the level guards the entry" true.

The fix leaves an uncomfortable fact in plain view. The *rest* of `validate` still runs at apply: namespaces start with `rbtest-`, a lease owns at most 128 resources, a cluster holds at most 64 leases. Those are constants in the binary too. They're safe only as long as nobody changes one without raising the level, and no test holds us to that yet. What's needed is a log recorded at each level and replayed by today's code, refusals included. That's noted for [#3408](https://github.com/reliaburger/reliaburger/issues/3408).

With both gone, the count of checks that must go before 1.0 is 23, every one of them on the pair.

### What we decided not to do

We didn't reach for `std::ops::RangeInclusive<u32>`. It's the standard library's range, and `1..=2` reads well. But anyone can build `5..=1` with it, or claim `1..=900` for this binary, and then every function that takes one has to check.

We didn't give the types `Serialize` yet. What the range looks like on the wire, and under which key, is decided when the first channel carries it. A derive now would be a wire format by accident.

We didn't replace the pair in the same change. The 0.4.3 train is still moving and will bump `CURRENT` again, and a change that touches forty files under a moving train merges badly. The core can sit beside the pair and wait.

And we didn't write "overlap" as the only rule, though it's simpler and was the first sketch. The example above (1–2 meets 2–3 at active level 1) is why.
